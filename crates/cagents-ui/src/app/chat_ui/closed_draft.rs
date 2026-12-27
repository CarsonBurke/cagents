//! A remote close is proved by canonical view retirement, not by losing a socket.
use super::*;

const CLOSED_WITH_NOTHING_UNSENT: &str = "Closed in another window. Your chat is kept here.";

pub(in crate::app) fn closed_draft_source_matches(
    source: &chat::Session,
    current: &chat::Session,
) -> bool {
    source
        .proof
        .as_ref()
        .is_some_and(HostSessionProof::is_complete)
        && crate::agent_execution::same_chat_process(source, current)
        && source.launch.session_id == current.launch.session_id
}

impl Cagents {
    pub(in crate::app) fn chat_closed_elsewhere(&self, card: CardId) -> bool {
        self.shared_views.closed_chats.get(&card).is_some_and(|source| {
            matches!(self.card_state(card).map(|card| &card.kind), Some(CardKind::Chat(session)) if closed_draft_source_matches(source, session))
                && !self.workspace_model.views.iter().any(|view| view.panes.iter().any(|pane| pane.id == card))
                && match self.cards.get(&card) {
                    Some(CardRuntime::Chat(runtime)) => closed_draft_source_matches(source, &runtime.session),
                    _ => true,
                }
        })
    }

    pub(in crate::app) fn sync_closed_chat_draft(&mut self, card: CardId) {
        let closed = self.chat_closed_elsewhere(card);
        let mut unsent = false;
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.closed_elsewhere = closed;
            // Nothing will send a first message now, and this card says the
            // unsent draft is kept: that has to include the message.
            if closed && runtime.queued.is_some() {
                if runtime
                    .handle()
                    .is_some_and(|handle| handle.has_accepted_user_input())
                {
                    runtime.queued = None;
                    let _ = runtime.present();
                } else {
                    unsent = true;
                }
            }
        }
        if unsent {
            self.unqueue_draft(card);
        }
        if closed && let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.clear_stop_on_return();
            runtime.return_set_aside();
            runtime.return_answers();
        }
        if let Some(runtime) = self.chat_ui.parked.get_mut(&card) {
            runtime.closed_elsewhere = closed;
            if closed {
                runtime.clear_stop_on_return();
            }
        }
    }

    pub(in crate::app) fn clear_closed_chat_drafts(&mut self) {
        for card in self.cards.values_mut() {
            if let CardRuntime::Chat(runtime) = card {
                runtime.closed_elsewhere = false;
            }
        }
        for runtime in self.chat_ui.parked.values_mut() {
            runtime.closed_elsewhere = false;
        }
    }

    pub(super) fn copy_closed_chat_draft(
        &mut self,
        target: Target,
        revision: u64,
    ) -> Task<Message> {
        if !self.chat_closed_elsewhere(target.card) {
            return Task::none();
        }
        let Some(runtime) = self
            .chat_runtime_mut(target)
            .filter(|runtime| runtime.closed_elsewhere && runtime.revision == revision)
        else {
            return Task::none();
        };
        // The clipboard holds text alone. A paste brings the images it names,
        // so one the draft never named is named here.
        let attachments = runtime.unsent_attachments();
        let text = chat::naming_images(runtime.unsent_text(), attachments);
        if text.is_empty() {
            return Task::none();
        }
        let copied = draft_images::Copied::of(text.clone(), attachments);
        let left_out: Vec<_> = attachments
            .iter()
            .filter(|attachment| attachment.reference.is_none())
            .map(Attachment::label)
            .chain(runtime.attachment_inserts.left_unsent_labels())
            .collect();
        let task = self.handle_chat_ui(Action::CopyLiteral(text));
        self.chat_ui.copied_images = copied;
        self.status = Some(if left_out.is_empty() {
            TransientNotice::success(Raised::Asked, "Copied draft")
        } else {
            TransientNotice::warning(
                Raised::Asked,
                format!(
                    "Copied draft without {}. Attach {} again in the other chat.",
                    left_out.join(", "),
                    if left_out.len() == 1 { "it" } else { "them" },
                ),
            )
        });
        task
    }

    pub(super) fn discard_closed_chat_draft(
        &mut self,
        target: Target,
        revision: u64,
    ) -> Task<Message> {
        if !self.chat_closed_elsewhere(target.card) || self.chat_start_pending(target.card) {
            return Task::none();
        }
        let Some(runtime) = self.chat_runtime_mut(target).filter(|runtime| {
            runtime.closed_elsewhere && runtime.revision == revision && runtime.draft_is_settled()
        }) else {
            return Task::none();
        };
        runtime.restore_unsent_after_recall();
        runtime.replace_edited_draft(text_editor::Content::new());
        self.chat_ui.drafts.remove(&target.card);
        self.persist();
        Task::none()
    }
}

