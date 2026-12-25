//! Keeping the answers a person has begun to an agent's question, so that
//! they come back with the question however the window went.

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

/// The answer a field starts with.
pub(super) fn initial(field: &chat::Field) -> Vec<String> {
    // A preset a choices-only field would refuse is not shown as an answer
    // the reader could not have given.
    let refused = field.choices_only
        && !field
            .choices
            .iter()
            .any(|choice| choice.id == field.initial);
    if field.initial.is_empty() || refused {
        Vec::new()
    } else {
        vec![field.initial.clone()]
    }
}

impl Runtime {
    /// The answers begun and not sent, with those whose question hasn't come
    /// back yet. A secret is never among them.
    fn unsent_answers(&self) -> impl Iterator<Item = UnsentAnswer> + '_ {
        let begun = self.snapshot.requests.iter().flat_map(move |request| {
            request.fields.iter().filter_map(move |field| {
                let values = self.answers.get(&(request.id.clone(), field.id.clone()))?;
                (!field.secret && *values != initial(field)).then(|| UnsentAnswer {
                    chat: self.session.id,
                    request: request.id.clone(),
                    field: field.id.clone(),
                    asked: asked(request, field),
                    values: values.clone(),
                })
            })
        });
        begun.chain(self.saved_answers.iter().cloned())
    }

    pub(super) fn restore_answers(&mut self, saved: Vec<UnsentAnswer>) {
        self.saved_answers = saved;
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
            let offered = |value: &String| field.choices.iter().any(|choice| choice.id == *value);
            if field.choices_only && !field.choices.is_empty() && !saved.values.iter().all(offered)
            {
                continue;
            }
            let values = self
                .answers
                .entry((saved.request, saved.field))
                .or_insert_with(|| initial(field));
            // What was answered since is newer. A refusal's note comes back
            // closed, under "Return to your note", so that none is sent unseen.
            if *values == initial(field) {
                *values = saved.values;
            }
        }
        // An idle agent waits for none of them.
        if self.connected() && !snapshot.busy && snapshot.requests.is_empty() {
            self.saved_answers.clear();
        }
    }
}

impl Cagents {
    /// The answers begun in this window's open chats and not sent.
    pub(in crate::app) fn unsent_answers(&self) -> Vec<UnsentAnswer> {
        let held = self.chat_ui.unsent_answers.iter().filter(|answer| {
            self.durable.cards.iter().any(|card| {
                card.existence.is_open()
                    && matches!(&card.kind, CardKind::Chat(session) if session.id == answer.chat)
            })
        });
        let open = self.cards.values().filter_map(|card| match card {
            CardRuntime::Chat(runtime) => Some(runtime),
            _ => None,
        });
        let mut answers: Vec<_> = held
            .cloned()
            .chain(
                self.chat_ui
                    .parked
                    .values()
                    .chain(open)
                    .flat_map(|runtime| runtime.unsent_answers()),
            )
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
    use crate::app::chat_ui::tests::{chat_runtime, live_chat_for_provider};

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
            actions: Vec::new(),
            subject: None,
        }];
        show_chat_snapshot_for_test(app, card, snapshot);
    }

    fn answer(app: &Cagents, card: CardId, field: &str) -> Vec<String> {
        chat_runtime(app, card).answers[&("1".to_owned(), field.to_owned())].clone()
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

        // Once the agent waits for nothing, they are gone.
        let mut snapshot = (*chat_runtime(&app, card).snapshot).clone();
        snapshot.generation += 1;
        snapshot.busy = false;
        snapshot.requests.clear();
        show_chat_snapshot_for_test(&mut app, card, snapshot);
        assert!(app.unsent_text().is_empty());
    }
}
