pub(super) use cagents_ui_transcript::chat_ui::warm::*;

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::{CHAT_BYTES, CHATS};
    use crate::agent::ActivityState;

    fn answer(id: &str, text: String) -> Arc<chat::Item> {
        Arc::new(chat::Item {
            id: id.into(),
            role: chat::Role::Assistant,
            content: ItemContent::Text {
                text,
                thinking: false,
                phase: chat::Phase::Final,
            },
            started_at: None,
            at: None,
        })
    }

    fn items() -> Vec<Arc<chat::Item>> {
        (0..6)
            .map(|index| {
                answer(
                    &format!("answer-{index}"),
                    format!("## Answer {index}\n\nSome **bold** prose and `code`.\n"),
                )
            })
            .collect()
    }

    /// A visible runtime whose transcript is prepared, and its client.
    fn shown(items: Vec<Arc<chat::Item>>) -> (Runtime, Arc<ClientHandle>) {
        let (mut runtime, handle) = attached(items);
        preparation::drain_fixture(&mut runtime);
        assert!(runtime.cache.values().all(|cached| !cached.placeholder));
        (runtime, handle)
    }

    /// A visible runtime and its client, before its workers prepare anything.
    fn attached(items: Vec<Arc<chat::Item>>) -> (Runtime, Arc<ClientHandle>) {
        connected(items, true)
    }

    /// The same for a chat that was out of sight when it was attached.
    fn attached_hidden(items: Vec<Arc<chat::Item>>) -> (Runtime, Arc<ClientHandle>) {
        connected(items, false)
    }

    fn connected(items: Vec<Arc<chat::Item>>, visible: bool) -> (Runtime, Arc<ClientHandle>) {
        let account = Account::system(Provider::Claude);
        let session = fresh_chat_session(
            Provider::Claude,
            TerminalId::new(),
            "/project".into(),
            &account,
            false,
        )
        .expect("a session");
        let snapshot = Snapshot {
            ready: true,
            generation: 1,
            items,
            ..Snapshot::default()
        };
        let handle = Arc::new(ClientHandle::fixture(session.clone(), snapshot));
        let target = Target {
            card: CardId::new(),
            generation: 1,
        };
        let runtime = Runtime::new(
            target,
            session,
            Connection::Live(handle.clone()),
            visible,
            crate::settings::SyntaxTheme::default(),
        );
        (runtime, handle)
    }

    /// The next publication, in which the agent asks for permission.
    fn asking(handle: &ClientHandle) -> Snapshot {
        Snapshot {
            ready: true,
            generation: handle.snapshot().generation + 1,
            waiting: true,
            items: items(),
            requests: vec![chat::Request {
                kind: chat::RequestKind::Approval,
                id: "approval".into(),
                title: "Allow Bash?".into(),
                description: String::new(),
                fields: Vec::new(),
                actions: Vec::new(),
                subject: None,
            }],
            ..Snapshot::default()
        }
    }

    fn revisions(runtime: &Runtime) -> Vec<(String, u64)> {
        let mut revisions: Vec<_> = runtime
            .cache
            .iter()
            .map(|(id, cached)| (id.clone(), cached.revision))
            .collect();
        revisions.sort();
        revisions
    }

    #[test]
    fn a_prepared_message_takes_in_only_a_new_publication() {
        let (mut runtime, handle) = attached(items());
        assert!(runtime.cache.values().any(|cached| cached.placeholder));
        assert!(
            runtime.shows_publication(),
            "nothing was published since it was attached"
        );

        // Published while its messages are being prepared.
        let mut next = handle.snapshot().as_ref().clone();
        next.generation += 1;
        next.items.push(answer("new", "A new answer.".into()));
        handle.deliver_snapshot_for_test(next);
        assert!(!runtime.shows_publication());
        preparation::drain_fixture(&mut runtime);
        assert!(runtime.shows_publication());
        assert_eq!(runtime.snapshot.items.len(), items().len() + 1);
        assert!(
            runtime.cache.contains_key("new")
                && runtime.cache.values().all(|cached| !cached.placeholder),
            "the new answer is prepared with the rest"
        );

        runtime.set_visible(false).unwrap();
        runtime.cool();
        assert!(!runtime.shows_publication(), "a cold chat reads it again");
    }

    #[test]
    fn a_hidden_chat_keeps_its_presentation_and_shows_it_again_at_once() {
        let (mut runtime, handle) = shown(items());
        let prepared = revisions(&runtime);
        let items = runtime.snapshot.items.clone();
        runtime.set_visible(false).unwrap();
        assert!(runtime.warm_stamp().is_some());
        assert_eq!(revisions(&runtime), prepared);
        assert!(handle.resident_snapshot_with_clock().is_some());
        // Hidden passes reapply visibility; they keep it warm.
        runtime.set_visible(false).unwrap();
        runtime.refresh();
        assert_eq!(revisions(&runtime), prepared);

        runtime.set_visible(true).unwrap();
        assert!(runtime.warm_stamp().is_none());
        assert!(
            runtime.snapshot.items.len() == items.len()
                && runtime
                    .snapshot
                    .items
                    .iter()
                    .zip(&items)
                    .all(|(shown, kept)| Arc::ptr_eq(shown, kept)),
            "the same transcript is shown again"
        );
        assert_eq!(revisions(&runtime), prepared);
        assert!(
            !runtime.preparation.waiting() && runtime.preparation.queued_bytes() == 0,
            "an unchanged return prepares nothing"
        );
    }

    #[test]
    fn a_warm_return_without_news_passes_over_no_messages() {
        let (mut runtime, _handle) = shown(items());
        let stamp = runtime.cache.stamp();
        runtime.show(false);
        assert!(runtime.warm_stamp().is_some());

        let passes = transcript_passes();
        runtime.show(true);
        assert_eq!(transcript_passes(), passes);
        assert_eq!(
            runtime.cache.stamp(),
            stamp,
            "what was derived from it stands"
        );

        // A pass that is made anyway, and changes nothing, keeps it too.
        let snapshot = runtime.snapshot.clone();
        drop(runtime.prepare_transcript_cache(&snapshot));
        assert_eq!(transcript_passes(), passes + 1);
        assert_eq!(runtime.cache.stamp(), stamp);
    }

    #[test]
    fn a_warm_return_with_news_passes_over_the_messages_once() {
        let (mut runtime, handle) = shown(items());
        let stamp = runtime.cache.stamp();
        runtime.show(false);
        let mut next = handle.snapshot().as_ref().clone();
        next.generation += 1;
        next.items.push(answer("new", "A new answer.".into()));
        handle.deliver_snapshot_for_test(next);

        let passes = transcript_passes();
        runtime.show(true);
        assert_eq!(transcript_passes(), passes + 1);
        assert_ne!(runtime.cache.stamp(), stamp);
        preparation::drain_fixture(&mut runtime);
        assert!(runtime.cache.contains_key("new"));
        assert!(runtime.cache.values().all(|cached| !cached.placeholder));
    }

    #[test]
    fn a_syntax_theme_changed_while_hidden_recolours_on_return() {
        const CODE: &str = "fn main() { let answer = 42; }\n";
        let mut messages = items();
        messages.push(answer("code", format!("Run this:\n\n```rust\n{CODE}```\n")));
        let (mut runtime, _handle) = shown(messages);
        let colours = |runtime: &Runtime| {
            runtime.cache["code"]
                .block(Some("rust"), CODE)
                .expect("a highlighted fence")
                .highlight(true)
                .fingerprint()
        };
        let before = colours(&runtime);
        runtime.show(false);
        runtime.set_syntax_theme(crate::settings::SyntaxTheme::SolarizedDark);
        assert!(runtime.warm_stamp().is_some());
        assert!(runtime.cache["code"].preparing);

        let passes = transcript_passes();
        runtime.show(true);
        assert_eq!(transcript_passes(), passes + 1);
        preparation::drain_fixture(&mut runtime);
        assert!(runtime.cache.values().all(|cached| !cached.preparing));
        assert_ne!(colours(&runtime), before);
    }

    #[test]
    fn a_message_still_loading_as_its_chat_hid_finishes_on_return() {
        let (mut runtime, _handle) = attached(items());
        assert!(runtime.cache.values().any(|cached| cached.placeholder));
        runtime.show(false);
        assert!(runtime.warm_stamp().is_some());

        runtime.show(true);
        preparation::drain_fixture(&mut runtime);
        assert!(
            runtime
                .cache
                .values()
                .all(|cached| !cached.placeholder && !cached.preparing)
        );
    }

    #[test]
    fn pull_request_labels_that_changed_while_hidden_are_read_on_return() {
        let mut messages = items();
        messages.push(answer(
            "link",
            "Fixed in https://github.com/acme/widgets/pull/20.".into(),
        ));
        let (mut runtime, _handle) = shown(messages);
        runtime.show(false);
        runtime.set_pull_request_labels(Arc::new(pull_request_links::fixture::fixture()));
        assert!(runtime.warm_stamp().is_some());
        assert!(runtime.cache["link"].preparing);

        let passes = transcript_passes();
        runtime.show(true);
        assert_eq!(transcript_passes(), passes + 1);
        preparation::drain_fixture(&mut runtime);
        assert!(runtime.cache.values().all(|cached| !cached.preparing));
        let markdown::Item::Paragraph(text) = &runtime.cache["link"].markdown.items()[0] else {
            panic!("a paragraph");
        };
        assert!(text.plain().contains("Retry stalled"));
    }

    #[test]
    fn a_warm_return_keeps_the_readers_place_disclosure_and_draft() {
        let (mut runtime, _handle) = shown(items());
        runtime.replace_draft(text_editor::Content::with_text("Unsent draft"));
        runtime.scroll = view::Scroll::new(200.0, 1000.0, 400.0);
        runtime.expanded.edit().insert("answer-2".into());
        let turn = runtime.turns[0].key.clone();
        runtime.opened.edit().insert(turn.clone(), false);
        runtime.unseen_activity = false;
        let scroll = runtime.scroll;
        let turns: Vec<_> = runtime.turns.iter().map(|turn| turn.key.clone()).collect();
        let prepared = revisions(&runtime);

        runtime.set_visible(false).unwrap();
        assert!(runtime.warm_stamp().is_some());
        runtime.refresh();
        runtime.set_visible(true).unwrap();
        runtime.refresh();

        assert_eq!(runtime.composer.text().trim_end(), "Unsent draft");
        assert_eq!(runtime.scroll, scroll, "the reader's place is kept");
        assert!(runtime.expanded.contains("answer-2"));
        assert_eq!(
            runtime.opened.get(&turn),
            Some(&false),
            "a closed turn stays closed"
        );
        assert_eq!(
            runtime
                .turns
                .iter()
                .map(|turn| turn.key.clone())
                .collect::<Vec<_>>(),
            turns
        );
        assert_eq!(revisions(&runtime), prepared);
        assert!(
            !runtime.unseen_activity,
            "an unchanged return is not new activity"
        );
    }

    #[test]
    fn a_full_snapshot_after_a_warm_return_keeps_unchanged_items_prepared() {
        let (mut runtime, handle) = shown(items());
        let prepared = revisions(&runtime);
        runtime.set_visible(false).unwrap();
        // The answer grew and another arrived while hidden; the daemon sends
        // the whole window because the client's generation is not its last.
        let mut next = handle.snapshot().as_ref().clone();
        next.generation = 3;
        next.items = next
            .items
            .iter()
            .map(|item| Arc::new(item.as_ref().clone()))
            .collect();
        let last = next.items.len() - 1;
        let ItemContent::Text { text, .. } = &next.items[last].content else {
            unreachable!()
        };
        next.items[last] = answer(&next.items[last].id, format!("{text}More words.\n"));
        next.items.push(answer("new", "A new answer.".into()));
        runtime.set_visible(true).unwrap();
        handle.deliver_snapshot_for_test(next);
        runtime.refresh();
        preparation::drain_fixture(&mut runtime);
        let after = revisions(&runtime);
        let unchanged = |id: &str| {
            prepared.iter().find(|(old, _)| old == id).map(|(_, r)| *r)
                == after.iter().find(|(new, _)| new == id).map(|(_, r)| *r)
        };
        for index in 0..last {
            assert!(
                unchanged(&format!("answer-{index}")),
                "answer-{index} was prepared again"
            );
        }
        assert!(runtime.cache.values().all(|cached| !cached.placeholder));
        assert!(runtime.cache.contains_key("new"));
        let ItemContent::Text { text, .. } = &runtime.snapshot.items[last].content else {
            unreachable!()
        };
        assert!(text.ends_with("More words.\n"));
    }

    /// They would hold on to the pixels that hiding the chat gives back.
    #[test]
    fn the_widgets_of_a_chat_that_read_a_picture_are_not_kept() {
        let mut transcript = items();
        transcript.push(Arc::new(chat::Item {
            content: ItemContent::Image {
                path: "/picture.png".into(),
                description: "A picture".into(),
                reference: None,
                steered: false,
            },
            ..(*answer("picture", String::new())).clone()
        }));
        let (mut runtime, _handle) = shown(transcript);
        let pixels = || iced::widget::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
        // Whether they are, once the chat is hidden after `read`.
        let mut kept = |read: &dyn Fn(&mut Runtime)| {
            read(&mut runtime);
            runtime.set_visible(false).unwrap();
            assert!(runtime.warm_stamp().is_some(), "the chat itself is kept");
            let kept = runtime.keeps_pane();
            runtime.set_visible(true).unwrap();
            kept
        };
        let nothing = |_: &mut Runtime| {};
        assert!(kept(&nothing));

        let in_a_message = |runtime: &mut Runtime| {
            let cached = &runtime.cache["picture"];
            let source = cached.image_source.clone().expect("it is asked for");
            let attempt = cached.image_attempt;
            images::complete(runtime, &source, attempt, images::Loaded::Ready(pixels()));
            assert!(runtime.cache["picture"].image.is_some());
        };
        let in_an_answer = |runtime: &mut Runtime| {
            let outcome = images::figure::Outcome::Ready {
                handle: pixels(),
                path: None,
                stamp: None,
            };
            drop(images::figure::complete(runtime, 0, 0, outcome));
        };
        let of_a_page = |runtime: &mut Runtime| {
            let outcome = page_previews::Outcome::Ready {
                handle: pixels(),
                size: (1, 1),
            };
            let page = uuid::Uuid::new_v4();
            drop(page_previews::complete(runtime, page, false, outcome));
        };
        let in_the_viewer = |runtime: &mut Runtime| {
            let attachment = chat::Attachment::file("/attached.png");
            let gallery = images::Gallery::attachment(None, attachment, pixels());
            runtime.show_image(gallery, None);
        };
        let reads: [(&str, &dyn Fn(&mut Runtime)); 4] = [
            ("in a message", &in_a_message),
            ("in an answer", &in_an_answer),
            ("of a page", &of_a_page),
            ("in the viewer", &in_the_viewer),
        ];
        for (picture, read) in reads {
            assert!(!kept(read), "a picture {picture}");
        }
        assert!(!kept(&nothing), "the viewer is still open");
        assert!(!kept(&Runtime::dismiss_image_viewer), "it was until now");
        assert!(kept(&nothing), "none was read since the chat was shown");
    }

    #[test]
    fn a_cold_chat_shows_its_messages_again_without_a_read() {
        let (mut runtime, handle) = shown(items());
        runtime.set_visible(false).unwrap();
        runtime.cool();
        assert!(runtime.warm_stamp().is_none());
        assert!(runtime.cache.is_empty());
        assert!(runtime.snapshot.items.is_empty());
        assert!(handle.resident_snapshot_with_clock().is_some());

        runtime.set_visible(true).unwrap();
        assert_eq!(runtime.snapshot.items.len(), items().len());
        preparation::drain_fixture(&mut runtime);
        assert!(runtime.cache.values().all(|cached| !cached.placeholder));
    }

    #[test]
    fn a_chat_that_holds_nothing_waits_for_the_daemon_as_it_opens() {
        let (mut runtime, handle) = shown(items());
        runtime.set_visible(false).unwrap();
        runtime.cool();
        runtime.stop_holding();
        assert!(handle.resident_snapshot_with_clock().is_none());
        runtime.set_visible(true).unwrap();
        assert!(runtime.cache.is_empty());
        // Left again, it holds what it has by then.
        runtime.set_visible(false).unwrap();
        assert!(runtime.held().is_some());
    }

    /// With many agents at work, most updates are to chats nobody sees.
    #[test]
    fn a_cold_chat_shares_what_its_client_published() {
        let (mut runtime, handle) = shown(items());
        // Its transcript is left out before anyone asks, once a publication.
        let (hidden, _) = handle.hidden_snapshot_with_clock().unwrap();
        let (again, _) = handle.hidden_snapshot_with_clock().unwrap();
        assert!(hidden.items.is_empty() && Arc::ptr_eq(&hidden, &again));

        runtime.set_visible(false).unwrap();
        runtime.cool();
        for generation in 2..4 {
            handle.deliver_snapshot_for_test(Snapshot {
                ready: true,
                generation,
                items: items(),
                ..Snapshot::default()
            });
            let (published, _) = handle.hidden_snapshot_with_clock().unwrap();
            runtime.refresh();
            assert_eq!(runtime.snapshot.generation, generation);
            assert!(runtime.snapshot.items.is_empty());
            assert!(
                Arc::ptr_eq(&runtime.snapshot, &published),
                "an update to a hidden chat copied its snapshot"
            );
        }
    }

    #[test]
    fn a_chat_too_large_to_keep_goes_cold_as_it_hides() {
        let body = "word ".repeat(CHAT_BYTES / 5 + 1);
        let (mut runtime, handle) = attached(vec![answer("huge", body)]);
        assert!(runtime.warm_bytes() > CHAT_BYTES);
        runtime.set_visible(false).unwrap();
        assert!(runtime.warm_stamp().is_none());
        assert!(runtime.cache.is_empty());
        // Only what was prepared of it is too large.
        assert!(handle.resident_snapshot_with_clock().is_some());
    }

    #[test]
    fn a_warm_chat_whose_client_lost_its_body_goes_cold() {
        let (mut runtime, handle) = shown(items());
        runtime.set_visible(false).unwrap();
        // A resync or policy change replaced the kept body with metadata.
        handle.set_interest(false, false).unwrap();
        runtime.refresh();
        assert!(runtime.warm_stamp().is_none());
        assert!(runtime.cache.is_empty());
    }

    #[test]
    fn a_warm_chat_that_reads_while_hidden_goes_cold_instead_of_preparing() {
        let (mut runtime, handle) = shown(items());
        // A local follow-up keeps the client reading while the chat is hidden.
        runtime
            .followups
            .push(Followup::new(0, "Then this".into(), Vec::new(), None));
        runtime.set_visible(false).unwrap();
        assert!(runtime.warm_stamp().is_some());
        runtime.refresh();
        assert!(runtime.warm_stamp().is_some(), "nothing new, so still warm");

        let mut next = handle.snapshot().as_ref().clone();
        next.generation = 2;
        next.items.push(answer("new", "A new answer.".into()));
        handle.deliver_snapshot_for_test(next);
        runtime.refresh();
        assert!(runtime.warm_stamp().is_none());
        assert!(runtime.cache.is_empty(), "nothing is prepared while hidden");
        assert!(!runtime.preparation.waiting());
        assert_eq!(runtime.snapshot.generation, 2, "its metadata still follows");
    }

    #[test]
    fn a_warm_chat_waiting_on_the_person_shows_its_request_as_it_opens() {
        let (mut runtime, handle) = shown(items());
        runtime.set_visible(false).unwrap();
        let before = revisions(&runtime);
        runtime.follow_activity(ActivityState::Approval);

        handle.deliver_snapshot_for_test(asking(&handle));
        runtime.refresh();
        assert!(runtime.warm_stamp().is_some(), "it keeps its presentation");
        assert_eq!(revisions(&runtime), before, "nothing is prepared hidden");

        runtime.set_visible(true).unwrap();
        assert_eq!(runtime.snapshot.requests.len(), 1);
        assert_eq!(revisions(&runtime), before, "its messages are kept");
    }

    #[test]
    fn a_chat_attached_out_of_sight_opens_without_a_read() {
        let (mut runtime, handle) = attached_hidden(items());
        runtime.show_attached(false, ActivityState::Idle);
        assert!(runtime.cache.is_empty(), "nothing is prepared hidden");
        assert!(runtime.snapshot.items.is_empty());
        assert_eq!(runtime.held().unwrap().1, handle.body_bytes());
        assert!(handle.body_bytes() > 0);
        assert!(!handle.reads_ahead_for_test(), "it holds all there is");

        runtime.set_visible(true).unwrap();
        assert_eq!(runtime.snapshot.items.len(), items().len());

        // Its agent may have gone on while it was being attached.
        let (mut runtime, handle) = attached_hidden(items());
        handle.observe_activity_for_test(ActivityState::Approval);
        runtime.show_attached(false, handle.activity());
        assert!(handle.reads_ahead_for_test());
    }

    /// It is likely to be opened next, so what it said last is read ahead,
    /// once.
    #[test]
    fn a_hidden_chat_is_read_once_as_its_agent_comes_to_rest() {
        for rest in [
            ActivityState::Idle,
            ActivityState::Background,
            ActivityState::Approval,
        ] {
            let (mut runtime, handle) = shown(items());
            runtime.follow_activity(ActivityState::Working);
            runtime.set_visible(false).unwrap();
            runtime.cool();
            runtime.stop_holding();
            runtime.follow_activity(ActivityState::Working);
            assert!(!handle.reads_ahead_for_test(), "it has yet to finish");

            runtime.follow_activity(rest);
            assert!(handle.reads_ahead_for_test());
            handle.deliver_snapshot_for_test(asking(&handle));
            runtime.refresh();
            assert!(runtime.cache.is_empty(), "nothing is prepared hidden");
            // Let go for others, it isn't held again for the same report.
            runtime.stop_holding();
            runtime.follow_activity(rest);
            assert!(runtime.held().is_none());
            assert!(handle.resident_snapshot_with_clock().is_none());

            runtime.follow_activity(ActivityState::Working);
            runtime.follow_activity(rest);
            handle.deliver_snapshot_for_test(asking(&handle));
            runtime.set_visible(true).unwrap();
            assert_eq!(runtime.snapshot.requests.len(), 1);
            assert_eq!(runtime.snapshot.items.len(), items().len());
        }
    }

    #[test]
    fn the_chats_left_last_hold_their_messages() {
        // One text that all of them share, so that this takes no memory.
        let long = vec![answer("long", "word ".repeat(CHAT_BYTES / 5))];
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let mut chats = Vec::new();
        for _ in 0..4 {
            let (mut runtime, handle) = attached_hidden(long.clone());
            runtime.show_attached(false, ActivityState::Idle);
            let card = runtime.target.card;
            app.cards.insert(card, CardRuntime::Chat(Box::new(runtime)));
            chats.push((card, handle));
            app.trim_warm_chats();
        }
        let held = |chats: &[(CardId, Arc<ClientHandle>)]| -> Vec<bool> {
            chats
                .iter()
                .map(|(_, handle)| handle.resident_snapshot_with_clock().is_some())
                .collect()
        };
        assert_eq!(held(&chats), [false, false, true, true]);

        // The activity wake trims before the reply arrives. Two reads can
        // both be outstanding and neither chat has any bytes to count yet.
        let mut finishing = Vec::new();
        for (card, handle) in &chats[..2] {
            let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(card) else {
                panic!("a chat");
            };
            runtime.follow_activity(ActivityState::Working);
            runtime.follow_activity(ActivityState::Idle);
            assert!(handle.reads_ahead_for_test());
            finishing.push(runtime.target);
            app.trim_warm_chats();
        }
        assert_eq!(held(&chats), [false, false, true, true]);
        for (_, handle) in &chats[..2] {
            handle.deliver_snapshot_for_test(Snapshot {
                ready: true,
                generation: 2,
                items: long.clone(),
                ..Snapshot::default()
            });
        }
        assert_eq!(held(&chats), [true; 4]);
        drop(app.handle_chat_ui(Action::Wake(finishing[0], Wake::HiddenBodyGrew)));
        assert_eq!(held(&chats), [true, true, false, false]);
    }

    #[test]
    fn a_parked_warm_chat_follows_a_syntax_theme_change() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (mut runtime, _handle) = shown(items());
        runtime.set_visible(false).unwrap();
        assert!(runtime.warm_stamp().is_some());
        let card = runtime.target.card;
        app.chat_ui.parked.insert(card, Box::new(runtime));
        use crate::settings::{AppTheme, EditorSyntaxTheme, SyntaxTheme};
        let mut change = |set: &dyn Fn(&mut crate::settings::AppSettings)| {
            let previous = app.settings.clone();
            set(&mut app.settings);
            assert_ne!(previous.syntax_theme(), app.settings.syntax_theme());
            drop(app.synchronize_settings(&previous));
            app.chat_ui.parked[&card].syntax_theme
        };
        assert_eq!(
            change(&|settings| settings.editor_syntax_theme = EditorSyntaxTheme::Ocean),
            SyntaxTheme::Ocean
        );
        // Under Match app, the palette is a named app theme's own, so
        // switching between two of them recolours code too.
        assert_eq!(
            change(&|settings| {
                settings.editor_syntax_theme = EditorSyntaxTheme::Auto;
                settings.app_theme = AppTheme::Dracula;
            }),
            SyntaxTheme::App(AppTheme::Dracula)
        );
        assert_eq!(
            change(&|settings| settings.app_theme = AppTheme::Nord),
            SyntaxTheme::App(AppTheme::Nord)
        );
    }

    #[test]
    fn the_budget_keeps_the_most_recently_hidden_chats_warm() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let mut cards = Vec::new();
        // One chat hidden per channel switch, as each switch applies the
        // budget once.
        for _ in 0..CHATS + 2 {
            let (mut runtime, _handle) = shown(items());
            runtime.set_visible(false).unwrap();
            let card = runtime.target.card;
            app.cards.insert(card, CardRuntime::Chat(Box::new(runtime)));
            cards.push(card);
            app.trim_warm_chats();
        }
        let warm = |app: &Cagents, card: &CardId| match app.cards.get(card) {
            Some(CardRuntime::Chat(runtime)) => runtime.warm_stamp().is_some(),
            _ => unreachable!(),
        };
        assert!(!warm(&app, &cards[0]) && !warm(&app, &cards[1]));
        assert!(cards[2..].iter().all(|card| warm(&app, card)));
        // Nothing went warm since, so another pass changes nothing.
        app.trim_warm_chats();
        assert!(cards[2..].iter().all(|card| warm(&app, card)));
    }

    /// Switching scope hides every pane of the one left before the returning
    /// panes are laid out and shown. The budget must wait for them: with eight
    /// others hidden since, the chat being returned to is otherwise the one
    /// hidden longest, and would be cooled just as it is shown.
    #[test]
    fn returning_to_a_channel_after_eight_others_keeps_its_chat_ready() {
        use crate::model::{ChannelId, ProjectChannel, ProjectId};
        use crate::repository::RepositoryId;
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let project = ProjectId::new();
        app.sidebar_model
            .projects
            .push(crate::sidebar::SidebarProject::new(
                project,
                RepositoryId::new(),
                "project".into(),
                "/repo".into(),
                vec![crate::sidebar::SidebarWorktree::from_durable(
                    crate::model::WorktreeId::new(),
                    "/repo".into(),
                    Some("main".into()),
                )],
                Vec::new(),
            ));
        let mut channels = Vec::new();
        let mut cards = Vec::new();
        for ordinal in 0..=CHATS {
            let (runtime, _handle) = shown(items());
            let card = runtime.target.card;
            let channel = ChannelId::new();
            let durable = Arc::make_mut(&mut app.durable);
            let mut state = durable.cards[0].clone();
            state.id = card;
            state.kind = crate::model::CardKind::Chat(runtime.session.clone());
            durable.cards.push(state);
            durable.channels.push(ProjectChannel {
                title_source: Default::default(),
                id: channel,
                project_id: project,
                title: format!("Channel {ordinal}"),
                ordinal: ordinal as u32,
                shared: false,
                cards: vec![card],
                focused: Some(card),
                checkout: None,
            });
            app.cards.insert(card, CardRuntime::Chat(Box::new(runtime)));
            channels.push(channel);
            cards.push(card);
        }
        app.refresh_sidebar_channels();
        app.workspace.resize_viewport(1200.0);
        let runtime = |app: &Cagents, card: &CardId| match app.cards.get(card) {
            Some(CardRuntime::Chat(runtime)) => {
                let ready = !runtime.cache.is_empty()
                    && runtime.cache.values().all(|cached| !cached.placeholder);
                (runtime.visible.load(Ordering::Relaxed), ready)
            }
            _ => unreachable!(),
        };
        // Read the first channel, then visit the other eight in turn.
        for channel in &channels {
            drop(app.select_channel(*channel));
        }
        assert_eq!(runtime(&app, &cards[0]), (false, true), "kept warm");
        drop(app.select_channel(channels[0]));
        assert_eq!(
            runtime(&app, &cards[0]),
            (true, true),
            "the chat returned to is shown as it was left"
        );
        assert!(
            cards[1..]
                .iter()
                .all(|card| runtime(&app, card) == (false, true)),
            "the eight hidden since stay within the budget"
        );
    }

    /// A long working conversation: each exchange reasons before answering,
    /// every third one runs a command, and each answer is mostly short code
    /// lines, which its row's height estimate counts as far fewer lines than
    /// it lays out.
    fn long_conversation() -> Vec<Arc<chat::Item>> {
        let code: String = (0..34)
            .map(|line| format!("    let value_{line} = state.next({line});\n"))
            .collect();
        let mut items = Vec::new();
        for step in 1..=30 {
            items.push(Arc::new(chat::Item {
                id: format!("{step}-prompt"),
                role: chat::Role::User,
                content: ItemContent::Text {
                    text: format!("Next, step {step}: keep going and show the code."),
                    thinking: false,
                    phase: chat::Phase::Final,
                },
                started_at: None,
                at: None,
            }));
            items.push(Arc::new(chat::Item {
                id: format!("{step}-thinking"),
                role: chat::Role::Assistant,
                content: ItemContent::Text {
                    text: "I should read the stream first, then its caller. ".repeat(6),
                    thinking: true,
                    phase: chat::Phase::Final,
                },
                started_at: None,
                at: None,
            }));
            if step % 3 == 0 {
                items.push(Arc::new(chat::Item {
                    id: format!("{step}-command"),
                    role: chat::Role::Assistant,
                    content: ItemContent::Command {
                        label: String::new(),
                        command: "cargo test -p ledger".into(),
                        working_directory: "/project".into(),
                        action: chat::CommandAction::Run,
                        status: chat::ToolStatus::Succeeded,
                        exit_code: Some(0),
                        duration_ms: Some(1_250),
                        output: "test ledger::case ... ok\n".repeat(14),
                    },
                    started_at: None,
                    at: None,
                }));
            }
            items.push(answer(
                &format!("{step}-answer"),
                format!(
                    "## {step}. Stream the ledger\n\nThe failure comes from \
                     **LedgerStream** holding state across calls.\n\n- One.\n- Two.\n\n\
                     ```rust\n{code}```\n\nTo check it locally:\n\n```sh\ncargo test\n```\n\n\
                     | Check | Before | After |\n| --- | --- | --- |\n| Tests | 37 | 39 |\n"
                ),
            ));
        }
        items
    }

    /// Switching channel drops a pane's widget tree, so the returning
    /// transcript is laid out afresh with only the rows near its end mounted:
    /// the rows the reader left are placeholders at first. Whether the chat
    /// stayed warm or went cold, the reader sees the same row at the top, at
    /// the same offset within it, as when they left.
    #[test]
    fn returning_to_a_channel_shows_the_reader_the_same_place() {
        use crate::model::{ChannelId, ProjectChannel, ProjectId};
        use crate::repository::RepositoryId;
        use cosmic::iced::advanced::widget::{Operation, operation};
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Rectangle, Size, Vector, mouse};

        /// The transcript's top, and the bounds of each message laid out.
        struct Reader {
            scroll: widget::Id,
            ids: Vec<(widget::Id, String)>,
            content: Option<Rectangle>,
            top: f32,
            rows: Vec<(String, Rectangle)>,
        }
        impl Operation for Reader {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn custom(
                &mut self,
                _: Option<&widget::Id>,
                _: Rectangle,
                state: &mut dyn std::any::Any,
            ) {
                // Only messages laid out, not their placeholders' bounds.
                if let Some(policy) = state.downcast_mut::<virtualized::PlaceholderPolicy>() {
                    policy.visit = false;
                }
            }
            fn scrollable(
                &mut self,
                id: Option<&widget::Id>,
                _: Rectangle,
                content: Rectangle,
                translation: Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                if id == Some(&self.scroll) {
                    self.content = Some(content);
                    self.top = translation.y;
                }
            }
            fn container(&mut self, id: Option<&widget::Id>, bounds: Rectangle) {
                if let Some((_, item)) = self.ids.iter().find(|(known, _)| Some(known) == id) {
                    self.rows.push((item.clone(), bounds));
                }
            }
        }
        impl Reader {
            /// The innermost message at the top of the transcript, or the next
            /// one below it, and how far into it the top is.
            fn place(&self) -> Option<(String, f32)> {
                let content = self.content?;
                let rows = || {
                    self.rows
                        .iter()
                        .map(|(item, bounds)| (item, bounds.y - content.y, bounds.height))
                };
                rows()
                    .filter(|(_, y, height)| *y <= self.top && y + height > self.top)
                    .max_by(|a, b| a.1.total_cmp(&b.1))
                    .or_else(|| {
                        rows()
                            .filter(|(_, y, _)| *y > self.top)
                            .min_by(|a, b| a.1.total_cmp(&b.1))
                    })
                    .map(|(item, y, _)| (item.clone(), self.top - y))
            }
        }

        let items = long_conversation();
        for cold in [false, true] {
            let mut app = crate::app::tests::context_inspector_test_app(true);
            let project = ProjectId::new();
            app.sidebar_model
                .projects
                .push(crate::sidebar::SidebarProject::new(
                    project,
                    RepositoryId::new(),
                    "project".into(),
                    "/repo".into(),
                    vec![crate::sidebar::SidebarWorktree::from_durable(
                        crate::model::WorktreeId::new(),
                        "/repo".into(),
                        Some("main".into()),
                    )],
                    Vec::new(),
                ));
            let mut channels = Vec::new();
            let mut handles = Vec::new();
            for (ordinal, items) in [items.clone(), self::items()].into_iter().enumerate() {
                let (runtime, handle) = shown(items);
                let card = runtime.target.card;
                let durable = Arc::make_mut(&mut app.durable);
                let mut state = durable.cards[0].clone();
                state.id = card;
                state.kind = crate::model::CardKind::Chat(runtime.session.clone());
                durable.cards.push(state);
                let channel = ChannelId::new();
                durable.channels.push(ProjectChannel {
                    title_source: Default::default(),
                    id: channel,
                    project_id: project,
                    title: format!("Channel {ordinal}"),
                    ordinal: ordinal as u32,
                    shared: false,
                    cards: vec![card],
                    focused: Some(card),
                    checkout: None,
                });
                app.cards.insert(card, CardRuntime::Chat(Box::new(runtime)));
                channels.push((channel, card));
                handles.push(handle);
            }
            app.refresh_sidebar_channels();
            app.workspace.resize_viewport(1200.0);
            let (reading, card) = channels[0];
            let mut renderer = crate::app::tests::headless_renderer();
            let mut cache = Cache::default();
            let mut clock = cosmic::iced::time::Instant::now();
            // One frame of the whole window, as the shell runs it after an
            // update, with the pointer over the transcript.
            let mut frame = |app: &mut Cagents, cache: &mut Cache, events: &[Event]| {
                clock += std::time::Duration::from_millis(16);
                let pointer = Point::new(700.0, 500.0);
                let mut ui = UserInterface::build(
                    app.view(),
                    Size::new(1500.0, 940.0),
                    std::mem::take(cache),
                    &mut renderer,
                );
                let mut messages = Vec::new();
                let mut redraw = vec![Event::Window(cosmic::iced::window::Event::RedrawRequested(
                    clock,
                ))];
                redraw.extend_from_slice(events);
                ui.update(
                    &redraw,
                    mouse::Cursor::Available(pointer),
                    &mut renderer,
                    &mut cosmic::iced::advanced::clipboard::Null,
                    &mut messages,
                );
                ui.draw(
                    &mut renderer,
                    &cosmic::Theme::dark(),
                    &cosmic::iced::advanced::renderer::Style::default(),
                    mouse::Cursor::Available(pointer),
                );
                let mut reader = Reader {
                    scroll: card_control_id(card, "chat-transcript"),
                    ids: items
                        .iter()
                        .map(|item| (scroll::item_id(&item.id), item.id.clone()))
                        .collect(),
                    content: None,
                    top: 0.0,
                    rows: Vec::new(),
                };
                ui.operate(&renderer, &mut reader);
                *cache = ui.into_cache();
                for message in messages {
                    drop(app.update(message));
                }
                reader.place()
            };

            drop(app.select_channel(reading));
            for _ in 0..3 {
                frame(&mut app, &mut cache, &[]);
            }
            let wheel = Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 },
            });
            for _ in 0..240 {
                frame(&mut app, &mut cache, std::slice::from_ref(&wheel));
            }
            for _ in 0..12 {
                frame(&mut app, &mut cache, &[]);
            }
            // Read on up to a place well into an answer, not at its start.
            let mut left = frame(&mut app, &mut cache, &[]).expect("the reader's place");
            for _ in 0..40 {
                if left.0.ends_with("-answer") && left.1 > 200.0 {
                    break;
                }
                frame(&mut app, &mut cache, std::slice::from_ref(&wheel));
                for _ in 0..10 {
                    left = frame(&mut app, &mut cache, &[]).expect("the reader's place");
                }
            }
            assert!(
                left.0.ends_with("-answer") && left.1 > 200.0,
                "the reader is well into an answer: {left:?}"
            );

            drop(app.select_channel(channels[1].0));
            frame(&mut app, &mut cache, &[]);
            let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
                unreachable!()
            };
            assert!(runtime.warm_stamp().is_some(), "the chat left stays warm");
            if cold {
                runtime.cool();
            }
            drop(app.select_channel(reading));
            if cold {
                // The daemon hydrates the cold chat again, and its messages are
                // prepared while the reader waits.
                frame(&mut app, &mut cache, &[]);
                let mut hydrated = handles[0].snapshot().as_ref().clone();
                hydrated.items = items.clone();
                handles[0].deliver_snapshot_for_test(hydrated);
                let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
                    unreachable!()
                };
                runtime.refresh();
                frame(&mut app, &mut cache, &[]);
                let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
                    unreachable!()
                };
                preparation::drain_fixture(runtime);
            }
            let returned = frame(&mut app, &mut cache, &[]).expect("the reader's place");
            assert_eq!(returned.0, left.0, "cold: {cold}");
            assert!(
                (returned.1 - left.1).abs() <= 1.0,
                "cold: {cold}: the reader left {left:?} and returned to {returned:?}"
            );
            for _ in 0..3 {
                assert_eq!(frame(&mut app, &mut cache, &[]), Some(returned.clone()));
            }
        }
    }
}