impl Runtime {
    pub(super) fn has_unsent_text(&self) -> bool {
        !self.unsent_composer().is_empty()
    }

    /// Whether the unsent draft holds anything a copy takes along: its text,
    /// or an image the copy can name.
    fn has_copyable_draft(&self) -> bool {
        self.has_unsent_text()
            || self
                .unsent_attachments()
                .iter()
                .any(|attachment| attachment.reference.is_some())
    }

    pub(super) fn expected_remote_close_error(&self, error: &str) -> bool {
        self.closed_elsewhere
            && error == "Exact native chat is not hosted; explicit recovery is required"
    }

    /// Whether everything unsent here is in the composer, with nothing still
    /// on its way into or out of it.
    pub(super) fn draft_is_settled(&self) -> bool {
        self.commands.is_idle()
            && self.queued.is_none()
            && self.followups.is_empty()
            && !self.awaits_recall()
            && self.history.set_aside().is_empty()
            && !self.choosing_attachments()
            && self.attachment_inserts.count() == 0
            && self.attachment_inserts.image_saves() == 0
    }

    pub(super) fn closed_draft_controls(&self, transitioning: bool) -> Element<'_, Message> {
        let has_text = self.has_unsent_text();
        // A choice or a secret can be all that kept the pane, and neither
        // outlives its question.
        if !(has_text || self.has_unsent_words_or_attachments()) {
            return design::body(CLOSED_WITH_NOTHING_UNSENT).into();
        }
        let target = self.target;
        let revision = self.revision;
        widget::column::with_children(vec![
            design::body(
                "Closed in another window. Your chat and unsent draft are kept here. Copy the draft into another chat, or discard its text. Attachments remain until you remove them.",
            )
            .into(),
            widget::flex_row(vec![
                widget::button::custom(design::caption("Copy draft"))
                    .class(crate::ui_controls::control_style(false, None))
                    .on_press_maybe(
                        self.has_copyable_draft()
                            .then(|| Message::ChatUi(Action::CopyClosedDraft(target, revision))),
                    )
                    .into(),
                widget::button::custom(design::caption("Discard draft text"))
                    .class(crate::ui_controls::control_style(false, None))
                    .on_press_maybe(
                        (has_text && !transitioning && self.draft_is_settled())
                            .then(|| Message::ChatUi(Action::DiscardClosedDraft(target, revision))),
                    )
                    .into(),
            ])
            .spacing(space::S as u16)
            .into(),
        ])
        .spacing(space::S)
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::chat_ui::tests::visible_text;
    use crate::workspace_model::views::{Pane, Scope, View};
    use cosmic::iced::futures::{FutureExt, StreamExt};

