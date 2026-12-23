//! A chat about some of the board's work, whose draft quotes the comments the
//! person left on it, and telling the daemon which of them an agent has. That
//! is decided from the messages conversations take, never from a draft: one
//! that is closed, fails to send or is lost leaves its comments waiting, and
//! one that is moved, restored or pasted elsewhere needs no following.
use super::*;
use crate::{
    app::work_ui::transport,
    candidates::{
        items::{GivenComment, ItemRecord, ItemRequest},
        quoted,
    },
    model::TerminalId,
};

/// How long to wait before each attempt to tell the daemon. It has just taken
/// the message, so only a restart of it is worth waiting out. Comments nobody
/// could be told of go on waiting, which costs a second look at them.
const ATTEMPTS: [Duration; 5] = [
    Duration::ZERO,
    Duration::from_secs(2),
    Duration::from_secs(10),
    Duration::from_secs(60),
    Duration::from_secs(300),
];

impl Cagents {
    /// Opens a new conversation in `directory` with `text` as its draft and
    /// the caret after it.
    pub(in crate::app) fn open_chat_with_draft(
        &mut self,
        directory: PathBuf,
        text: &str,
    ) -> Task<Message> {
        let (card, task) =
            self.open_new_native_chat(self.preferred_chat_provider(), Some(directory), false);
        if let Some(CardRuntime::Chat(runtime)) = card.and_then(|card| self.cards.get_mut(&card)) {
            let mut composer = text_editor::Content::with_text(text);
            composer.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            runtime.replace_draft(composer);
            self.persist();
        }
        task
    }

    /// The messages conversations took since this was last asked that may
    /// quote comments, each with the session that has it.
    fn delivered_quotes(&mut self) -> Vec<(String, TerminalId)> {
        let shown = self.cards.values_mut().filter_map(|card| match card {
            CardRuntime::Chat(runtime) => Some(runtime.as_mut()),
            _ => None,
        });
        let parked = self.chat_ui.parked.values_mut().map(Box::as_mut);
        shown
            .chain(parked)
            .flat_map(|runtime| {
                let session = runtime.session.id;
                let delivered = runtime.commands.take_delivered();
                delivered.into_iter().map(move |message| (message, session))
            })
            .collect()
    }

    /// Tells the daemon which comments the messages just taken gave an agent.
    pub(super) fn give_quoted_comments(&mut self) -> Option<Task<Message>> {
        let delivered = self.delivered_quotes();
        if delivered.is_empty() {
            return None;
        }
        #[cfg(test)]
        self.chat_ui.given_quotes.extend(delivered.iter().cloned());
        let context = transport::Context::capture();
        Some(cosmic::iced::Task::future(give(context, delivered)).discard())
    }
}

async fn give(context: transport::Context, delivered: Vec<(String, TerminalId)>) {
    let delivered = Arc::new(delivered);
    for wait in ATTEMPTS {
        tokio::time::sleep(wait).await;
        let (context, delivered) = (context.clone(), delivered.clone());
        let given = tokio::task::spawn_blocking(move || give_now(&context, &delivered)).await;
        match given {
            Ok(Ok(())) => return,
            Ok(Err(error)) => {
                tracing::warn!(%error, "could not record which comments an agent was given");
            }
            Err(error) => {
                tracing::warn!(%error, "could not record which comments an agent was given");
                return;
            }
        }
    }
}

fn give_now(
    context: &transport::Context,
    delivered: &[(String, TerminalId)],
) -> Result<(), String> {
    let mut client = context.connect_for(
        false,
        transport::Purpose::Mutation,
        request_failure::Activity::ChangeCandidates,
    )?;
    give_through(delivered, |request| {
        client
            .candidate_items(context.authority(), request)
            .map_err(|error| error.to_string())
    })
}

