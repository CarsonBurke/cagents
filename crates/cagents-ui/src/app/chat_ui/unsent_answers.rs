//! Keeping the answers a person has begun to an agent's question, so that
//! they come back with the question however the window went, or what was typed
//! goes to the message box where the question doesn't.

use super::*;
use crate::model::UnsentAnswer;

/// What `field` asks, which tells it from another question under the same ID:
/// a restarted agent numbers its requests from the start. It is a digest, as
/// the description can be a whole command, which is not ours to save.
fn asked(request: &chat::Request, field: &chat::Field) -> String {
    let mut asked = blake3::Hasher::new();
    for text in [
        &request.title,
        &request.description,
        &field.label,
        &field.description,
    ] {
        asked.update(&(text.len() as u64).to_le_bytes());
        asked.update(text.as_bytes());
    }
    asked.finalize().to_hex().to_string()
}

/// A question as it was put: a field of a request, told from the same field of
/// another request that has its ID by what it [`asked`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct AskedField {
    request: String,
    asked: String,
}

impl AskedField {
    fn of(request: &chat::Request, field: &chat::Field) -> Self {
        Self {
            request: request.id.clone(),
            asked: asked(request, field),
        }
    }

    /// Everything `request` asks.
    pub(super) fn all_of(request: &chat::Request) -> Vec<Self> {
        let fields = request.fields.iter();
        fields.map(|field| Self::of(request, field)).collect()
    }

    /// Whether `answer` was given to this.
    fn takes(&self, answer: &UnsentAnswer) -> bool {
        self.request == answer.request && self.asked == answer.asked
    }
}

/// Whether `now` asks in the words of `before`, a request with the same ID, for
/// answers as secret. It goes by what [`asked`] does.
fn in_same_words(before: &chat::Request, now: &chat::Request) -> bool {
    before.title == now.title
        && before.description == now.description
        && before.fields.len() == now.fields.len()
        && before.fields.iter().zip(&now.fields).all(|(before, now)| {
            before.id == now.id
                && before.label == now.label
                && before.description == now.description
                && before.secret == now.secret
        })
}

/// Whether every answer to `before` can stand in `now`, a request with the
/// same ID.
fn asks_the_same(before: &chat::Request, now: &chat::Request) -> bool {
    in_same_words(before, now)
        && before.fields.iter().zip(&now.fields).all(|(before, now)| {
            !now.choices_only || before.choices_only && before.choices == now.choices
        })
}

/// Whether `command`, given as an answer to `read`, answers `open`, the
/// request that has its ID as the command goes. What `open` offers besides
/// what was chosen, or says of itself only now, doesn't matter.
pub(super) fn takes_answer(read: &chat::Request, open: &chat::Request, command: &Command) -> bool {
    // A request that came without its parts says the same in its words.
    let parts = read.subject.as_ref().zip(open.subject.as_ref());
    let same_parts = parts
        .is_none_or(|(read, open)| read.literal == open.literal && read.changes == open.changes);
    let same_request = read.kind == open.kind && in_same_words(read, open) && same_parts;
    let Command::Answer {
        action, answers, ..
    } = command
    else {
        return same_request;
    };
    let chosen = |request: &chat::Request| {
        let mut actions = request.actions.iter();
        actions.find(|choice| choice.id == *action).cloned()
    };
    same_request
        && chosen(read) == chosen(open)
        && read.fields.iter().zip(&open.fields).all(|(read, open)| {
            answers
                .iter()
                .filter(|answer| answer.field == read.id)
                .flat_map(|answer| &answer.values)
                .all(
                    |value| match read.choices.iter().find(|choice| choice.id == *value) {
                        Some(picked) => open.choices.contains(picked),
                        None => !open.choices_only || open.choices.is_empty(),
                    },
                )
        })
}

/// Said over the message box that has the words typed for a question.
const QUESTION_GONE: &str =
    "The question you were answering is no longer open. What you typed is here.";

/// Said instead when an answer to it was sent and may have arrived.
const QUESTION_GONE_IN_DOUBT: &str = "The question you answered is no longer open, and your \
     answer may have reached the agent. What you typed is here.";

/// Said when an answer that waited to be sent was to a question the agent no
/// longer asks.
pub(super) const ANSWER_NOT_SENT: &str =
    "The agent asked something else before your answer could be sent, so it wasn't sent.";

/// What was typed among `answers`, without the choices, which mean nothing
/// once their question is gone, and whether some of it was sent and may have
/// arrived.
fn typed_words(answers: impl IntoIterator<Item = UnsentAnswer>) -> Option<(String, bool)> {
    let mut sent = false;
    let mut typed = Vec::new();
    for mut answer in answers {
        if let Some(at) = answer.typed.filter(|at| *at < answer.values.len()) {
            let text = answer.values.swap_remove(at);
            if !text.trim().is_empty() {
                sent |= answer.sent;
                typed.push(text);
            }
        }
    }
    (!typed.is_empty()).then(|| (typed.join("\n"), sent))
}

/// What was chosen in `answer` without what was typed for it, or `None` when
/// nothing was.
fn choices_alone(mut answer: UnsentAnswer) -> Option<UnsentAnswer> {
    if let Some(at) = answer.typed.take().filter(|at| *at < answer.values.len()) {
        answer.values.remove(at);
    }
    (!answer.values.is_empty()).then_some(answer)
}