    fn fixture(draft: &str) -> (Cagents, Target, crate::model::ChannelId, Arc<ClientHandle>) {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        drop(app.new_native_chat(Provider::Claude, Some(PathBuf::from("/project"))));
        let card = app.workspace.focused().unwrap();
        let runtime = match app.cards.get_mut(&card).unwrap() {
            CardRuntime::Chat(runtime) => runtime,
            _ => panic!("chat runtime"),
        };
        runtime.session.launch.session_id = Some("closed-draft-thread".into());
        runtime.session.proof = Some(HostSessionProof {
            host_session_id: "fixture-host".into(),
            boot_id: "fixture-boot".into(),
            host_incarnation: "fixture-incarnation".into(),
        });
        let session = runtime.session.clone();
        let handle = Arc::new(ClientHandle::fixture(
            session.clone(),
            Snapshot {
                ready: true,
                finished_at: Some(42),
                session_id: session.launch.session_id.clone(),
                items: vec![Arc::new(chat::Item {
                    id: "completed-report".into(),
                    role: chat::Role::Assistant,
                    at: Some(42),
                    started_at: None,
                    content: ItemContent::Text {
                        text: "The completed report stays readable.".into(),
                        thinking: false,
                        phase: chat::Phase::Final,
                    },
                })],
                ..Snapshot::default()
            },
        ));
        runtime.connection = Connection::Live(handle.clone());
        // The test renders a visible completed report. Hidden runtimes defer
        // snapshot hydration, just as they do in the actual UI.
        runtime.show(true);
        assert_eq!(runtime.snapshot.finished_at, Some(42));
        assert_eq!(runtime.snapshot.items.len(), 1);
        assert_eq!(runtime.snapshot.items[0].id, "completed-report");
        runtime.replace_draft(text_editor::Content::with_text(draft));
        let target = runtime.target;
        let state = app.card_state_mut(card).unwrap();
        state.kind = CardKind::Chat(session);
        let pane = Pane::from_card(state, None).unwrap();
        let channel = crate::model::ChannelId::new();
        let durable = Arc::make_mut(&mut app.durable);
        durable.channels.push(crate::model::ProjectChannel {
            id: channel,
            project_id: crate::model::ProjectId::new(),
            title: "closed draft".into(),
            title_source: Default::default(),
            ordinal: 1,
            shared: true,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
        // Keep this scope inactive so the projection does not add placeholders.
        let mut view = View::empty(channel);
        view.panes.push(pane);
        app.workspace_model.identity = uuid::Uuid::new_v4();
        app.workspace_model.views = vec![view];
        app.acknowledge_view_edit(Scope::Channel(channel), None);
        drop(app.reconcile_shared_views());
        (app, target, channel, handle)
    }

    fn retire(app: &mut Cagents, channel: crate::model::ChannelId, card: CardId) {
        let view = app
            .workspace_model
            .views
            .iter_mut()
            .find(|view| view.scope == Scope::Channel(channel))
            .unwrap();
        view.revision += 1;
        view.panes.clear();
        view.retired.push(card);
        drop(app.reconcile_shared_views());
    }

    fn runtime(app: &Cagents, target: Target) -> &Runtime {
        match app.cards.get(&target.card).unwrap() {
            CardRuntime::Chat(runtime) => runtime,
            _ => panic!("chat retained"),
        }
    }

    fn actions(task: Task<Message>) -> Vec<iced::runtime::Action<cosmic::Action<Message>>> {
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            return Vec::new();
        };
        let mut result = Vec::new();
        while let Some(action) = stream
            .next()
            .now_or_never()
            .expect("local draft actions must be immediate, never a provider task")
        {
            result.push(action);
        }
        result
    }

    #[test]
    fn remote_closed_draft_retains_report_and_draft_without_reporting_execution_failure() {
        let (mut app, target, channel, _) = fixture("unsent\nkeep exact spaces  ");
        let report = runtime(&app, target).snapshot.items[0].clone();
        retire(&mut app, channel, target.card);
        assert!(app.durable.local_only_cards.contains(&target.card));
        let runtime = runtime(&app, target);
        assert!(runtime.closed_elsewhere);
        assert_eq!(runtime.unsent_text(), "unsent\nkeep exact spaces  ");
        assert!(Arc::ptr_eq(&runtime.snapshot.items[0], &report));
        assert_eq!(runtime.conversation_status(false).1, "Closed · draft kept");
        assert!(runtime.expected_remote_close_error(
            "Exact native chat is not hosted; explicit recovery is required"
        ));
        assert!(!runtime.expected_remote_close_error("Provider failed while writing the report"));
        assert!(!app.chat_start_pending(target.card));
        assert!(app.card_state(target.card).unwrap().existence.is_open());
        app.chat_runtime_mut(target).unwrap().error =
            Some("Exact native chat is not hosted; explicit recovery is required".into());
        let text = visible_text(&app, target.card).join("\n");
        // The footer no longer repeats the state; the closed card says it.
        assert!(text.contains("Closed in another window"), "{text}");
        assert!(!text.contains("Closed · draft kept"), "{text}");
        assert!(
            text.contains("Copy draft") && text.contains("Discard draft text"),
            "{text}"
        );
        assert!(
            !text.contains("Finished with error")
                && !text.contains("explicit recovery is required"),
            "{text}"
        );
    }

    /// Once its draft is discarded, there is none to speak of, copy or discard.
    /// The pane stays for the chat to be read until this window closes it.
    #[test]
    fn a_chat_closed_elsewhere_speaks_of_a_draft_only_when_it_has_one() {
        let (mut app, target, channel, _) = fixture("not sent yet");
        retire(&mut app, channel, target.card);
        let text = visible_text(&app, target.card).join("\n");
        assert!(text.contains("unsent draft"), "{text}");
        assert!(!text.contains(CLOSED_WITH_NOTHING_UNSENT), "{text}");

        let revision = runtime(&app, target).revision;
        drop(app.handle_chat_ui(Action::DiscardClosedDraft(target, revision)));
        drop(app.reconcile_shared_views());
        assert!(runtime(&app, target).closed_elsewhere);
        let text = visible_text(&app, target.card).join("\n");
        assert!(text.contains(CLOSED_WITH_NOTHING_UNSENT), "{text}");
        for absent in ["unsent draft", "Copy draft", "Discard draft text"] {
            assert!(!text.contains(absent), "{absent}: {text}");
        }
    }

    /// A close from another window can land while this window's first message
    /// waits on a provider still coming up. Nothing will send it now.
    #[test]
    fn a_first_message_still_waiting_comes_back_when_closed_elsewhere() {
        let (mut app, target, channel, _) = fixture("");
        let CardRuntime::Chat(sending) = app.cards.get_mut(&target.card).unwrap() else {
            panic!("chat retained");
        };
        sending.queued = Some(Queued {
            automatic_account: false,
            prompt: prompt::LocalPrompt::new("the first message".into(), Vec::new()),
            resolved_text: "the first message".into(),
            model: None,
            expected_permission: None,
            device_draft_recipe: None,
            unnamed_arguments: None,
            draft: sending.session.clone(),
            shared_source: None,
            chosen: (None, None),
            since: None,
            rechecking: false,
            admission: None,
        });

        retire(&mut app, channel, target.card);

        let runtime = runtime(&app, target);
        assert!(runtime.closed_elsewhere);
        assert!(runtime.queued.is_none());
        assert_eq!(runtime.unsent_text(), "the first message");
        assert!(app.chat_working_session(target.card).is_none());
        let text = visible_text(&app, target.card).join("\n");
        assert!(!text.contains("Starting"), "{text}");
    }

    #[test]
    fn remote_closed_draft_requires_retirement_and_no_current_owner() {
        let (mut app, target, channel, _) = fixture("saved text");
        let error = "Exact native chat is not hosted; explicit recovery is required";
        app.chat_runtime_mut(target).unwrap().error = Some(error.into());
        drop(app.reconcile_shared_views());
        assert!(!runtime(&app, target).closed_elsewhere);
        assert_eq!(
            runtime(&app, target).conversation_status(false).1,
            "Finished with error"
        );
        assert!(!runtime(&app, target).expected_remote_close_error(error));
        assert!(
            visible_text(&app, target.card)
                .join("\n")
                .contains("Finished with error")
        );
        let pane = app.workspace_model.views[0].panes[0].clone();
        // A source tombstone can also be a transfer. Destination ownership wins.
        let mut destination = View::empty(crate::model::ChannelId::new());
        destination.panes.push(pane);
        app.workspace_model.views.push(destination);
        retire(&mut app, channel, target.card);
        assert!(!app.chat_closed_elsewhere(target.card));
        assert!(!runtime(&app, target).closed_elsewhere);

        // A replacement registry has no authority to repeat an old registry's
        // closure state; resetting shared metadata must also reset its UI flag.
        let (mut app, target, channel, _) = fixture("survives registry replacement");
        retire(&mut app, channel, target.card);
        assert!(runtime(&app, target).closed_elsewhere);
        let replacement = crate::workspace_model::WorkspaceModel {
            identity: uuid::Uuid::new_v4(),
            ..crate::workspace_model::WorkspaceModel::default()
        };
        drop(app.apply_workspace_model_update(
            crate::app::workspace_model_sync::test_server::connected(replacement),
        ));
        assert!(!runtime(&app, target).closed_elsewhere);
        assert!(!app.chat_closed_elsewhere(target.card));
        assert_eq!(
            runtime(&app, target).unsent_text(),
            "survives registry replacement"
        );
    }

    #[test]
    fn remote_closed_draft_copy_and_discard_are_exact_and_cannot_restart_the_actor() {
        let (mut app, target, channel, handle) = fixture("Recover this exact draft");
        retire(&mut app, channel, target.card);
        let revision = runtime(&app, target).revision;
        let result = actions(app.handle_chat_ui(Action::CopyClosedDraft(target, revision)));
        assert_eq!(result.len(), 1);
        assert!(
            matches!(&result[0], iced::runtime::Action::Clipboard(iced::runtime::clipboard::Action::Write { contents, .. }) if contents == "Recover this exact draft")
        );
        for action in [
            Action::Reconnect(target),
            Action::StartFresh(target.card),
            Action::Submit(target, PromptMode::Send),
        ] {
            assert!(actions(app.handle_chat_ui(action)).is_empty());
            assert!(!app.chat_start_pending(target.card));
        }
        let report = runtime(&app, target).snapshot.items[0].clone();
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("Newer draft"));
        assert!(
            actions(app.handle_chat_ui(Action::DiscardClosedDraft(target, revision))).is_empty()
        );
        assert_eq!(runtime(&app, target).unsent_text(), "Newer draft");
        let revision = runtime(&app, target).revision;
        assert!(
            actions(app.handle_chat_ui(Action::DiscardClosedDraft(target, revision))).is_empty()
        );
        assert!(runtime(&app, target).unsent_text().is_empty());
        assert!(Arc::ptr_eq(
            &runtime(&app, target).snapshot.items[0],
            &report
        ));
        assert!(Arc::ptr_eq(
            runtime(&app, target).handle().unwrap(),
            &handle
        ));
        drop(app.reconcile_shared_views());
        assert!(app.card_state(target.card).unwrap().existence.is_open());
    }