/// Finds what of `delivered` quotes comments that wait and gives them, through
/// `request`, which answers nothing where the daemon is too old to keep any.
fn give_through(
    delivered: &[(String, TerminalId)],
    mut request: impl FnMut(ItemRequest) -> Result<Option<Vec<ItemRecord>>, String>,
) -> Result<(), String> {
    let mut waiting: Vec<ItemRecord> = Vec::new();
    loop {
        let after = waiting.last().and_then(|record| record.item.clone());
        let Some(more) = request(ItemRequest::Waiting { after })? else {
            return Ok(());
        };
        if more.is_empty() {
            break;
        }
        waiting.extend(more);
    }
    for (message, session) in delivered {
        let comments: Vec<GivenComment> = quoted::carried(&waiting, message);
        if !comments.is_empty() {
            request(ItemRequest::Give {
                comments,
                session: Some(*session),
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::{attach_start, chat_runtime, chat_runtime_mut, submit, write};
    use super::*;
    use crate::candidates::items::{Comment, ItemRef};
    use uuid::Uuid;

    fn about(number: u32, id: u128, text: &str) -> (ItemRef, ItemRecord) {
        let item = ItemRef {
            project: "/app/.git".into(),
            key: crate::work::ItemKey::Branch(format!("fix-{number}")),
            pull_request: Some(format!("https://github.com/me/app/pull/{number}")),
        };
        let comment = Comment {
            id: Uuid::from_u128(id),
            at_unix_ms: 1,
            text: text.into(),
            revision: 2,
            place: None,
            head: None,
            pull_request: item.pull_request.clone(),
            given: None,
        };
        let record = ItemRecord {
            item: Some(item.clone()),
            comments: vec![comment],
            ..ItemRecord::default()
        };
        (item, record)
    }

    fn work() -> [(ItemRef, ItemRecord); 2] {
        [about(7, 1, "Sort these"), about(8, 2, "Too long")]
    }

    /// A window with a chat opened about two pull requests with a comment
    /// each.
    fn asking(directory: &Path) -> (Cagents, CardId) {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        drop(app.open_chat_with_draft(directory.to_owned(), &quoted::draft(&work())));
        let card = app.workspace.focused().unwrap();
        assert!(chat_runtime(&app, card).is_draft(), "nothing is sent yet");
        (app, card)
    }

    /// The conversation's next publication, as the daemon sends it.
    fn publish(app: &mut Cagents, card: CardId, change: impl FnOnce(&mut Snapshot)) {
        let runtime = chat_runtime(app, card);
        let (target, handle) = (runtime.target, runtime.handle().unwrap().clone());
        super::super::tests::publish(app, target, &handle, change);
    }

    /// Brings the chat on screen, with its messages, which the daemon sends
    /// only of a conversation that is.
    fn show(app: &mut Cagents, card: CardId) {
        chat_runtime_mut(app, card).set_visible(true).unwrap();
        publish(app, card, |_| {});
        assert!(!chat_runtime(app, card).presentation_evicted);
    }

    /// Answers the command in flight as the provider does.
    fn answer(app: &mut Cagents, card: CardId, result: Result<(), String>) {
        let runtime = chat_runtime(app, card);
        let (target, id) = (runtime.target, runtime.commands.in_flight().unwrap().id);
        drop(app.update(Message::ChatUi(Action::CommandFinished(target, id, result))));
    }

    /// Every message given so far, whenever that was, and those about to be.
    fn delivered(app: &mut Cagents) -> Vec<String> {
        drop(app.give_quoted_comments());
        let given = app.chat_ui.given_quotes.iter();
        given.map(|(message, _)| message.clone()).collect()
    }

    /// The person's words go after the links and comments, and all of it is
    /// the message, which gives the comments once the conversation took it.
    #[test]
    fn a_first_message_delivers_its_quotes_once_it_is_taken() {
        let project = tempfile::tempdir().unwrap();
        let (mut app, card) = asking(project.path());
        assert_eq!(
            chat_runtime(&app, card)
                .session
                .launch
                .recipe
                .working_directory,
            project.path()
        );
        write(&mut app, card, "Fix these.");
        let message = chat_runtime(&app, card).composer.text();
        assert!(message.starts_with("- https://github.com/me/app/pull/7\n"));
        assert!(message.trim_end().ends_with("  > Too long\n\nFix these."));

        submit(&mut app, card);
        assert!(delivered(&mut app).is_empty(), "pressing Send isn't enough");
        attach_start(&mut app, card, Some("asked"));
        assert!(delivered(&mut app).is_empty(), "nor is the agent starting");
        answer(&mut app, card, Ok(()));
        let session = chat_runtime(&app, card).session.id;
        drop(app.give_quoted_comments());
        assert_eq!(
            app.chat_ui.given_quotes,
            [(message.trim_end().to_owned(), session)]
        );
        publish(&mut app, card, |snapshot| {
            snapshot.busy = true;
            snapshot.turn_generation += 1;
        });
        assert_eq!(delivered(&mut app).len(), 1, "given once");
    }

    #[test]
    fn a_first_message_that_fails_delivers_nothing() {
        let project = tempfile::tempdir().unwrap();
        let (mut app, card) = asking(project.path());
        submit(&mut app, card);
        attach_start(&mut app, card, Some("asked"));
        answer(&mut app, card, Err("The provider stopped".into()));
        assert!(delivered(&mut app).is_empty());
        let draft = app.persistent_workspace().chat_drafts[&card].clone();
        assert!(quoted::quotes_comments(&draft), "it is all still there");
    }

    /// A later message counts once its turn begins; one whose turn fails
    /// first comes back to the composer and gives nothing.
    #[test]
    fn a_later_message_delivers_its_quotes_once_its_turn_begins() {
        let project = tempfile::tempdir().unwrap();
        for begins in [true, false] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = super::super::tests::live_chat_in(
                &mut app,
                Provider::Claude,
                project.path(),
                Some("asked"),
            );
            let text = quoted::draft(&work());
            chat_runtime_mut(&mut app, card).replace_draft(text_editor::Content::with_text(&text));
            submit(&mut app, card);
            answer(&mut app, card, Ok(()));
            show(&mut app, card);
            assert!(delivered(&mut app).is_empty(), "its turn is to begin");
            publish(&mut app, card, |snapshot| {
                snapshot.busy = begins;
                snapshot.turn_generation += u64::from(begins);
                snapshot.error = (!begins).then(|| "Overloaded".into());
            });
            let delivered = delivered(&mut app);
            if begins {
                assert_eq!(delivered, [text.trim_end()]);
            } else {
                assert!(delivered.is_empty());
                let composer = chat_runtime(&app, card).composer.text();
                assert_eq!(composer.trim_end(), text.trim_end());
            }
        }
    }

    /// Going to earlier history, or back to the end as sending does, shows
    /// another newest message. That isn't this one arriving, so a turn that
    /// then fails to begin gives nothing and returns the message.
    #[test]
    fn moving_through_history_delivers_no_quotes() {
        let user = |id: &str| {
            super::super::tests::item(
                id,
                chat::Role::User,
                super::super::tests::text(&format!("Message {id}")),
            )
        };
        let project = tempfile::tempdir().unwrap();
        for from_history in [true, false] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = super::super::tests::live_chat_in(
                &mut app,
                Provider::Codex,
                project.path(),
                Some("asked"),
            );
            show(&mut app, card);
            let earlier = |snapshot: &mut Snapshot, earlier: bool| {
                snapshot.items = vec![user(if earlier { "old" } else { "recent" })];
                snapshot.has_later = earlier;
            };
            publish(&mut app, card, |snapshot| earlier(snapshot, from_history));
            let text = quoted::draft(&work());
            chat_runtime_mut(&mut app, card).replace_draft(text_editor::Content::with_text(&text));
            submit(&mut app, card);
            answer(&mut app, card, Ok(()));
            publish(&mut app, card, |snapshot| earlier(snapshot, !from_history));
            assert!(
                delivered(&mut app).is_empty(),
                "from_history: {from_history}"
            );
            publish(&mut app, card, |snapshot| {
                snapshot.error = Some("Overloaded".into());
            });
            assert!(delivered(&mut app).is_empty());
            let composer = chat_runtime(&app, card).composer.text();
            assert_eq!(composer.trim_end(), text.trim_end());
        }
    }

    /// A message the provider holds for later was read by nobody yet. It
    /// counts once it leaves the queue for the conversation, and not when it
    /// is removed or comes back because the conversation ended.
    #[test]
    fn a_queued_message_delivers_its_quotes_once_it_leaves_the_queue() {
        let project = tempfile::tempdir().unwrap();
        let text = quoted::draft(&work());
        let long = format!("{text}{}", "x".repeat(chat::QueuedMessage::PREVIEW_BYTES));
        for (message, leaves) in [
            (&text, "for its turn"),
            (&long, "for its turn"),
            (&text, "for the running turn"),
            (&text, "removed"),
            (&text, "with its conversation"),
            (&text, "as the conversation is cleared"),
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = super::super::tests::live_chat_in(
                &mut app,
                Provider::Claude,
                project.path(),
                Some("asked"),
            );
            publish(&mut app, card, |snapshot| {
                snapshot.busy = true;
                snapshot.turn_generation += 1;
                snapshot.capabilities.queue = true;
            });
            chat_runtime_mut(&mut app, card)
                .replace_draft(text_editor::Content::with_text(message));
            let target = chat_runtime(&app, card).target;
            drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Queue))));
            publish(&mut app, card, |snapshot| {
                snapshot.queued_messages =
                    vec![chat::QueuedMessage::new("q".into(), message.trim().into())];
            });
            answer(&mut app, card, Ok(()));
            publish(&mut app, card, |_| {});
            assert!(delivered(&mut app).is_empty(), "it waits");
            publish(&mut app, card, |snapshot| match leaves {
                "for its turn" => {
                    snapshot.queued_messages.clear();
                    snapshot.turn_generation += 1;
                }
                "for the running turn" => snapshot.queued_messages.clear(),
                "removed" => {
                    snapshot.queued_messages.clear();
                    snapshot.queue_removals.push(chat::QueueRemoval {
                        id: "q".into(),
                        removed: true,
                    });
                }
                "with its conversation" => {
                    snapshot.busy = false;
                    snapshot.exited = true;
                }
                _ => {
                    snapshot.queued_messages.clear();
                    snapshot.busy = false;
                }
            });
            let delivered = delivered(&mut app);
            if leaves.starts_with("for ") {
                assert_eq!(delivered, [message.trim()], "it leaves {leaves}");
            } else {
                assert!(delivered.is_empty(), "it leaves {leaves}");
            }
        }
    }

    /// A chat hidden before its message arrived is read until it did, though
    /// it keeps what it shows, and no longer.
    #[test]
    fn a_hidden_chat_learns_that_its_message_arrived() {
        let project = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = super::super::tests::live_chat_in(
            &mut app,
            Provider::Claude,
            project.path(),
            Some("asked"),
        );
        let text = quoted::draft(&work());
        chat_runtime_mut(&mut app, card).replace_draft(text_editor::Content::with_text(&text));
        submit(&mut app, card);
        answer(&mut app, card, Ok(()));
        show(&mut app, card);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.set_visible(false).unwrap();
        assert!(runtime.warm_stamp().is_some());
        assert!(runtime.handle().unwrap().is_visible_for_test());
        assert!(delivered(&mut app).is_empty());
        publish(&mut app, card, |snapshot| {
            snapshot.busy = true;
            snapshot.turn_generation += 1;
        });
        assert_eq!(delivered(&mut app), [text.trim_end()]);
        let handle = chat_runtime(&app, card).handle().unwrap();
        assert!(!handle.is_visible_for_test(), "nothing more is awaited");
    }

    /// Messages held here go once the turn ends, from a hidden chat too,
    /// which is read until the turn they start begins.
    #[test]
    fn a_hidden_chat_learns_that_its_held_messages_arrived() {
        let project = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = super::super::tests::live_chat_in(
            &mut app,
            Provider::Claude,
            project.path(),
            Some("asked"),
        );
        publish(&mut app, card, |snapshot| {
            snapshot.busy = true;
            snapshot.turn_generation += 1;
            snapshot.capabilities.queue = false;
        });
        let text = quoted::draft(&work());
        let runtime = chat_runtime_mut(&mut app, card);
        let target = runtime.target;
        runtime.set_visible(true).unwrap();
        runtime.replace_draft(text_editor::Content::with_text(&text));
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Queue))));
        let runtime = chat_runtime_mut(&mut app, card);
        assert_eq!(runtime.followups.len(), 1);
        runtime.set_visible(false).unwrap();
        publish(&mut app, card, |snapshot| snapshot.busy = false);
        drop(app.dispatch_queued(target));
        answer(&mut app, card, Ok(()));
        assert!(chat_runtime(&app, card).followups.is_empty());
        assert!(delivered(&mut app).is_empty(), "its turn is to begin");
        let reads = |app: &Cagents| {
            let handle = chat_runtime(app, card).handle().unwrap();
            handle.is_visible_for_test()
        };
        assert!(reads(&app));
        publish(&mut app, card, |snapshot| {
            snapshot.busy = true;
            snapshot.turn_generation += 1;
        });
        assert_eq!(delivered(&mut app), [text.trim_end()]);
        assert!(!reads(&app), "nothing more is awaited");
    }

    /// What the queue lists of others says nothing of a message that isn't
    /// in it, and one that is can name a skill as the provider spells it.
    #[test]
    fn a_message_steered_into_the_turn_is_told_from_one_queued_beside_it() {
        let project = tempfile::tempdir().unwrap();
        let skill = chat::Skill {
            name: "commits".into(),
            description: String::new(),
            invocation: "$commits".into(),
        };
        let text = format!("{}Fix these, then /commits", quoted::draft(&work()));
        let sent = text.replace("/commits", "$commits");
        for (queued, arrived) in [("Then the tests", true), (sent.as_str(), false)] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = super::super::tests::live_chat_in(
                &mut app,
                Provider::Codex,
                project.path(),
                Some("asked"),
            );
            publish(&mut app, card, |snapshot| {
                snapshot.busy = true;
                snapshot.turn_generation += 1;
                snapshot.capabilities.queue = true;
                snapshot.capabilities.steer = true;
                snapshot.skills = vec![skill.clone()];
            });
            chat_runtime_mut(&mut app, card).replace_draft(text_editor::Content::with_text(&text));
            let target = chat_runtime(&app, card).target;
            drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Steer))));
            answer(&mut app, card, Ok(()));
            assert!(delivered(&mut app).is_empty());
            publish(&mut app, card, |snapshot| {
                snapshot.queued_messages =
                    vec![chat::QueuedMessage::new("q".into(), queued.into())];
            });
            assert_eq!(!delivered(&mut app).is_empty(), arrived, "{queued}");
        }
    }

    /// Some providers number their queue by place, so a message takes the ID
    /// of the one before it.
    #[test]
    fn messages_are_followed_through_a_queue_that_renumbers_them() {
        let [first, second] = work().map(|item| quoted::draft(&[item]));
        let listing = |messages: &[&String], busy, turn_generation| Snapshot {
            busy,
            turn_generation,
            queued_messages: messages
                .iter()
                .enumerate()
                .map(|(place, text)| chat::QueuedMessage::new(place.to_string(), (*text).clone()))
                .collect(),
            ..Snapshot::default()
        };
        let mut commands = commands::Commands::default();
        commands.settle(&listing(&[&first, &second], true, 1), false);
        assert!(commands.take_delivered().is_empty());
        commands.settle(&listing(&[&second], true, 2), false);
        assert_eq!(commands.take_delivered(), [first.as_str()]);
        // The turn it waited out ends, and then the conversation is cleared.
        commands.settle(&listing(&[&second], false, 2), false);
        assert!(commands.follows_quotes());
        commands.settle(&listing(&[], false, 2), false);
        assert!(commands.take_delivered().is_empty());
        assert!(!commands.follows_quotes());
    }

    /// The daemon is asked what waits, page by page, and told of what the
    /// message carries of it. One it can't be asked about is an error, so it
    /// is asked again.
    #[test]
    fn the_daemon_is_told_of_the_waiting_comments_a_message_carries() {
        let session = TerminalId::new();
        let message = quoted::draft(&work());
        let without = message.replacen("  > Too long\n", "", 1);
        for (message, ids) in [(message, vec![1, 2]), (without, vec![1])] {
            let mut given = Vec::new();
            let mut pages = work().map(|(_, record)| record).to_vec();
            let result = give_through(&[(message, session)], |request| match request {
                ItemRequest::Waiting { after } => {
                    assert_eq!(after.is_none(), pages.len() == 2);
                    Ok(Some(if pages.is_empty() {
                        Vec::new()
                    } else {
                        vec![pages.remove(0)]
                    }))
                }
                ItemRequest::Give {
                    comments,
                    session: to,
                } => {
                    assert_eq!(to, Some(session));
                    assert!(comments.iter().all(|comment| comment.revision == 2));
                    given.extend(comments.iter().map(|comment| comment.id.as_u128()));
                    Ok(Some(Vec::new()))
                }
                other => panic!("{other:?}"),
            });
            assert_eq!((result, given), (Ok(()), ids));
        }
        let failed = give_through(&[], |_| Err("Restarting".into()));
        assert_eq!(failed, Err("Restarting".into()));
        assert_eq!(give_through(&[], |_| Ok(None)), Ok(()));
    }
}