impl Runtime {
    /// The answers begun and not sent, with those whose question hasn't come
    /// back yet. A secret is never among them.
    pub(super) fn unsent_answers(&self) -> impl Iterator<Item = UnsentAnswer> + '_ {
        self.begun_answers()
            .chain(self.saved_answers.iter().cloned())
    }

    /// What the person has changed in the questions shown, secrets included:
    /// a preset they left as it was is no answer of theirs.
    pub(super) fn begun(
        &self,
    ) -> impl Iterator<Item = (&chat::Request, &chat::Field, &FieldValue)> + '_ {
        self.snapshot.requests.iter().flat_map(move |request| {
            request.fields.iter().filter_map(move |field| {
                let value = self.answers.get(&(request.id.clone(), field.id.clone()))?;
                (*value != FieldValue::initial(field)).then_some((request, field, value))
            })
        })
    }

    /// The answers begun and not sent to the questions shown.
    fn begun_answers(&self) -> impl Iterator<Item = UnsentAnswer> + '_ {
        self.begun()
            .filter(|(_, field, _)| !field.secret)
            .map(move |(request, field, value)| {
                let (values, typed) = value.saved();
                let question = AskedField::of(request, field);
                UnsentAnswer {
                    chat: self.session.id,
                    field: field.id.clone(),
                    values,
                    typed,
                    sent: self.doubtful_answers.contains(&question)
                        || self.commands.answering_field(&question),
                    request: question.request,
                    asked: question.asked,
                }
            })
    }

    /// Whether the reader gave a question shown an answer and hasn't sent it.
    pub(super) fn answer_begun(&self) -> bool {
        self.begun().any(|(.., value)| !value.is_empty())
    }

    /// [`Self::answer_begun`] for a secret, which is never saved. A chat
    /// behind its terminal doesn't show what was answered there, so the
    /// question has to be open still, and not another that has its ID.
    pub(super) fn secret_answer_begun(&self) -> bool {
        self.begun()
            .filter(|(_, field, value)| field.secret && !value.is_empty())
            .any(|(request, ..)| {
                self.handle().is_none_or(|handle| {
                    let open = handle.snapshot();
                    open.requests
                        .iter()
                        .any(|open| open.id == request.id && asks_the_same(request, open))
                })
            })
    }

    /// What was typed for the questions of this chat, and whether some of it
    /// may have arrived.
    pub(super) fn words_for_questions(&self) -> Option<(String, bool)> {
        typed_words(self.unsent_answers())
    }

    /// Moves what was typed for questions that can't be answered here any more
    /// to the message box. A choice means nothing without its question, and a
    /// secret goes nowhere.
    pub(super) fn return_answers(&mut self) {
        let words = self.words_for_questions();
        self.answers.clear();
        self.saved_answers.clear();
        if let Some((words, sent)) = words {
            // Whoever is writing goes on where they are.
            self.prepend_to_draft_with_selection(&words, Vec::new(), true);
            self.note_attempt(if sent {
                QUESTION_GONE_IN_DOUBT
            } else {
                QUESTION_GONE
            });
            self.draft_echo_settled = true;
        }
    }

    pub(super) fn restore_answers(&mut self, saved: Vec<UnsentAnswer>) {
        self.saved_answers = saved;
        self.put_answers_back();
    }

    /// Sets aside the answers begun to questions `snapshot` no longer asks, and
    /// closes the notes of refusals it no longer waits for. A question can also
    /// go by another taking its ID, which has to start with no answer.
    pub(super) fn keep_answers_of_gone_questions(&mut self, snapshot: &Snapshot) {
        let shown = Arc::clone(&self.snapshot);
        let asks = |id: &str| {
            let now = snapshot.requests.iter().find(|request| request.id == id);
            let before = shown.requests.iter().find(|request| request.id == id);
            now.is_some_and(|now| before.is_none_or(|before| asks_the_same(before, now)))
        };
        if !self.answers.keys().all(|(id, _)| asks(id)) {
            let gone: Vec<_> = self
                .begun_answers()
                .filter(|answer| !asks(&answer.request))
                .collect();
            self.saved_answers.extend(gone);
            self.answers.retain(|(id, _), _| asks(id));
        }
        self.denial_notes.retain(|id| asks(id));
        // An answer set aside says for itself whether it was sent.
        self.doubtful_answers.retain(|question| {
            self.commands.answering_field(question)
                || snapshot
                    .requests
                    .iter()
                    .filter(|request| request.id == question.request)
                    .any(|request| AskedField::all_of(request).contains(question))
        });
    }

    /// The connection their answers left on is gone, with what became of them.
    pub(super) fn doubt_sent_answers(&mut self) {
        self.doubtful_answers
            .extend(self.commands.sent_answers().cloned());
    }

    /// The provider took the answer to `questions`. What was given to another
    /// question that has the ID of their request stays.
    pub(super) fn answer_accepted(&mut self, questions: &[AskedField]) {
        if questions.is_empty() {
            return;
        }
        let shown = Arc::clone(&self.snapshot);
        for request in &shown.requests {
            for field in &request.fields {
                if questions.contains(&AskedField::of(request, field)) {
                    self.answers.remove(&(request.id.clone(), field.id.clone()));
                }
            }
        }
        self.doubtful_answers
            .retain(|question| !questions.contains(question));
        self.saved_answers.retain(|answer| {
            !(answer.sent && questions.iter().any(|question| question.takes(answer)))
        });
    }

    /// The answer to `questions` failed, or may have arrived all the same.
    pub(super) fn answer_failed(&mut self, questions: &[AskedField], in_doubt: bool) {
        if in_doubt {
            self.doubtful_answers.extend(questions.iter().cloned());
        }
        for answer in &mut self.saved_answers {
            if let Some(question) = questions.iter().find(|question| question.takes(answer)) {
                // One refused after an earlier one in doubt stays in doubt.
                answer.sent &= self.doubtful_answers.contains(question);
            }
        }
        self.put_answers_back();
    }

    /// Fills in the saved answers of each question that is asked again.
    pub(super) fn put_answers_back(&mut self) {
        if self.saved_answers.is_empty() {
            return;
        }
        let snapshot = Arc::clone(&self.snapshot);
        for mut saved in std::mem::take(&mut self.saved_answers) {
            let field = snapshot
                .requests
                .iter()
                .filter(|request| request.id == saved.request)
                .find_map(|request| {
                    let field = request
                        .fields
                        .iter()
                        .find(|field| field.id == saved.field)?;
                    let takes = AskedField::of(request, field).takes(&saved);
                    (!field.secret && takes).then_some(field)
                });
            let Some(field) = field else {
                self.saved_answers.push(saved);
                continue;
            };
            if !field_value::takes_typed(field) {
                // Words have no place among options, also when they read like
                // one: nobody picked it. They wait until the question goes,
                // for the message box, and what was picked comes back.
                let typed = saved.typed.take().filter(|at| *at < saved.values.len());
                if let Some(at) = typed {
                    let words = saved.values.remove(at);
                    self.saved_answers.push(UnsentAnswer {
                        values: vec![words],
                        typed: Some(0),
                        ..saved.clone()
                    });
                }
                // A pick that isn't offered means nothing here.
                saved
                    .values
                    .retain(|value| field_value::offers(field, value));
                if saved.values.is_empty() {
                    continue;
                }
            }
            let value = self
                .answers
                .entry((saved.request.clone(), saved.field.clone()))
                .or_insert_with(|| FieldValue::initial(field));
            if saved.sent {
                self.doubtful_answers.insert(AskedField {
                    request: saved.request.clone(),
                    asked: saved.asked.clone(),
                });
            }
            // What was answered since is newer, and older words wait beside it
            // for the message box. A refusal's note comes back closed, under
            // "Return to your note", so that none is sent unseen.
            if *value == FieldValue::initial(field) {
                *value = FieldValue::restored(field, saved.values, saved.typed);
            } else if saved
                .typed
                .and_then(|at| saved.values.get(at))
                .is_some_and(|words| *words != value.typed)
            {
                self.saved_answers.push(saved);
            }
        }
        // An idle agent waits for none of them. An answer still on its way
        // may have reached it, and a draft still checked against what was
        // sent has to stay as it is.
        if self.connected()
            && !snapshot.busy
            && !snapshot.history_loading
            && snapshot.read_only_reason.is_none()
            && self.draft_echo.is_none()
            && snapshot.requests.is_empty()
            && !self
                .saved_answers
                .iter()
                .any(|answer| self.commands.answering(&answer.request))
        {
            self.return_answers();
        }
    }
}

impl Cagents {
    fn chat_runtimes(&self) -> impl Iterator<Item = &Runtime> {
        self.cards.values().filter_map(|card| match card {
            CardRuntime::Chat(runtime) => Some(&**runtime),
            _ => None,
        })
    }

    /// The chats behind their terminals, with the terminal each is behind.
    fn chats_behind_terminals(&self) -> impl Iterator<Item = (TerminalId, &Runtime)> {
        self.chat_ui
            .parked
            .iter()
            .filter_map(move |(card, runtime)| match &self.card_state(*card)?.kind {
                CardKind::Terminal(terminal) => Some((terminal.id, &**runtime)),
                _ => None,
            })
    }

    /// The answers begun in this window's open chats and not sent. A chat
    /// behind its terminal has its words in the draft kept for that terminal,
    /// so only its choices are here, under the session a chat made of that
    /// terminal takes.
    pub(in crate::app) fn unsent_answers(&self) -> Vec<UnsentAnswer> {
        let shown = |answer: &UnsentAnswer| {
            self.durable.cards.iter().any(|card| {
                card.existence.is_open()
                    && match &card.kind {
                        CardKind::Chat(session) => session.id == answer.chat,
                        CardKind::Terminal(terminal) => terminal.id == answer.chat,
                        _ => false,
                    }
            })
        };
        // A chat that is open here has its own.
        let held = self.chat_ui.unsent_answers.iter().filter(|answer| {
            shown(answer)
                && self
                    .chat_runtimes()
                    .all(|runtime| runtime.session.id != answer.chat)
                && self
                    .chats_behind_terminals()
                    .all(|(terminal, _)| terminal != answer.chat)
        });
        let behind = self
            .chats_behind_terminals()
            .flat_map(|(terminal, runtime)| {
                runtime
                    .unsent_answers()
                    .filter_map(choices_alone)
                    .map(move |answer| UnsentAnswer {
                        chat: terminal,
                        ..answer
                    })
            });
        let mut answers: Vec<_> = held
            .cloned()
            .chain(self.chat_runtimes().flat_map(Runtime::unsent_answers))
            .chain(behind)
            .collect();
        // The chats are in no order of their own, and an order that changed
        // would read as another answer to save.
        answers.sort_by(|a, b| {
            (a.chat.to_string(), &a.request, &a.field).cmp(&(
                b.chat.to_string(),
                &b.request,
                &b.field,
            ))
        });
        answers
    }