    /// "Copy draft" brings the draft's images to the chat it is pasted into,
    /// named in its text or not, and says which files stay behind (#1958).
    #[test]
    fn copying_a_closed_draft_brings_its_images_and_says_what_stays() {
        let _admission = attachment_draft::test_admission();
        chat::attachment_assets::with_test_image(|image| {
            let token = image.reference.as_ref().unwrap().token();
            for (draft, file, copied, said) in [
                (
                    format!("Look at {token}"),
                    None,
                    format!("Look at {token}"),
                    "Copied draft",
                ),
                (String::new(), None, token.clone(), "Copied draft"),
                (
                    "Read this".to_owned(),
                    Some("/fixture/notes.txt"),
                    format!("Read this {token}"),
                    "Copied draft without notes.txt. Attach it again in the other chat.",
                ),
            ] {
                let (mut app, target, channel, _) = fixture(&draft);
                let attachments = std::iter::once(image.clone())
                    .chain(file.map(Attachment::file))
                    .collect();
                app.chat_runtime_mut(target)
                    .unwrap()
                    .replace_attachments(attachments);
                retire(&mut app, channel, target.card);
                assert!(runtime(&app, target).has_copyable_draft());
                let revision = runtime(&app, target).revision;
                let written =
                    actions(app.handle_chat_ui(Action::CopyClosedDraft(target, revision)));
                assert!(
                    matches!(&written[..], [iced::runtime::Action::Clipboard(iced::runtime::clipboard::Action::Write { contents, .. })] if *contents == copied)
                );
                assert_eq!(app.status.as_ref().unwrap().message, said);

                let card = crate::app::chat_ui::tests::draft_chat(&mut app);
                let other = crate::app::chat_ui::tests::chat_runtime(&app, card).target;
                let ticket = app.chat_runtime_mut(other).unwrap().begin_text_paste();
                drop(app.handle_chat_ui(Action::PastedText(ticket, Ok(Some(copied.clone())))));
                let pasted = runtime(&app, other);
                assert_eq!(pasted.composer.text(), copied);
                assert_eq!(pasted.attachments, [image.clone()]);
            }
        });
    }

