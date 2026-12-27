pub(super) use cagents_ui_composer::file_suggestions::{ReadError, ReadResult, Request, State};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Provider;
    use crate::app::chat_ui::{self, Action, Target};
    use crate::app::{Message, Task};
    use cagents_ui_composer::file_suggestions::MAX_AGE;
    use cosmic::iced::{self, futures::StreamExt};
    use cosmic::widget::text_editor;
    use std::path::Path;
    use std::process::Command;
    use std::sync::Arc;
    use std::time::Instant;

    fn git(checkout: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(checkout)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn rows<'a>(state: &'a State, checkout: &Path, query: &str) -> Vec<&'a str> {
        state
            .candidates(checkout, query)
            .into_iter()
            .map(|row| row.name)
            .collect()
    }

    fn listed<const N: usize>(paths: [&str; N]) -> ReadResult {
        ReadResult::Listed(Arc::new(paths.map(str::to_owned)), None)
    }

    fn listing_failed() -> Result<ReadResult, ReadError> {
        Err(ReadError::listing_failed_for_test())
    }

    #[test]
    fn a_hidden_chat_reuses_the_pending_file_read_on_return() {
        use chat_ui::tests::{chat_runtime_mut, draft_chat_in};

        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = draft_chat_in(&mut app, Provider::Claude, checkout);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.set_visible(true).unwrap();
        let target = runtime.target;
        let now = Instant::now();
        let in_flight = runtime.file_suggestions.begin(checkout, now, true).unwrap();
        runtime.set_visible(false).unwrap();
        runtime.set_visible(true).unwrap();
        assert!(
            runtime
                .file_suggestions
                .begin(checkout, now, true)
                .is_none()
        );
        drop(app.handle_chat_ui(Action::Files(target, in_flight, Ok(listed(["visible.rs"])))));
        let runtime = chat_runtime_mut(&mut app, card);
        assert_eq!(
            rows(&runtime.file_suggestions, checkout, ""),
            ["visible.rs"]
        );

        let pending = runtime
            .file_suggestions
            .begin(checkout, Instant::now() + MAX_AGE, false)
            .unwrap();
        runtime.set_visible(false).unwrap();
        drop(app.handle_chat_ui(Action::Files(target, pending, Ok(listed(["hidden.rs"])))));
        let runtime = chat_runtime_mut(&mut app, card);
        assert!(!runtime.file_suggestions.is_reading());
        assert!(runtime.file_suggestions.paths(checkout).is_none());
    }

    #[test]
    fn refresh_keeps_the_highlighted_path_for_tab_and_enter_until_it_disappears() {
        use chat_ui::test_support::coded_key;
        use chat_ui::tests::{chat_runtime_mut, composer_key_messages, draft_chat_in};
        use iced::keyboard::key::{Code, Named};

        let renderer = crate::app::tests::headless_renderer();
        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path();
        let reordered = ["aaa.txt", "bbb.txt", "ccc.txt", "ddd.txt"];
        let removed = ["aaa.txt", "bbb.txt", "ddd.txt", "eee.txt"];
        for (key, code, new_rows, chosen) in [
            (Named::Tab, Code::Tab, reordered, "ccc.txt"),
            (Named::Enter, Code::Enter, reordered, "ccc.txt"),
            (Named::Tab, Code::Tab, removed, "aaa.txt"),
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = draft_chat_in(&mut app, Provider::Claude, checkout);
            let runtime = chat_runtime_mut(&mut app, card);
            runtime.set_visible(true).unwrap();
            let target = runtime.target;
            runtime.composer_action(text_editor::Action::Edit(text_editor::Edit::Insert('@')));
            let initial = runtime
                .file_suggestions
                .begin(checkout, Instant::now(), false)
                .unwrap();
            drop(app.handle_chat_ui(Action::Files(
                target,
                initial,
                Ok(listed(["bbb.txt", "ccc.txt", "ddd.txt"])),
            )));
            let runtime = chat_runtime_mut(&mut app, card);
            let refresh = runtime
                .file_suggestions
                .begin(checkout, Instant::now() + MAX_AGE, false)
                .unwrap();
            drop(app.handle_chat_ui(Action::CompletionMove(target, true)));
            drop(app.handle_chat_ui(Action::Files(target, refresh, Ok(listed(new_rows)))));

            let messages =
                composer_key_messages(&app, card, 900.0, coded_key(key, code), &renderer);
            let [Message::ChatUi(action @ Action::Complete(_, choice, _))] = messages.as_slice()
            else {
                panic!("key chooses a file")
            };
            assert_eq!(choice.insertion, chosen);
            drop(app.handle_chat_ui(action.clone()));
            assert_eq!(
                chat_runtime_mut(&mut app, card).composer.text(),
                format!("{chosen} ")
            );
        }
    }

    async fn file_reply(task: Task<Message>) -> Action {
        let mut stream = iced::runtime::task::into_stream(task).expect("composer schedules a read");
        while let Some(effect) = stream.next().await {
            if let iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(
                action @ Action::Files(..),
            ))) = effect
            {
                return action;
            }
        }
        panic!("composer listing must answer");
    }

    fn type_character(target: Target, character: char) -> Action {
        Action::Composer(
            target,
            text_editor::Action::Edit(text_editor::Edit::Insert(character)),
        )
    }

    #[test]
    fn a_failed_refresh_does_not_show_an_error_for_an_unmatched_mention_with_a_listing() {
        use chat_ui::tests::{chat_runtime_mut, draft_chat_in, visible_text};

        let mut app = crate::app::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path();
        let card = draft_chat_in(&mut app, Provider::Claude, checkout);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.set_visible(true).unwrap();
        let target = runtime.target;
        for character in "@unmatched".chars() {
            drop(app.handle_chat_ui(type_character(target, character)));
        }
        let runtime = chat_runtime_mut(&mut app, card);
        let first = runtime.file_suggestions.first_pending_request();
        drop(app.handle_chat_ui(Action::Files(target, first, Ok(listed(["file.txt"])))));

        let runtime = chat_runtime_mut(&mut app, card);
        let refresh = runtime
            .file_suggestions
            .begin(checkout, Instant::now() + MAX_AGE, false)
            .unwrap();
        drop(app.handle_chat_ui(Action::Files(target, refresh, listing_failed())));
        let runtime = chat_runtime_mut(&mut app, card);
        assert!(rows(&runtime.file_suggestions, checkout, "unmatched").is_empty());
        assert_eq!(
            rows(&runtime.file_suggestions, checkout, "file"),
            ["file.txt"]
        );
        assert!(
            !visible_text(&app, card).contains(&ReadError::listing_failed_message().to_owned())
        );
    }

    #[test]
    fn a_new_composer_mention_recovers_after_git_init() {
        use chat_ui::test_support::coded_key;
        use chat_ui::tests::{
            chat_runtime_mut, composer_key_messages, draft_chat_in, visible_text,
        };
        use iced::keyboard::key::{Code, Named};

        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().canonicalize().unwrap();
        git(&parent, &["init", "--template="]);
        let checkout = &parent.join("plain");
        std::fs::create_dir(checkout).unwrap();
        std::fs::write(checkout.join("file.txt"), "untracked").unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = draft_chat_in(&mut app, Provider::Claude, checkout);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.set_visible(true).unwrap();
        let target = runtime.target;
        drop(app.handle_chat_ui(type_character(target, '@')));
        let request = chat_runtime_mut(&mut app, card)
            .file_suggestions
            .first_pending_request();
        let mut command = request.command();
        command.env("GIT_CEILING_DIRECTORIES", &parent);
        let result = executor.block_on(Request::read_with(&mut command, None));
        assert!(matches!(&result, Err(error) if error.is_not_repository()));
        drop(app.handle_chat_ui(Action::Files(target, request, result)));
        let reason = "File suggestions need a Git repository".to_owned();
        assert!(visible_text(&app, card).contains(&reason));

        let renderer = crate::app::tests::headless_renderer();
        for (key, code) in [
            (Named::Tab, Code::Tab),
            (Named::Enter, Code::Enter),
            (Named::ArrowUp, Code::ArrowUp),
            (Named::ArrowDown, Code::ArrowDown),
        ] {
            let messages =
                composer_key_messages(&app, card, 900.0, coded_key(key, code), &renderer);
            assert!(!messages.iter().any(|message| matches!(
                message,
                Message::ChatUi(Action::Complete(..) | Action::CompletionMove(..))
            )));
        }

        drop(app.handle_chat_ui(type_character(target, 'f')));
        assert!(
            !chat_runtime_mut(&mut app, card)
                .file_suggestions
                .is_reading()
        );
        let messages = composer_key_messages(
            &app,
            card,
            900.0,
            coded_key(Named::Escape, Code::Escape),
            &crate::app::tests::headless_renderer(),
        );
        let [Message::ChatUi(action @ Action::CompletionDismiss(_))] = messages.as_slice() else {
            panic!("Escape dismisses the file suggestion message");
        };
        drop(app.handle_chat_ui(action.clone()));
        assert!(!visible_text(&app, card).contains(&reason));

        git(checkout, &["init"]);
        drop(app.handle_chat_ui(type_character(target, ' ')));
        let retry = app.handle_chat_ui(type_character(target, '@'));
        assert!(
            chat_runtime_mut(&mut app, card)
                .file_suggestions
                .is_reading()
        );
        assert!(!visible_text(&app, card).contains(&reason));
        let recovered = executor.block_on(file_reply(retry));
        drop(app.handle_chat_ui(recovered));
        let text = visible_text(&app, card);
        assert!(text.contains(&"file.txt".to_owned()));
        assert!(!text.contains(&reason));
    }

    #[tokio::test]
    async fn composer_refreshes_after_staged_add_rename_and_removal() {
        use chat_ui::tests::{chat_runtime_mut, draft_chat_in};

        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path();
        git(checkout, &["init"]);
        std::fs::write(checkout.join("file-before.txt"), "rename me").unwrap();
        std::fs::write(checkout.join("file-remove.txt"), "delete me").unwrap();
        git(checkout, &["add", "."]);

        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = draft_chat_in(&mut app, Provider::Claude, checkout);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.set_visible(true).unwrap();
        let target = runtime.target;
        let first = file_reply(app.handle_chat_ui(type_character(target, '@'))).await;
        drop(app.handle_chat_ui(first));
        let runtime = chat_runtime_mut(&mut app, card);
        assert_eq!(
            rows(&runtime.file_suggestions, checkout, ""),
            ["file-before.txt", "file-remove.txt"]
        );

        git(checkout, &["mv", "file-before.txt", "file-after.txt"]);
        git(checkout, &["rm", "-f", "file-remove.txt"]);
        std::fs::write(checkout.join("file-added.txt"), "new").unwrap();
        git(checkout, &["add", "file-added.txt"]);
        runtime.file_suggestions.expire_refresh_for_test();

        let refreshed = file_reply(app.handle_chat_ui(type_character(target, 'f'))).await;
        drop(app.handle_chat_ui(refreshed));
        let runtime = chat_runtime_mut(&mut app, card);
        let (_, candidates) = runtime.completion().unwrap();
        assert_eq!(
            candidates
                .into_iter()
                .map(|row| row.name)
                .collect::<Vec<_>>(),
            ["file-added.txt", "file-after.txt"]
        );
    }
}