    /// What was typed for the questions of `card`'s chat, for a close that
    /// ends them, and whether some of it may have arrived.
    pub(super) fn words_for_questions(&self, card: CardId) -> Option<(String, bool)> {
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => self.chat_ui.parked.get(&card),
        };
        if let Some(runtime) = runtime {
            return runtime.words_for_questions();
        }
        let CardKind::Chat(session) = &self.card_state(card)?.kind else {
            return None;
        };
        let held = self.chat_ui.unsent_answers.iter();
        typed_words(held.filter(|answer| answer.chat == session.id).cloned())
    }

    /// Lets go of the answers begun in `card`'s chat `session`, once its close
    /// has kept their words. A chat that comes back would have them twice.
    pub(super) fn forget_unsent_answers(&mut self, card: CardId, session: TerminalId) {
        self.chat_ui
            .unsent_answers
            .retain(|answer| answer.chat != session);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.answers.clear();
            runtime.saved_answers.clear();
        }
    }
}

impl State {
    /// Gives `runtime` what was saved of its conversation's answers.
    pub(super) fn restore_unsent_answers(&mut self, runtime: &mut Runtime) {
        let saved: Vec<_> = self
            .unsent_answers
            .extract_if(.., |answer| answer.chat == runtime.session.id)
            .collect();
        if !saved.is_empty() {
            runtime.restore_answers(saved);
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::app::chat_ui::tests::{
        chat_runtime, chat_runtime_mut, live_chat_for_provider, settle, visible_text,
    };

    /// A provider's name for a conversation, which a terminal can resume.
    const THREAD: &str = "68f91b66-a707-41cc-8a69-d55bc9fc1d2e";
    const SECRET: &str = "hunter2";

    fn field(id: &str, choices: &[&str], secret: bool) -> chat::Field {
        chat::Field {
            id: id.into(),
            label: id.into(),
            description: format!("Which {id}?"),
            choices: choices
                .iter()
                .map(|id| chat::Choice {
                    id: (*id).into(),
                    label: (*id).into(),
                    description: String::new(),
                })
                .collect(),
            multiple: false,
            secret,
            initial: String::new(),
            choices_only: false,
        }
    }

    fn ask(app: &mut Cagents, card: CardId, title: &str, description: &str) {
        let mut snapshot = (*chat_runtime(app, card).snapshot).clone();
        snapshot.generation += 1;
        snapshot.busy = true;
        snapshot.requests = vec![chat::Request {
            kind: Default::default(),
            id: "1".into(),
            title: title.into(),
            description: description.into(),
            fields: vec![
                field("report", &["first", "second"], false),
                field("why", &[], false),
                field("token", &[], true),
            ],
            actions: vec![chat::Choice {
                id: "submit".into(),
                label: "Submit".into(),
                description: String::new(),
            }],
            subject: None,
        }];
        show_chat_snapshot_for_test(app, card, snapshot);
    }

    fn value(app: &Cagents, card: CardId, field: &str) -> FieldValue {
        chat_runtime(app, card).answers[&("1".to_owned(), field.to_owned())].clone()
    }

    fn answer(app: &Cagents, card: CardId, field: &str) -> Vec<String> {
        value(app, card, field).saved().0
    }

    /// Answers begun are saved as they are given, except to a secret, and
    /// come back to the same question only.
    #[test]
    fn answers_begun_to_a_question_come_back_with_it() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("asks"));
        let target = chat_runtime(&app, card).target;
        ask(&mut app, card, "Before I start", "Two reports");
        assert!(app.unsent_text().is_empty());
        app.navigation_save = None;
        drop(app.update(Message::ChatUi(Action::Field(
            target,
            "1".into(),
            "token".into(),
            "hunter2".into(),
        ))));
        assert!(app.navigation_save.is_none(), "a secret is never saved");
        drop(app.update(Message::ChatUi(Action::Choice(
            target,
            "1".into(),
            "report".into(),
            "second".into(),
        ))));
        assert!(app.navigation_save.is_some(), "answering alone saves it");
        drop(app.update(Message::ChatUi(Action::Field(
            target,
            "1".into(),
            "why".into(),
            "It has the trace".into(),
        ))));
        let saved = app.persistent_workspace().unsent_text.clone();
        assert_eq!(saved.answers.len(), 2);
        assert!(!serde_json::to_string(&saved).unwrap().contains("hunter2"));

        for (title, description, report, why) in [
            (
                "Before I start",
                "Two reports",
                vec!["second"],
                vec!["It has the trace"],
            ),
            ("Another question", "Two reports", vec![], vec![]),
            ("Before I start", "Two other reports", vec![], vec![]),
        ] {
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.answers.clear();
            runtime.restore_answers(Vec::new());
            let mut snapshot = (*runtime.snapshot).clone();
            snapshot.generation += 1;
            snapshot.requests.clear();
            show_chat_snapshot_for_test(&mut app, card, snapshot);
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.restore_answers(saved.answers.clone());
            assert_eq!(app.unsent_text(), saved, "kept until the question is back");
            ask(&mut app, card, title, description);
            assert_eq!(
                answer(&app, card, "report"),
                report,
                "{title}: {description}"
            );
            assert_eq!(answer(&app, card, "why"), why, "{title}: {description}");
            assert!(answer(&app, card, "token").is_empty());
        }

        // Once the agent waits for nothing, no question is left to answer.
        let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
        snapshot.generation += 1;
        snapshot.busy = false;
        snapshot.requests.clear();
        show_chat_snapshot_for_test(&mut app, card, snapshot);
        assert!(app.unsent_text().is_empty());
    }

    /// Asks `card` a question and begins both answers to it.
    pub(in crate::app::chat_ui) fn begin(app: &mut Cagents, card: CardId) {
        let target = chat_runtime(app, card).target;
        ask(app, card, "Before I start", "Two reports");
        for message in [
            Action::Choice(target, "1".into(), "report".into(), "second".into()),
            Action::Field(target, "1".into(), "why".into(), "It has the trace".into()),
        ] {
            drop(app.update(Message::ChatUi(message)));
        }
    }

    /// Types `text` as the secret the question also asks for.
    fn type_token(app: &mut Cagents, card: CardId, text: &str) {
        let target = chat_runtime(app, card).target;
        drop(app.update(Message::ChatUi(Action::Field(
            target,
            "1".into(),
            "token".into(),
            text.into(),
        ))));
    }

    pub(in crate::app::chat_ui) fn type_secret(app: &mut Cagents, card: CardId) {
        type_token(app, card, SECRET);
        assert_eq!(answer(app, card, "token"), [SECRET]);
    }

    /// Nothing this window saves or says has the secret.
    pub(in crate::app::chat_ui) fn assert_secret_is_nowhere(app: &mut Cagents) {
        let saved = app.persistent_workspace();
        assert!(!format!("{saved:?}").contains(SECRET));
        assert!(!format!("{:?}", app.chat_ui.unsent_answers).contains(SECRET));
        for entry in app.notices.recent() {
            assert!(!format!("{:?}", entry.notice).contains(SECRET));
        }
    }