    /// The question ends with the chat. What was typed for it is in the draft
    /// to copy, the secret beside it is not, and an attachment the device
    /// never received is named as one that stays behind.
    #[test]
    fn copying_a_closed_draft_brings_the_answer_begun_and_never_a_secret() {
        use super::super::unsent_answers::tests::{assert_secret_is_nowhere, begin, type_secret};

        let (mut app, target, channel, _) = fixture("");
        begin(&mut app, target.card);
        type_secret(&mut app, target.card);
        let image =
            clipboard_image::Image::try_from((b"image".to_vec(), "image/png".to_owned())).unwrap();
        app.chat_runtime_mut(target)
            .unwrap()
            .attachment_inserts
            .leave_unsent_for_test(image, PathBuf::from("/fixture/notes.txt"));

        retire(&mut app, channel, target.card);
        let state = runtime(&app, target);
        assert!(state.closed_elsewhere);
        assert_eq!(state.unsent_text(), "It has the trace");
        assert_eq!(state.transition_blocker(), None, "no field can be cleared");
        let revision = state.revision;
        let written = actions(app.handle_chat_ui(Action::CopyClosedDraft(target, revision)));
        assert!(
            matches!(&written[..], [iced::runtime::Action::Clipboard(iced::runtime::clipboard::Action::Write { contents, .. })] if contents == "It has the trace")
        );
        assert_eq!(
            app.status.as_ref().unwrap().message,
            "Copied draft without an image, notes.txt. Attach them again in the other chat."
        );
        assert_secret_is_nowhere(&mut app);
    }

