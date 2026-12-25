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

/// Said over the message box that has the words typed for a question.
const QUESTION_GONE: &str =
    "The question you were answering is no longer open. What you typed is here.";

/// Said instead when an answer to it was sent and may have arrived.
const QUESTION_GONE_IN_DOUBT: &str = "The question you answered is no longer open, and your \
     answer may have reached the agent. What you typed is here.";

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
                UnsentAnswer {
                    chat: self.session.id,
                    request: request.id.clone(),
                    field: field.id.clone(),
                    asked: asked(request, field),
                    values,
                    typed,
                    sent: self.doubtful_answers.contains(&request.id)
                        || self.commands.answering(&request.id),
                }
            })
    }

    pub(super) fn restore_answers(&mut self, saved: Vec<UnsentAnswer>) {
        self.saved_answers = saved;
        self.put_answers_back();
    }

    /// Sets aside the answers begun to questions `snapshot` no longer asks.
    pub(super) fn keep_answers_of_gone_questions(&mut self, snapshot: &Snapshot) {
        let asks = |id: &str| snapshot.requests.iter().any(|request| request.id == id);
        if !self.answers.keys().all(|(id, _)| asks(id)) {
            let gone: Vec<_> = self
                .begun_answers()
                .filter(|answer| !asks(&answer.request))
                .collect();
            self.saved_answers.extend(gone);
            self.answers.retain(|(id, _), _| asks(id));
        }
        // An answer set aside says for itself whether it was sent.
        self.doubtful_answers
            .retain(|id| asks(id) || self.commands.answering(id));
    }

    /// The connection their answers left on is gone, with what became of them.
    pub(super) fn doubt_sent_answers(&mut self) {
        let sent: Vec<_> = self.commands.sent_answers().map(str::to_owned).collect();
        self.doubtful_answers.extend(sent);
    }

    /// The answer to `request` failed, or may have arrived all the same.
    pub(super) fn answer_failed(&mut self, request: &str, in_doubt: bool) {
        if in_doubt {
            self.doubtful_answers.insert(request.to_owned());
        }
        // One refused after an earlier one in doubt stays in doubt.
        let sent = self.doubtful_answers.contains(request);
        for answer in &mut self.saved_answers {
            if answer.request == request && answer.sent {
                answer.sent = sent;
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
        for saved in std::mem::take(&mut self.saved_answers) {
            let field = snapshot
                .requests
                .iter()
                .filter(|request| request.id == saved.request)
                .find_map(|request| {
                    let field = request
                        .fields
                        .iter()
                        .find(|field| field.id == saved.field)?;
                    (!field.secret && asked(request, field) == saved.asked).then_some(field)
                });
            let Some(field) = field else {
                self.saved_answers.push(saved);
                continue;
            };
            if !field_value::takes_typed(field)
                && !saved
                    .values
                    .iter()
                    .all(|value| field_value::offers(field, value))
            {
                continue;
            }
            let value = self
                .answers
                .entry((saved.request.clone(), saved.field))
                .or_insert_with(|| FieldValue::initial(field));
            if saved.sent {
                self.doubtful_answers.insert(saved.request.clone());
            }
            // What was answered since is newer. A refusal's note comes back
            // closed, under "Return to your note", so that none is sent unseen.
            if *value == FieldValue::initial(field) {
                *value = FieldValue::restored(field, saved.values, saved.typed);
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
            // Last, since it takes the answers.
            && let Some((words, sent)) = typed_words(std::mem::take(&mut self.saved_answers))
        {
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
}

impl Cagents {
    fn chat_runtimes(&self) -> impl Iterator<Item = &Runtime> {
        let open = self.cards.values().filter_map(|card| match card {
            CardRuntime::Chat(runtime) => Some(runtime),
            _ => None,
        });
        self.chat_ui
            .parked
            .values()
            .chain(open)
            .map(|runtime| &**runtime)
    }

    /// The answers begun in this window's open chats and not sent.
    pub(in crate::app) fn unsent_answers(&self) -> Vec<UnsentAnswer> {
        let shown = |answer: &UnsentAnswer| {
            self.durable.cards.iter().any(|card| {
                card.existence.is_open()
                    && matches!(&card.kind, CardKind::Chat(session) if session.id == answer.chat)
            })
        };
        // A chat that is open here has its own.
        let held = self.chat_ui.unsent_answers.iter().filter(|answer| {
            shown(answer)
                && self
                    .chat_runtimes()
                    .all(|runtime| runtime.session.id != answer.chat)
        });
        let mut answers: Vec<_> = held
            .cloned()
            .chain(self.chat_runtimes().flat_map(Runtime::unsent_answers))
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
        let CardKind::Chat(session) = &self.card_state(card)?.kind else {
            return None;
        };
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => typed_words(runtime.unsent_answers()),
            _ => typed_words(
                self.chat_ui
                    .unsent_answers
                    .iter()
                    .filter(|answer| answer.chat == session.id)
                    .cloned(),
            ),
        }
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

    /// Gives `runtime` what was saved of its conversation's answers.
    pub(super) fn restore_unsent_answers(&mut self, runtime: &mut Runtime) {
        let saved: Vec<_> = self
            .chat_ui
            .unsent_answers
            .extract_if(.., |answer| answer.chat == runtime.session.id)
            .collect();
        if !saved.is_empty() {
            runtime.restore_answers(saved);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::chat_ui::tests::{chat_runtime, live_chat_for_provider, settle};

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

    /// Begins both answers to a question of a chat whose composer has a draft.
    fn begun() -> (Cagents, CardId) {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("asks"));
        let target = chat_runtime(&app, card).target;
        ask(&mut app, card, "Before I start", "Two reports");
        for message in [
            Action::Choice(target, "1".into(), "report".into(), "second".into()),
            Action::Field(target, "1".into(), "why".into(), "It has the trace".into()),
        ] {
            drop(app.update(Message::ChatUi(message)));
        }
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("Then tidy up"));
        (app, card)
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
                runtime.answer_failed("1", true);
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
        runtime.answer_failed("1", true);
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
        assert!(chat_runtime(&app, card).commands.answering("1"));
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