    /// Begins both answers to a question of a chat whose composer has a draft.
    fn begun() -> (Cagents, CardId) {
        begun_with(Provider::Claude, "asks")
    }

    fn begun_with(provider: Provider, thread: &str) -> (Cagents, CardId) {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, provider, Some(thread));
        begin(&mut app, card);
        chat_runtime_mut(&mut app, card)
            .replace_draft(text_editor::Content::with_text("Then tidy up"));
        (app, card)
    }

    /// Switches `card`'s chat to its terminal, which the daemon confirms.
    fn switch_to_terminal(app: &mut Cagents, card: CardId) -> TerminalId {
        let mut session = app.chat_return_session(card).unwrap();
        session.launch.session_id = Some(THREAD.into());
        let proof = session.proof.clone().unwrap();
        let mut terminal = return_terminal(&session).unwrap();
        terminal.continuity = crate::model::TerminalContinuity::Live {
            host_session_id: proof.host_session_id,
            boot_id: proof.boot_id,
            host_incarnation: proof.host_incarnation,
        };
        drop(app.update(Message::ChatUi(Action::Switch(card))));
        let target = app.chat_ui.phases[&card].target();
        let id = terminal.id;
        drop(app.update(Message::ChatUi(Action::HandoffFinished(
            target,
            Ok(Box::new(terminal)),
        ))));
        assert!(app.chat_has_parked_runtime(card));
        id
    }

    /// A Codex chat goes to its terminal with an answer begun. Ending it there
    /// ends the question, so what was typed is kept with the draft.
    #[test]
    fn words_typed_for_a_question_outlive_a_chat_that_ends_as_its_terminal() {
        let (mut app, card) = begun_with(Provider::Codex, THREAD);
        type_secret(&mut app, card);
        let terminal = switch_to_terminal(&mut app, card);

        drop(app.begin_chat_close(card));
        let target = app.chat_ui.phases[&card].target();
        drop(app.update(Message::ChatUi(Action::CloseFinished(target, Ok(())))));

        assert!(!app.chat_has_parked_runtime(card));
        let origin = app.terminal_return_draft(terminal, None).unwrap();
        assert_eq!(
            app.durable.kept_chat_drafts[&origin].text.trim_end(),
            "It has the trace\nThen tidy up"
        );
        assert_secret_is_nowhere(&mut app);
    }

    /// Switched back instead, the chat still has them as answers, once.
    #[test]
    fn answers_begun_wait_behind_the_terminal_of_their_chat() {
        let (mut app, card) = begun_with(Provider::Codex, THREAD);
        switch_to_terminal(&mut app, card);
        assert!(
            app.unsent_text()
                .answers
                .iter()
                .all(|answer| answer.typed.is_none() && answer.values == ["second"]),
            "the words are saved with the draft of the terminal, and only there"
        );
        drop(app.update(Message::ChatUi(Action::Switch(card))));
        assert_eq!(answer(&app, card, "report"), ["second"]);
        assert_eq!(answer(&app, card, "why"), ["It has the trace"]);
        assert_eq!(
            chat_runtime(&app, card).unsent_text().trim_end(),
            "Then tidy up"
        );
        assert!(app.durable.kept_chat_drafts.is_empty());
        assert_eq!(app.unsent_text().answers.len(), 2);
    }

    /// The window closes and opens while the chat is behind its terminal. A
    /// choice made for a question that is still open is shown again, once the
    /// terminal is a chat again.
    #[test]
    fn an_option_picked_behind_a_terminal_outlives_the_window() {
        let (mut app, card) = begun_with(Provider::Codex, THREAD);
        let mut asked = (*chat_runtime(&app, card).snapshot).clone();
        asked.session_id = Some(THREAD.into());
        let terminal = switch_to_terminal(&mut app, card);
        assert_eq!(app.window_close_transient_blocker(), None);
        let saved = app.persistent_workspace().unsent_text.clone();
        let [picked] = &saved.answers[..] else {
            panic!("only the choice is saved here: {:?}", saved.answers);
        };
        assert_eq!(picked.chat, terminal);
        assert_eq!(picked.field, "report");
        assert_eq!(picked.values, ["second"]);

        // The next window has what was saved, and no chat behind the terminal.
        app.chat_ui.parked.remove(&card);
        app.restore_unsent_text(saved.clone());
        assert_eq!(app.unsent_text(), saved, "kept by each save until then");

        drop(app.workspace.resize_viewport(1_200.0));
        drop(app.update(Message::ChatUi(Action::Switch(card))));
        let ready = ready_message_for_pending_switch(&app, card, asked);
        drop(app.update(ready));
        assert_eq!(answer(&app, card, "report"), ["second"]);
        assert_eq!(
            chat_runtime(&app, card).unsent_text().trim_end(),
            "It has the trace\nThen tidy up",
            "the words come back once, in the message box"
        );
        assert_eq!(app.unsent_text().answers, saved.answers);
    }

    /// What is saved doesn't hold the window open. A secret is never saved, so
    /// it does, and the reason names no more than that.
    #[test]
    fn closing_the_window_waits_only_for_a_secret_answer() {
        let (mut app, card) = begun();
        assert_eq!(app.window_close_transient_blocker(), None);
        assert_eq!(app.persistent_workspace().unsent_text.answers.len(), 2);
        assert_eq!(
            chat_runtime(&app, card).transition_blocker(),
            Some("Submit or clear the answer you started first."),
            "a terminal still can't show it"
        );

        type_secret(&mut app, card);
        let window = cosmic::iced::window::Id::unique();
        app.core.set_main_window_id(Some(window));
        drop(app.update(Message::WindowCloseRequested(window)));
        assert_eq!(app.dialogs.transient_work_close, Some(window));
        assert_eq!(
            app.window_close_transient_blocker(),
            Some("Submit or clear the secret answer you started first. Secrets aren't saved.")
        );
        assert_secret_is_nowhere(&mut app);
        drop(app.update(Message::CancelTransientWorkClose));

        type_token(&mut app, card, "");
        assert_eq!(app.window_close_transient_blocker(), None);
    }

    /// The terminal has no field to clear a secret in, so the reason says
    /// where it is, until the question is answered there.
    #[test]
    fn a_secret_answer_behind_a_terminal_says_where_to_clear_it() {
        let (mut app, card) = begun_with(Provider::Codex, THREAD);
        type_secret(&mut app, card);
        switch_to_terminal(&mut app, card);
        assert_eq!(
            app.window_close_transient_blocker(),
            Some(
                "Switch the chat back from its terminal, then submit or clear the secret answer you started. Secrets aren't saved."
            )
        );
        assert_secret_is_nowhere(&mut app);

        let handle = app.chat_ui.parked[&card].handle().unwrap().clone();
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.generation += 1;
        snapshot.requests[0].title = "Another question".into();
        handle.replace_snapshot_for_test(snapshot.clone());
        assert_eq!(
            app.window_close_transient_blocker(),
            None,
            "another question that took its ID isn't the one answered"
        );

        snapshot.generation += 1;
        snapshot.requests.clear();
        handle.replace_snapshot_for_test(snapshot);
        assert_eq!(app.window_close_transient_blocker(), None);
    }

    /// The answer a question came with is not one the reader started.
    #[test]
    fn an_untouched_preset_is_no_answer_begun() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("asks"));
        ask(&mut app, card, "Before I start", "Two reports");
        let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
        snapshot.generation += 1;
        snapshot.requests[0].id = "2".into();
        snapshot.requests[0].fields[0].initial = "first".into();
        show_chat_snapshot_for_test(&mut app, card, snapshot);
        let runtime = chat_runtime(&app, card);
        assert_eq!(
            runtime.answers[&("2".to_owned(), "report".to_owned())].chosen,
            ["first"]
        );
        assert_eq!(runtime.transition_blocker(), None);
        assert_eq!(app.window_close_transient_blocker(), None);
        assert!(!app.shared_chat_has_local_work(card));

        let target = chat_runtime(&app, card).target;
        drop(app.update(Message::ChatUi(Action::Choice(
            target,
            "2".into(),
            "report".into(),
            "second".into(),
        ))));
        assert!(chat_runtime(&app, card).transition_blocker().is_some());
        assert!(app.shared_chat_has_local_work(card));
    }

    /// The question can go before the agent is idle. What was typed for it
    /// still keeps the pane when another window deletes its channel.
    #[test]
    fn words_typed_for_a_question_that_is_gone_are_local_work() {
        let (mut app, card) = begun();
        chat_runtime_mut(&mut app, card).replace_draft(text_editor::Content::new());
        let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
        snapshot.generation += 1;
        snapshot.requests.clear();
        show_chat_snapshot_for_test(&mut app, card, snapshot);
        assert!(!chat_runtime(&app, card).has_unsent_words_or_attachments());
        assert!(app.shared_chat_has_local_work(card));
    }

    /// Another window gives the pane a different conversation. The words go to
    /// the copy kept beside it, which has no question to show them in, with
    /// the attachments the device never received.
    #[test]
    fn words_typed_for_a_question_stay_with_the_conversation_a_pane_lost() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("asks"));
        begin(&mut app, card);
        type_secret(&mut app, card);
        let runtime = chat_runtime_mut(&mut app, card);
        assert!(!runtime.has_unsent_words_or_attachments());
        runtime.connection = Connection::AwaitingAdmission;
        let mut pane = crate::workspace_model::views::Pane::from_card(
            app.card_state(card).unwrap(),
            app.durable.card_scopes.get(&card).cloned(),
        )
        .unwrap();
        let CardKind::Chat(session) = &mut pane.kind else {
            unreachable!()
        };
        session.id = TerminalId::new();
        session.launch.session_id = Some("another-thread".into());

        let (task, copy) = app.admit_shared_chat(&pane);
        drop(task);

        let copy = copy.expect("the words have a pane of their own");
        let runtime = chat_runtime(&app, copy);
        assert_eq!(runtime.unsent_text().trim_end(), "It has the trace");
        assert!(runtime.answers.is_empty());
        assert_eq!(chat_composer_note_for_test(&app, copy), Some(QUESTION_GONE));
        assert!(app.unsent_text().answers.is_empty());
        assert_secret_is_nowhere(&mut app);

        let image =
            clipboard_image::Image::try_from((b"image".to_vec(), "image/png".to_owned())).unwrap();
        chat_runtime_mut(&mut app, copy)
            .attachment_inserts
            .leave_unsent_for_test(image, PathBuf::from("/fixture/notes.txt"));
        let said = visible_text(&app, copy).join("\n");
        assert!(said.contains("It has the trace"), "{said}");
        assert!(said.contains("notes.txt"), "{said}");
    }

    /// The agent moves on without an answer: what was typed goes to the
    /// message box once it is idle, and a choice means nothing any more.
    #[test]
    fn words_typed_for_a_question_that_is_gone_go_to_the_message_box() {
        let (mut app, card) = begun();
        for busy in [true, false] {
            let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
            snapshot.generation += 1;
            snapshot.busy = busy;
            snapshot.requests.clear();
            show_chat_snapshot_for_test(&mut app, card, snapshot);
            let (saved, draft) = if busy {
                (2, "Then tidy up")
            } else {
                (0, "It has the trace\nThen tidy up")
            };
            assert_eq!(app.unsent_text().answers.len(), saved);
            assert_eq!(chat_runtime(&app, card).unsent_text().trim_end(), draft);
        }
    }

    /// Words that read just like an option are still words: after a restart
    /// they are back in the box with no option chosen, and when the question
    /// is answered in another window they go to the message box.
    #[test]
    fn words_that_read_like_an_option_are_kept_as_words() {
        let (mut app, card) = begun();
        let target = chat_runtime(&app, card).target;
        for (field, text) in [("report", "first"), ("why", "")] {
            drop(app.update(Message::ChatUi(Action::Field(
                target,
                "1".into(),
                field.into(),
                text.into(),
            ))));
        }
        let saved = app.persistent_workspace().unsent_text.answers.clone();
        assert_eq!(saved.len(), 1);
        // An older version reads the same text.
        assert_eq!(saved[0].values, ["first"]);

        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.answers.clear();
        let mut snapshot = (*runtime.snapshot).clone();
        snapshot.generation += 1;
        snapshot.requests.clear();
        show_chat_snapshot_for_test(&mut app, card, snapshot);
        app.chat_runtime_mut(target).unwrap().restore_answers(saved);
        ask(&mut app, card, "Before I start", "Two reports");
        let words = FieldValue {
            chosen: Vec::new(),
            typed: "first".into(),
        };
        assert_eq!(value(&app, card, "report"), words);

        let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
        snapshot.generation += 1;
        snapshot.busy = false;
        snapshot.requests.clear();
        show_chat_snapshot_for_test(&mut app, card, snapshot);
        assert_eq!(
            chat_runtime(&app, card).unsent_text().trim_end(),
            "first\nThen tidy up"
        );
    }

    /// Ending the chat ends its question, so what was typed for it is kept
    /// with the draft, whether or not the question is still asked, and says
    /// when it may have arrived. While the agent goes on it stays an answer.
    #[test]
    fn words_typed_for_a_question_are_kept_when_its_chat_ends() {
        for (asked, sent, draft, text) in [
            (
                true,
                false,
                "Then tidy up",
                "It has the trace\nThen tidy up",
            ),
            (true, false, "", "It has the trace"),
            (
                false,
                false,
                "Then tidy up",
                "It has the trace\nThen tidy up",
            ),
            (true, true, "Then tidy up", "It has the trace\nThen tidy up"),
        ] {
            let (mut app, card) = begun();
            let target = chat_runtime(&app, card).target;
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.replace_draft(text_editor::Content::with_text(draft));
            if sent {
                doubt(runtime);
            }
            if !asked {
                let mut snapshot = (*runtime.snapshot).clone();
                snapshot.generation += 1;
                snapshot.requests.clear();
                show_chat_snapshot_for_test(&mut app, card, snapshot);
            }
            assert_eq!(app.draft_to_keep(card, None).text.trim_end(), draft);
            assert!(app.close_keeps_unsent(card, dialog_ui::Question::StopWorkingChat));

            drop(app.update(Message::EndCard(card)));
            assert!(app.chat_close_asked(card));
            drop(app.update(Message::ConfirmChatClose));

            let kept = &app.durable.kept_chat_drafts[&card];
            assert_eq!(kept.text.trim_end(), text);
            assert_eq!(kept.sending, sent);
            assert!(app.chat_ui.unsent_answers.is_empty());
        }
    }

    /// A provider that exits leaves its question on screen, and nothing that a
    /// close would stop. The close then asks nothing, and keeps the words.
    #[test]
    fn words_typed_for_a_question_whose_provider_exited_are_kept_by_a_close() {
        let (mut app, card) = begun();
        type_secret(&mut app, card);
        let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
        snapshot.generation += 1;
        snapshot.busy = false;
        snapshot.exited = true;
        show_chat_snapshot_for_test(&mut app, card, snapshot);
        assert!(app.chat_working_session(card).is_none());

        drop(app.update(Message::EndCard(card)));
        assert!(!app.chat_close_asked(card));

        let kept = &app.durable.kept_chat_drafts[&card];
        assert_eq!(kept.text.trim_end(), "It has the trace\nThen tidy up");
        assert!(!kept.sending);
        assert!(app.chat_ui.unsent_answers.is_empty());
        assert_secret_is_nowhere(&mut app);
    }

    /// The question can go while nobody sees the chat, which holds only what
    /// it needs meanwhile.
    #[test]
    fn words_typed_outlive_a_question_that_goes_while_its_chat_is_hidden() {
        let (mut app, card) = begun();
        let target = chat_runtime(&app, card).target;
        let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
        snapshot.generation += 1;
        snapshot.requests.clear();
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.show(false);
        runtime.cool();
        runtime
            .handle()
            .unwrap()
            .replace_snapshot_for_test(snapshot.clone());
        runtime.refresh();
        assert!(runtime.snapshot.requests.is_empty());
        assert_eq!(app.unsent_text().answers.len(), 2);

        snapshot.generation += 1;
        snapshot.busy = false;
        show_chat_snapshot_for_test(&mut app, card, snapshot);
        assert_eq!(
            chat_runtime(&app, card).unsent_text().trim_end(),
            "It has the trace\nThen tidy up"
        );
    }

    /// A restarted agent numbers its questions from the start, so another can
    /// take the ID of the one being answered, seen or not. It starts empty,
    /// and what was typed goes where it does for a question that is gone.
    #[test]
    fn another_question_with_the_same_id_starts_empty() {
        for hidden in [false, true] {
            let (mut app, card) = begun();
            type_secret(&mut app, card);
            // Published again, it is still the question being answered.
            ask(&mut app, card, "Before I start", "Two reports");
            assert_eq!(answer(&app, card, "report"), ["second"]);
            assert_eq!(answer(&app, card, "why"), ["It has the trace"]);
            assert_eq!(answer(&app, card, "token"), [SECRET]);

            if hidden {
                let runtime = chat_runtime_mut(&mut app, card);
                let mut snapshot = (*runtime.snapshot).clone();
                snapshot.generation += 1;
                snapshot.requests[0].title = "Another question".into();
                runtime.show(false);
                runtime.cool();
                runtime
                    .handle()
                    .unwrap()
                    .replace_snapshot_for_test(snapshot);
                runtime.refresh();
                assert_eq!(runtime.snapshot.requests[0].title, "Another question");
                assert_eq!(app.unsent_text().answers.len(), 2);
                chat_runtime_mut(&mut app, card).show(true);
            }
            ask(&mut app, card, "Another question", "Two reports");
            for field in ["report", "why", "token"] {
                assert!(answer(&app, card, field).is_empty(), "{field}, {hidden}");
            }
            assert_eq!(app.unsent_text().answers.len(), 2);
            assert_secret_is_nowhere(&mut app);

            let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
            snapshot.generation += 1;
            snapshot.busy = false;
            snapshot.requests.clear();
            show_chat_snapshot_for_test(&mut app, card, snapshot);
            assert_eq!(
                chat_runtime(&app, card).unsent_text().trim_end(),
                "It has the trace\nThen tidy up"
            );
            assert_eq!(chat_composer_note_for_test(&app, card), Some(QUESTION_GONE));
        }
    }

    /// The answer to the question shown may have arrived.
    fn doubt(runtime: &mut Runtime) {
        let questions = AskedField::all_of(&runtime.snapshot.requests[0]);
        runtime.answer_failed(&questions, true);
    }

    /// Asks `card` another question under the same ID, and types for it.
    fn ask_another(app: &mut Cagents, card: CardId) {
        ask(app, card, "Another question", "Two reports");
        let target = chat_runtime(app, card).target;
        drop(app.update(Message::ChatUi(Action::Field(
            target,
            "1".into(),
            "why".into(),
            "It is newer".into(),
        ))));
    }

    /// Sends the answer to the question shown.
    pub(in crate::app::chat_ui) fn submit_answer(app: &mut Cagents, card: CardId) {
        let target = chat_runtime(app, card).target;
        drop(app.enqueue_chat_command(
            target,
            Command::Answer {
                request_id: "1".into(),
                action: "submit".into(),
                answers: Vec::new(),
            },
            Carrying::Nothing,
            None,
            LatestReader::Follow,
        ));
        assert!(chat_runtime(app, card).commands.answering("1"));
    }

    /// What `app` has begun to answer, in order, and whether each may have
    /// arrived.
    fn begun_values(app: &Cagents) -> Vec<(String, bool)> {
        let answers = app.unsent_text().answers.into_iter();
        let mut values: Vec<_> = answers
            .map(|answer| (answer.values.join(" "), answer.sent))
            .collect();
        values.sort();
        values
    }

    fn values(expected: &[(&str, bool)]) -> Vec<(String, bool)> {
        expected
            .iter()
            .map(|(value, sent)| ((*value).to_owned(), *sent))
            .collect()
    }

    /// An answer that may have arrived was to the question it was given to,
    /// not to the one that has its ID now, whose own answer settles neither
    /// its words nor its doubt.
    #[test]
    fn another_question_with_the_same_id_is_not_in_doubt() {
        let older = [("It has the trace", true), ("second", true)];
        let both = [older[0], ("It is newer", false), older[1]];
        for (result, left) in [
            (Ok(()), &older[..]),
            (Err("The agent refused the answer".to_owned()), &both[..]),
        ] {
            let (mut app, card) = begun();
            doubt(chat_runtime_mut(&mut app, card));
            ask_another(&mut app, card);
            assert_eq!(begun_values(&app), values(&both));

            submit_answer(&mut app, card);
            settle(&mut app, card, result);
            assert_eq!(begun_values(&app), values(left));
        }
    }

    /// The outcome of an answer can come once another question has its ID. It
    /// is not the outcome of what was typed for that one.
    #[test]
    fn a_late_outcome_leaves_another_question_with_the_same_id_alone() {
        let newer = ("It is newer", false);
        for (result, left) in [
            (Ok(()), vec![newer]),
            (
                Err("The agent refused the answer".to_owned()),
                vec![("It has the trace", false), newer, ("second", false)],
            ),
        ] {
            let (mut app, card) = begun();
            submit_answer(&mut app, card);
            ask_another(&mut app, card);
            assert_eq!(
                begun_values(&app),
                values(&[("It has the trace", true), newer, ("second", true)])
            );

            settle(&mut app, card, result);
            assert_eq!(begun_values(&app), values(&left));
        }
    }

    /// The same words can ask for what isn't secret, or offer other options.
    /// A secret never stands where it would be saved, nor a pick where it is
    /// no longer offered.
    #[test]
    fn a_question_in_the_same_words_takes_only_answers_it_allows() {
        let (mut app, card) = begun();
        type_secret(&mut app, card);
        let publish = |app: &mut Cagents, change: &dyn Fn(&mut [chat::Field])| {
            let mut snapshot = (*chat_runtime(app, card).snapshot).clone();
            snapshot.generation += 1;
            change(&mut snapshot.requests[0].fields);
            show_chat_snapshot_for_test(app, card, snapshot);
        };
        publish(&mut app, &|fields| fields[2].secret = false);
        assert!(answer(&app, card, "token").is_empty());
        assert_eq!(answer(&app, card, "report"), ["second"]);
        assert_eq!(answer(&app, card, "why"), ["It has the trace"]);
        assert_secret_is_nowhere(&mut app);

        for (offered, picked) in [
            (["second", "third"], vec!["second"]),
            (["first", "third"], vec![]),
        ] {
            publish(&mut app, &|fields| {
                fields[0] = chat::Field {
                    choices_only: true,
                    ..field("report", &offered, false)
                };
            });
            assert_eq!(value(&app, card, "report").chosen, picked);
            assert_eq!(answer(&app, card, "why"), ["It has the trace"]);
        }

        // Words have no place among options, and wait for the message box.
        publish(&mut app, &|fields| {
            fields[1] = chat::Field {
                choices_only: true,
                ..field("why", &["trace", "size"], false)
            };
        });
        assert!(answer(&app, card, "why").is_empty());
        assert_eq!(begun_values(&app), values(&[("It has the trace", false)]));
        end_question(&mut app, card);
        assert_eq!(
            chat_runtime(&app, card).unsent_text().trim_end(),
            "It has the trace\nThen tidy up"
        );
        assert_eq!(chat_composer_note_for_test(&app, card), Some(QUESTION_GONE));
    }

    /// Types a word that reads just like an option as the only answer begun,
    /// and gives back what was asked.
    fn type_an_option(app: &mut Cagents, card: CardId) -> Vec<chat::Request> {
        let target = chat_runtime(app, card).target;
        for (field, text) in [("report", "first"), ("why", "")] {
            drop(app.update(Message::ChatUi(Action::Field(
                target,
                "1".into(),
                field.into(),
                text.into(),
            ))));
        }
        chat_runtime(app, card).snapshot.requests.clone()
    }

    /// Asks `requests` again with nothing but the options to answer the first
    /// field. The word typed for it is no pick, and goes to the message box
    /// once the question ends.
    fn assert_word_waits_beside_options(
        app: &mut Cagents,
        card: CardId,
        mut requests: Vec<chat::Request>,
    ) {
        requests[0].fields[0].choices_only = true;
        let mut snapshot = (*chat_runtime(app, card).snapshot).clone();
        snapshot.generation += 1;
        snapshot.requests = requests;
        show_chat_snapshot_for_test(app, card, snapshot);
        assert_eq!(value(app, card, "report"), FieldValue::default());
        assert_eq!(begun_values(app), values(&[("first", false)]));

        end_question(app, card);
        assert_eq!(
            chat_runtime(app, card).unsent_text().trim_end(),
            "first\nThen tidy up"
        );
        assert_eq!(chat_composer_note_for_test(app, card), Some(QUESTION_GONE));
    }

    #[test]
    fn a_word_typed_like_an_option_is_not_picked_when_only_options_are_left() {
        let (mut app, card) = begun();
        let requests = type_an_option(&mut app, card);
        assert_word_waits_beside_options(&mut app, card, requests);
    }

    /// The same where the window closed before the question came back.
    #[test]
    fn a_word_typed_like_an_option_is_not_picked_after_a_restart() {
        let (mut app, card) = begun();
        let requests = type_an_option(&mut app, card);
        let saved = serde_json::to_string(&app.persistent_workspace().unsent_text).unwrap();

        app.stash_unsent_chat(card);
        let mut runtime = match app.cards.remove(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime,
            _ => unreachable!("the chat is open"),
        };
        runtime.replace_draft(text_editor::Content::new());
        runtime.answers.clear();
        let mut snapshot = (*runtime.snapshot).clone();
        snapshot.generation += 1;
        snapshot.requests.clear();
        let handle = runtime.handle().unwrap();
        handle.replace_snapshot_for_test(snapshot.clone());
        runtime.snapshot = Arc::new(snapshot);
        app.restore_unsent_text(serde_json::from_str(&saved).unwrap());
        app.restore_saved_draft(card, &mut runtime);
        app.cards.insert(card, CardRuntime::Chat(runtime));

        assert_word_waits_beside_options(&mut app, card, requests);
    }

    /// What was picked beside the word comes back as picked, and the word is
    /// still there when the question has its box again.
    #[test]
    fn a_pick_beside_a_word_typed_like_an_option_comes_back() {
        let (mut app, card) = begun();
        let publish = |app: &mut Cagents, multiple: bool, choices_only: bool| {
            let mut snapshot = (*chat_runtime(app, card).snapshot).clone();
            snapshot.generation += 1;
            let field = &mut snapshot.requests[0].fields[0];
            field.multiple = multiple;
            field.choices_only = choices_only;
            show_chat_snapshot_for_test(app, card, snapshot);
        };
        publish(&mut app, true, false);
        type_an_option(&mut app, card);
        for choices_only in [true, false] {
            publish(&mut app, true, choices_only);
            let picked = FieldValue {
                chosen: vec!["second".into()],
                typed: String::new(),
            };
            assert_eq!(value(&app, card, "report"), picked);
            assert_eq!(
                begun_values(&app),
                values(&[("first", false), ("second", false)])
            );
        }
        end_question(&mut app, card);
        assert_eq!(
            chat_runtime(&app, card).unsent_text().trim_end(),
            "first\nThen tidy up"
        );
    }

    /// The agent goes idle without the question.
    fn end_question(app: &mut Cagents, card: CardId) {
        let mut snapshot = (*chat_runtime(app, card).snapshot).clone();
        snapshot.generation += 1;
        snapshot.busy = false;
        snapshot.requests.clear();
        show_chat_snapshot_for_test(app, card, snapshot);
    }

    /// Answers the request shown with what was given to it, behind a command
    /// still on its way, and has another command wait behind the answer.
    fn queue_answer(app: &mut Cagents, card: CardId, action: &str) {
        let runtime = chat_runtime(app, card);
        let target = runtime.target;
        let answers = runtime.answers_with(&runtime.snapshot.requests[0], action);
        let answer = Command::Answer {
            request_id: "1".into(),
            action: action.into(),
            answers,
        };
        for command in [Command::RefreshPermissions, answer, Command::Refresh] {
            let sent = app.enqueue_chat_command(
                target,
                command,
                Carrying::Nothing,
                None,
                LatestReader::Follow,
            );
            assert!(sent.is_some());
        }
        let commands = &chat_runtime(app, card).commands;
        assert!(commands.in_flight().unwrap().answer().is_none());
        assert!(commands.answering("1"));
    }

    /// Whether the answer [`queue_answer`] left waiting goes once the command
    /// ahead of it is answered. If not, the one behind it does.
    fn queued_answer_goes(app: &mut Cagents, card: CardId) -> bool {
        settle(app, card, Ok(()));
        let commands = &chat_runtime(app, card).commands;
        let next = commands.in_flight().expect("nothing is stuck");
        let goes = next.answer().is_some();
        assert_eq!(next.page.is_none(), goes);
        assert_eq!(commands.answering("1"), goes);
        goes
    }

    /// An answer that waited its turn isn't sent to another question that took
    /// the ID meanwhile. What was typed was never sent, and goes where it does
    /// for a question that is gone.
    #[test]
    fn a_queued_answer_is_not_sent_to_another_question() {
        let (mut app, card) = begun();
        type_secret(&mut app, card);
        queue_answer(&mut app, card, "submit");
        ask(&mut app, card, "Another question", "Two reports");

        assert!(!queued_answer_goes(&mut app, card));
        for field in ["report", "why", "token"] {
            assert!(answer(&app, card, field).is_empty(), "{field}");
        }
        assert_eq!(
            begun_values(&app),
            values(&[("It has the trace", false), ("second", false)])
        );
        assert_eq!(
            chat_composer_note_for_test(&app, card),
            Some(ANSWER_NOT_SENT)
        );
        assert_secret_is_nowhere(&mut app);

        end_question(&mut app, card);
        assert_eq!(
            chat_runtime(&app, card).unsent_text().trim_end(),
            "It has the trace\nThen tidy up"
        );
        assert_eq!(chat_composer_note_for_test(&app, card), Some(QUESTION_GONE));
    }

    /// A choice made on one approval never answers another, also where only
    /// what the choice does is different. The same request goes on being
    /// answered when it says more of itself.
    #[test]
    fn a_queued_choice_answers_only_the_request_it_was_made_on() {
        let command = |literal: &str| {
            Some(Box::new(chat::Subject {
                literal: literal.into(),
                ..chat::Subject::default()
            }))
        };
        let choice = |id: &str, description: &str| chat::Choice {
            id: id.into(),
            label: id.into(),
            description: description.into(),
        };
        let read = chat::Request {
            kind: chat::RequestKind::Approval,
            id: "1".into(),
            title: "Command approval".into(),
            description: "ls".into(),
            fields: Vec::new(),
            actions: vec![choice("allow", ""), choice(chat::DENY, "")],
            subject: None,
        };
        let another = chat::Request {
            description: "rm -r build".into(),
            ..read.clone()
        };
        let other_choice = chat::Request {
            actions: vec![choice("allow", "Until this chat closes")],
            ..read.clone()
        };
        let says_more = chat::Request {
            actions: [read.actions.clone(), vec![choice("cancel", "")]].concat(),
            subject: command("ls"),
            ..read.clone()
        };
        let other_parts = chat::Request {
            subject: command("rm -r build"),
            ..read.clone()
        };
        for (read, open, goes) in [
            (&read, &read, true),
            (&read, &says_more, true),
            (&read, &another, false),
            (&read, &other_choice, false),
            (&says_more, &other_parts, false),
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat_for_provider(&mut app, Provider::Codex, Some("asks"));
            let publish = |app: &mut Cagents, request: &chat::Request| {
                let mut snapshot = (*chat_runtime(app, card).snapshot).clone();
                snapshot.generation += 1;
                snapshot.busy = true;
                snapshot.requests = vec![request.clone()];
                show_chat_snapshot_for_test(app, card, snapshot);
            };
            publish(&mut app, read);
            queue_answer(&mut app, card, "allow");
            publish(&mut app, open);
            assert_eq!(queued_answer_goes(&mut app, card), goes, "{open:?}");
        }
    }

    /// Options that come later leave a queued answer to its question.
    #[test]
    fn a_queued_answer_goes_to_its_question_with_more_options() {
        let (mut app, card) = begun();
        queue_answer(&mut app, card, "submit");
        let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
        snapshot.generation += 1;
        snapshot.requests[0].fields[0] = field("report", &["first", "second", "third"], false);
        show_chat_snapshot_for_test(&mut app, card, snapshot);
        assert!(queued_answer_goes(&mut app, card));
    }

    /// The note begun for one refusal is neither open nor written for another
    /// approval that has its ID.
    #[test]
    fn a_denial_note_stays_out_of_another_approval_with_the_same_id() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("asks"));
        let target = chat_runtime(&app, card).target;
        let approve = |app: &mut Cagents, command: &str| {
            let mut snapshot = (*chat_runtime(app, card).snapshot).clone();
            snapshot.generation += 1;
            snapshot.busy = true;
            snapshot.requests = vec![chat::Request {
                kind: chat::RequestKind::Approval,
                id: "1".into(),
                title: "Claude: Bash".into(),
                description: command.into(),
                fields: vec![field(chat::DENIAL_NOTE, &[], false)],
                actions: vec![chat::Choice {
                    id: chat::DENY.into(),
                    label: "Deny".into(),
                    description: String::new(),
                }],
                subject: None,
            }];
            show_chat_snapshot_for_test(app, card, snapshot);
        };
        approve(&mut app, "rm -r build");
        for message in [
            Action::DenialNote(target, "1".into(), true),
            Action::Field(
                target,
                "1".into(),
                chat::DENIAL_NOTE.into(),
                "Keep the build".into(),
            ),
        ] {
            drop(app.update(Message::ChatUi(message)));
        }
        approve(&mut app, "rm -r build");
        assert!(chat_runtime(&app, card).denial_notes.contains("1"));
        assert_eq!(answer(&app, card, chat::DENIAL_NOTE), ["Keep the build"]);

        approve(&mut app, "ls");
        assert!(chat_runtime(&app, card).denial_notes.is_empty());
        assert!(answer(&app, card, chat::DENIAL_NOTE).is_empty());
        assert_eq!(app.unsent_text().answers.len(), 1);
    }

    /// A chat that opens again in its pane has them, under the session that
    /// goes on with it, and they are saved once meanwhile.
    #[test]
    fn answers_begun_outlive_the_runtime_that_held_them() {
        let (mut app, card) = begun();
        app.stash_unsent_chat(card);
        assert_eq!(app.unsent_text().answers.len(), 2);

        let mut next = chat_runtime(&app, card).session.clone();
        next.id = TerminalId::new();
        app.stash_for_reopen(card, &next);
        let held = &app.chat_ui.unsent_answers;
        assert_eq!(held.len(), 2);
        assert!(held.iter().all(|answer| answer.chat == next.id));
    }

    /// Opened again on an agent that is already idle, the words join the
    /// draft that was saved beside them.
    #[test]
    fn words_typed_join_the_saved_draft_of_a_chat_opened_again() {
        let (mut app, card) = begun();
        let snapshot = {
            let runtime = chat_runtime(&app, card);
            let mut snapshot = (*runtime.snapshot).clone();
            snapshot.busy = false;
            snapshot.requests.clear();
            snapshot
        };
        app.stash_unsent_chat(card);
        let mut runtime = match app.cards.remove(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime,
            _ => unreachable!("the chat is open"),
        };
        runtime.replace_draft(text_editor::Content::new());
        runtime.answers.clear();
        runtime.snapshot = Arc::new(snapshot);
        app.restore_saved_draft(card, &mut runtime);
        app.cards.insert(card, CardRuntime::Chat(runtime));
        let runtime = chat_runtime(&app, card);
        assert_eq!(
            runtime.unsent_text().trim_end(),
            "It has the trace\nThen tidy up"
        );
        assert!(runtime.saved_answers.is_empty());
        assert_eq!(chat_composer_note_for_test(&app, card), Some(QUESTION_GONE));
    }

    /// Words are found among the choices, and an answer that may have arrived
    /// says so.
    #[test]
    fn an_answer_in_doubt_comes_back_as_one() {
        let (mut app, card) = begun();
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.answers.insert(
            ("1".into(), "report".into()),
            FieldValue {
                chosen: vec!["first".into()],
                typed: "Neither of them".into(),
            },
        );
        runtime.answers.remove(&("1".into(), "why".into()));
        doubt(runtime);
        let mut snapshot = (*runtime.snapshot).clone();
        snapshot.generation += 1;
        snapshot.busy = false;
        snapshot.requests.clear();
        show_chat_snapshot_for_test(&mut app, card, snapshot);
        let runtime = chat_runtime(&app, card);
        assert_eq!(
            runtime.unsent_text().trim_end(),
            "Neither of them\nThen tidy up"
        );
        assert!(runtime.doubtful_answers.is_empty());
        assert_eq!(
            chat_composer_note_for_test(&app, card),
            Some(QUESTION_GONE_IN_DOUBT)
        );
    }

    /// The question goes while its answer is on its way, beside words for an
    /// older one that had the same ID. The connection then goes too.
    #[test]
    fn an_answer_lost_with_its_connection_is_in_doubt() {
        let (mut app, card) = begun();
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        let older = UnsentAnswer {
            chat: runtime.session.id,
            request: "1".into(),
            field: "why".into(),
            asked: "another question".into(),
            values: vec!["For the older one".into()],
            typed: Some(0),
            sent: false,
        };
        runtime.saved_answers.push(older.clone());
        submit_answer(&mut app, card);
        let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
        snapshot.generation += 1;
        snapshot.requests.clear();
        show_chat_snapshot_for_test(&mut app, card, snapshot);
        let saved = &chat_runtime(&app, card).saved_answers;
        assert_eq!(saved.iter().filter(|answer| answer.sent).count(), 2);

        chat_runtime(&app, card)
            .handle()
            .unwrap()
            .disconnect_for_test();
        settle(&mut app, card, Err("Chat daemon disconnected".into()));
        let saved = &chat_runtime(&app, card).saved_answers;
        assert_eq!(saved.iter().filter(|answer| answer.sent).count(), 2);
        assert!(saved.contains(&older));
    }
}