    /// A choice and a secret keep the pane when another window closes it, and
    /// go with their question. The pane promises no draft it doesn't have.
    #[test]
    fn a_closed_chat_without_a_draft_does_not_say_one_is_kept() {
        use super::super::unsent_answers::tests::{assert_secret_is_nowhere, begin, type_secret};

        let (mut app, target, channel, _) = fixture("");
        begin(&mut app, target.card);
        type_secret(&mut app, target.card);
        drop(app.update(Message::ChatUi(Action::Field(
            target,
            "1".into(),
            "why".into(),
            String::new(),
        ))));

        retire(&mut app, channel, target.card);
        let state = runtime(&app, target);
        assert!(state.closed_elsewhere);
        assert!(!state.has_unsent_text());
        let text = visible_text(&app, target.card).join("\n");
        assert!(text.contains("Your chat is kept here."), "{text}");
        assert!(!text.contains("unsent draft are kept"), "{text}");
        assert_secret_is_nowhere(&mut app);
    }

    #[test]
    fn discarding_closed_draft_text_during_recall_keeps_the_unsent_image() {
        chat::attachment_assets::with_test_image(|image| {
            let draft = format!("Unsent note {}", image.reference.as_ref().unwrap().token());
            let (mut app, target, channel, _) = fixture(&draft);
            let recalled = Attachment::file("/fixture/recalled-note.txt");
            let composer = app.chat_runtime_mut(target).unwrap();
            composer
                .remember_with_attachments("Earlier sent prompt".into(), vec![recalled.clone()]);
            composer.replace_attachments(vec![image.clone()]);

            drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
            let state = runtime(&app, target);
            assert_eq!(state.composer.text(), "Earlier sent prompt");
            assert_eq!(state.attachments, [recalled.clone()]);
            assert_eq!(state.unsent_attachments(), std::slice::from_ref(&image));

            retire(&mut app, channel, target.card);
            let state = runtime(&app, target);
            assert!(state.closed_elsewhere && state.history.is_browsing());
            let revision = state.revision;
            assert_eq!(state.attachments, [recalled]);
            assert_eq!(state.unsent_attachments(), std::slice::from_ref(&image));
            drop(app.update(Message::ChatUi(Action::DiscardClosedDraft(
                target, revision,
            ))));

            let state = runtime(&app, target);
            assert!(state.unsent_text().is_empty());
            assert!(!state.history.is_browsing());
            assert_eq!(state.attachments.as_slice(), std::slice::from_ref(&image));
            let saved = app.persistent_workspace();
            assert!(!saved.chat_drafts.contains_key(&target.card));
            assert_eq!(saved.chat_draft_attachments[&target.card], [image]);
        });
    }

    #[test]
    fn remote_closed_draft_discard_refuses_active_local_work_and_replaced_targets() {
        let (mut app, target, channel, _) = fixture("still mine");
        retire(&mut app, channel, target.card);
        let revision = runtime(&app, target).revision;
        let ticket = app
            .chat_runtime_mut(target)
            .unwrap()
            .begin_attachment_insert();
        assert!(
            actions(app.handle_chat_ui(Action::DiscardClosedDraft(target, revision))).is_empty()
        );
        assert_eq!(runtime(&app, target).unsent_text(), "still mine");
        app.chat_runtime_mut(target)
            .unwrap()
            .cancel_attachment_insert(ticket.id(), None);
        // Exercise the original ordering through actual start/Ready handlers:
        // the replacement is installed before the old canonical tombstone,
        // while its descriptor update has not been acknowledged.
        let (mut app, old_target, channel, _) = fixture("replacement's draft");
        let mut replacement = runtime(&app, old_target).session.clone();
        replacement.launch.session_id = Some("new-native-thread-before-ack".into());
        drop(app.start_chat(
            old_target.card,
            replacement.clone(),
            chat::Intent::Restore,
            None,
            false,
        ));
        let new_target = app.chat_ui.attempt(old_target.card).unwrap().target;
        let handle = Arc::new(ClientHandle::fixture(
            replacement.clone(),
            Snapshot {
                ready: true,
                session_id: replacement.launch.session_id.clone(),
                ..Snapshot::default()
            },
        ));
        drop(app.handle_chat_ui(Action::Ready(
            new_target,
            Ready(Arc::new(Mutex::new(Some(Ok(handle))))),
        )));
        assert!(!app.chat_start_pending(new_target.card));
        assert_eq!(
            runtime(&app, new_target).session.launch.session_id,
            replacement.launch.session_id
        );
        assert!(
            matches!(&app.workspace_model.views[0].panes[0].kind, CardKind::Chat(old) if old.launch.session_id.as_deref() == Some("closed-draft-thread"))
        );
        let revision = runtime(&app, new_target).revision;
        retire(&mut app, channel, new_target.card);
        assert!(!app.chat_closed_elsewhere(new_target.card));
        assert!(!runtime(&app, new_target).closed_elsewhere);
        assert!(
            actions(app.handle_chat_ui(Action::DiscardClosedDraft(new_target, revision)))
                .is_empty()
        );
        assert!(
            actions(app.handle_chat_ui(Action::DiscardClosedDraft(old_target, revision)))
                .is_empty()
        );
        assert_eq!(
            runtime(&app, new_target).unsent_text(),
            "replacement's draft"
        );
    }
}
