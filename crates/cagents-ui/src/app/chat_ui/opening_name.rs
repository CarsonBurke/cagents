//! Names a channel from its conversation's first prompt when the chat's
//! loaded window starts after that prompt, as a long conversation's does.
//!
//! A snapshot only names a channel from history it shows from the start (see
//! `snapshot_opening`). A channel whose automatic name was lost, or one a
//! long conversation was resumed into, keeps "New channel" until its provider
//! reports a title. Opening its chat reads
//! the head of the conversation's transcript off the window's thread,
//! and offers the first prompt's name through the observation that snapshot
//! names use, so it is published with the same shared-view proof and never
//! replaces a name the reader gave.
use super::*;
use crate::device_service::ReadFailure;

/// Transcript heads read at once. A window that starts with many unnamed
/// channels queues their reads rather than contending for the disk.
static READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

const FIRST_RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

pub(super) enum ReadState {
    Reading { retry_delay: Duration },
    RetryAt { at: Instant, next_delay: Duration },
    Settled(Option<String>),
}

/// Reads the first prompt that names a task. A successful empty read is
/// final. A Device connection failure can be retried.
fn read(launch: &chat::Launch) -> Result<Option<String>, ReadFailure> {
    if crate::device::is_remote() {
        return cagents_conversation_history::remote::opening_name(launch.clone());
    }
    Ok(cagents_conversation_history::opening_name(launch))
}

/// A pane saved under a name Muse picked, and what to call it instead.
#[derive(Debug, Clone)]
pub struct Retitle {
    card: CardId,
    picked: String,
    title: String,
}

impl Cagents {
    /// Checks each saved Muse pane's title once, off the window's thread, for
    /// the names Muse picks at random, which builds before this one saved.
    pub(super) fn check_muse_titles(&mut self) -> Task<Message> {
        if crate::device::is_remote() {
            return Task::none();
        }
        let saved = self
            .durable
            .cards
            .iter()
            .filter_map(|card| {
                let CardKind::Chat(session) = &card.kind else {
                    return None;
                };
                let launch = &session.launch;
                (launch.provider == Provider::Muse
                    && !crate::workspace_model::is_unnamed_chat(&card.title, Provider::Muse)
                    && self
                        .chat_ui
                        .checked_titles
                        .insert(launch.session_id.clone()?))
                .then(|| (card.id, launch.clone(), card.title.clone()))
            })
            .collect::<Vec<_>>();
        if saved.is_empty() {
            return Task::none();
        }
        cosmic::task::future(async move {
            let titles = tokio::task::spawn_blocking(move || {
                saved
                    .into_iter()
                    .filter_map(|(card, launch, picked)| {
                        let title = crate::agent::muse::instead_of_own_name(&launch, &picked)?;
                        Some(Retitle {
                            card,
                            picked,
                            title,
                        })
                    })
                    .collect()
            })
            .await
            .unwrap_or_default();
            Message::ChatUi(Action::MuseTitles(titles))
        })
    }

    pub(super) fn retitle_muse_panes(&mut self, titles: Vec<Retitle>) {
        let mut retitled = false;
        for Retitle {
            card,
            picked,
            title,
        } in titles
        {
            if self
                .card_state(card)
                .is_some_and(|state| state.title == picked)
            {
                retitled |= self.apply_reported_title(card, title);
            }
        }
        if retitled {
            self.persist();
        }
    }

    /// Starts or reuses the opening-name read for an eligible primary chat.
    pub(super) fn request_opening_name(&mut self, target: Target) -> Option<Task<Message>> {
        self.request_opening_name_at(target, Instant::now())
    }

    fn request_opening_name_at(&mut self, target: Target, now: Instant) -> Option<Task<Message>> {
        if self.workspace_write_held()
            || self
                .chat_ui
                .channel_names
                .get(&target)
                .is_none_or(|observation| observation.title.is_some())
            || !self.channel_lacks_name(target.card)
            // The history it would read is this computer's, not the
            // device's the conversation ran on.
            || self.card_elsewhere(target.card)
        {
            return None;
        }
        let runtime = self.chat_runtime_mut(target)?;
        let launch = &runtime.session.launch;
        let conversation = launch.session_id.clone()?;
        if launch.provider == Provider::Omp {
            return None;
        }
        let key = (target.card, conversation);
        let retry_delay = match self.chat_ui.opening_names.get(&key) {
            Some(ReadState::Settled(Some(title))) => {
                let title = title.clone();
                self.offer_opening_name(target, title);
                return None;
            }
            Some(ReadState::RetryAt { at, next_delay }) if *at <= now => *next_delay,
            Some(_) => return None,
            None => FIRST_RETRY_DELAY,
        };
        let launch = self.chat_runtime_mut(target)?.session.launch.clone();
        self.chat_ui
            .opening_names
            .insert(key.clone(), ReadState::Reading { retry_delay });
        tracing::debug!(card = %target.card, provider = ?launch.provider, "reading a chat's opening to name its channel");
        let (card, conversation) = key;
        Some(cosmic::task::future(async move {
            let read = match READS.acquire().await {
                Ok(_permit) => tokio::task::spawn_blocking(move || read(&launch))
                    .await
                    .map_err(|error| ReadFailure::Failed(error.to_string()))
                    .and_then(std::convert::identity),
                Err(error) => Err(ReadFailure::Failed(error.to_string())),
            };
            Message::ChatUi(Action::OpeningName(card, conversation, read))
        }))
    }

    /// A reply can name only the current runtime of the same conversation.
    fn opening_name_target(&self, card: CardId, conversation: &str) -> Option<Target> {
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
            _ => self.chat_ui.parked.get(&card).map(Box::as_ref),
        }?;
        (runtime.session.launch.session_id.as_deref() == Some(conversation))
            .then_some(runtime.target)
    }

    pub(super) fn opening_name_read(
        &mut self,
        card: CardId,
        conversation: String,
        result: Result<Option<String>, ReadFailure>,
    ) -> Task<Message> {
        let key = (card, conversation);
        let Some(state) = self.chat_ui.opening_names.get_mut(&key) else {
            return Task::none();
        };
        let ReadState::Reading { retry_delay } = *state else {
            return Task::none();
        };
        match result {
            Ok(title) => {
                tracing::debug!(%card, named = title.is_some(), "read a chat's opening");
                *state = ReadState::Settled(title.clone());
                if let Some(title) = title
                    && let Some(target) = self.opening_name_target(card, &key.1)
                {
                    self.offer_opening_name(target, title);
                }
                Task::none()
            }
            Err(ReadFailure::Unserved { message: error, .. } | ReadFailure::Failed(error)) => {
                tracing::debug!(%card, %error, "could not read a chat's opening");
                *state = ReadState::Settled(None);
                Task::none()
            }
            Err(ReadFailure::Disconnected { device, detail }) => {
                tracing::debug!(%card, %device, %detail, "lost the device while reading a chat's opening");
                let at = Instant::now() + retry_delay;
                *state = ReadState::RetryAt {
                    at,
                    next_delay: (retry_delay * 2).min(MAX_RETRY_DELAY),
                };
                cosmic::task::future(async move {
                    tokio::time::sleep_until(at.into()).await;
                    Message::ChatUi(Action::RetryOpeningName(card, key.1, at))
                })
            }
        }
    }

    pub(super) fn retry_opening_name(
        &mut self,
        card: CardId,
        conversation: String,
        due: Instant,
        now: Instant,
    ) -> Task<Message> {
        let key = (card, conversation);
        let Some(ReadState::RetryAt { at, .. }) = self.chat_ui.opening_names.get(&key) else {
            return Task::none();
        };
        if *at != due || now < due {
            return Task::none();
        }
        let Some(target) = self.opening_name_target(card, &key.1) else {
            return Task::none();
        };
        if self.workspace_write_held() {
            // Reconciliation will revisit this unnamed pane once writes resume.
            if let Some(observation) = self.chat_ui.channel_names.get_mut(&target) {
                observation.last_view = None;
            }
            return Task::none();
        }
        self.request_opening_name_at(target, now)
            .unwrap_or_else(Task::none)
    }

    /// Offers `title` as the name of the channel `target` is the primary chat
    /// of, unless the channel has a name or the chat has named it meanwhile.
    fn offer_opening_name(&mut self, target: Target, title: String) {
        if !self.channel_lacks_name(target.card) {
            return;
        }
        let Some(observation) = self.chat_ui.channel_names.get_mut(&target) else {
            return;
        };
        if observation.title.is_some() {
            return;
        }
        let source = crate::model::ChannelTitleSource::Prompt;
        observation.take_request(title.clone());
        self.publish_observed_channel_name(target, title, source);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    const ID: &str = "0199a2b4-5c6d-7e8f-9a0b-1c2d3e4f5a6b";

    fn launch(provider: Provider, home: &Path, cwd: &Path) -> chat::Launch {
        let recipe = crate::model::LaunchRecipe {
            program: provider.executable().into(),
            arguments: Vec::new(),
            working_directory: cwd.to_path_buf(),
            environment: [("HOME".into(), home.to_string_lossy().into_owned())].into(),
            unset_environment: Default::default(),
        };
        chat::Launch {
            provider,
            recipe,
            session_id: Some(ID.into()),
            draft_model: None,
        }
    }

    fn write(path: &Path, records: &[serde_json::Value]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = std::fs::File::create(path).unwrap();
        for record in records {
            writeln!(file, "{record}").unwrap();
        }
    }

    fn claude_user(cwd: &Path, content: serde_json::Value) -> serde_json::Value {
        json!({"type":"user","sessionId":ID,"cwd":cwd,"message":{"role":"user","content":content}})
    }

    fn claude_path(home: &Path, cwd: &Path) -> PathBuf {
        let folder: String = cwd
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        home.join(".claude/projects")
            .join(folder)
            .join(format!("{ID}.jsonl"))
    }

    /// The opening names the channel by the first prompt the reader wrote,
    /// past injected context and greetings, however long the history after.
    #[test]
    fn a_claude_opening_names_the_channel_by_its_first_task() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let cwd = directory.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd = cwd.canonicalize().unwrap();
        let mut records = vec![
            json!({"type":"file-history-snapshot","messageId":"m"}),
            claude_user(&cwd, json!("<system-reminder>ctx</system-reminder>")),
            claude_user(
                &cwd,
                json!("<command-name>/clear</command-name><command-args></command-args>"),
            ),
            claude_user(&cwd, json!("hi")),
            claude_user(
                &cwd,
                json!([{"type":"text","text":"Fix the token refresh race in the auth client"}]),
            ),
        ];
        records
            .extend((0..2_000).map(|turn| claude_user(&cwd, json!(format!("Later task {turn}")))));
        write(&claude_path(&home, &cwd), &records);
        assert_eq!(
            read(&launch(Provider::Claude, &home, &cwd))
                .unwrap()
                .as_deref(),
            Some("Fix the token refresh race in the auth client")
        );
    }

    /// Nothing names the channel from a missing, cut-off or linked transcript,
    /// one whose first prompt lies beyond the head, or a provider this cannot
    /// locate by conversation.
    #[test]
    fn an_unreadable_opening_names_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let cwd = directory.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd = cwd.canonicalize().unwrap();
        let claude = launch(Provider::Claude, &home, &cwd);
        assert_eq!(read(&claude).unwrap(), None, "missing");

        let path = claude_path(&home, &cwd);
        let whole = claude_user(&cwd, json!("Fix the token refresh race")).to_string();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &whole[..whole.len() / 2]).unwrap();
        assert_eq!(read(&claude).unwrap(), None, "truncated");

        let filler = json!({"type":"progress","data":"x".repeat(200_000)});
        let mut records =
            vec![filler; (cagents_conversation_history::HEAD_BYTES / 200_000 + 1) as usize];
        records.push(claude_user(&cwd, json!("Fix the token refresh race")));
        write(&path, &records);
        assert_eq!(read(&claude).unwrap(), None, "beyond the head");

        let elsewhere = directory.path().join("elsewhere.jsonl");
        write(
            &elsewhere,
            &[claude_user(&cwd, json!("Fix the token refresh race"))],
        );
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        assert_eq!(read(&claude).unwrap(), None, "linked");

        assert_eq!(read(&launch(Provider::Omp, &home, &cwd)).unwrap(), None);
        let mut unconfirmed = claude;
        unconfirmed.session_id = None;
        assert_eq!(read(&unconfirmed).unwrap(), None);
    }

    /// A Codex rollout is found by its thread and named by its first prompt,
    /// past the instructions Codex injects; a subagent's rollout names nothing.
    #[test]
    fn a_codex_opening_names_the_channel_by_its_first_task() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let cwd = directory.path().join("project");
        let path = home
            .join(".codex/sessions/2026/11/17")
            .join(format!("rollout-2026-11-17T10-00-00-{ID}.jsonl"));
        let meta = |source: serde_json::Value| json!({"type":"session_meta","payload":{"id":ID,"cwd":cwd,"source":source}});
        let prompt = |text: &str| json!({"type":"event_msg","payload":{"type":"user_message","message":text}});
        write(
            &path,
            &[
                meta(json!("cli")),
                prompt("<user_instructions>\nBe brief.\n</user_instructions>"),
                prompt("<environment_context>\n<cwd>/x</cwd>\n</environment_context>"),
                prompt("Add retries to the webhook sender"),
                prompt("And a test"),
            ],
        );
        let codex = launch(Provider::Codex, &home, &cwd);
        assert_eq!(
            read(&codex).unwrap().as_deref(),
            Some("Add retries to the webhook sender")
        );
        // Newer Codex versions report a prompt as a completed item.
        write(
            &path,
            &[
                meta(json!("cli")),
                json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"input_text","text":"Cache the pricing lookups"}]}}}),
            ],
        );
        assert_eq!(
            read(&codex).unwrap().as_deref(),
            Some("Cache the pricing lookups")
        );
        write(
            &path,
            &[
                meta(json!({"subagent":"review"})),
                prompt("Add retries to the webhook sender"),
            ],
        );
        assert_eq!(read(&codex).unwrap(), None);
    }

    /// An unnamed channel's opening is read once per pane and conversation,
    /// and its name is offered only while the channel still has none: a name
    /// the reader gave, or one the chat found meanwhile, stays.
    #[test]
    fn an_opening_names_an_unnamed_channel_once_and_never_over_another_name() {
        use crate::model::{ChannelId, ChannelTitleSource, ProjectChannel, ProjectId};
        use crate::workspace_model::{
            ModelEdit,
            views::{Pane, Scope, View},
        };
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card =
            super::super::tests::live_chat_for_provider(&mut app, Provider::Claude, Some(ID));
        let target = super::super::tests::chat_runtime(&app, card).target;
        app.chat_runtime_mut(target)
            .unwrap()
            .session
            .launch
            .session_id = Some(ID.into());
        let id = ChannelId::new();
        Arc::make_mut(&mut app.durable).channels = vec![ProjectChannel {
            id,
            project_id: ProjectId::new(),
            // A new channel, and one whose automatic name was cleared, are
            // both empty; a new one's source is manual.
            title: String::new(),
            title_source: ChannelTitleSource::Manual,
            ordinal: 0,
            shared: true,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        }];
        app.workspace_model.views = vec![View {
            scope: Scope::Channel(id),
            revision: 3,
            retired: Vec::new(),
            chat_pane_successions: Vec::new(),
            panes: vec![
                Pane::from_card(
                    app.card_state(card).unwrap(),
                    app.durable.card_scopes.get(&card).cloned(),
                )
                .unwrap(),
            ],
        }];
        let (tx, requests) = super::super::super::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = tx;
        let unnamed = || ChannelNameObservation {
            session: Some(ID.into()),
            ..Default::default()
        };
        let reads = |task: Option<Task<Message>>| task.is_some();

        // A window whose chat already named the channel reads nothing.
        app.chat_ui.channel_names.insert(
            target,
            ChannelNameObservation {
                title: Some(("Shown task".into(), ChannelTitleSource::Prompt)),
                ..unnamed()
            },
        );
        assert!(!reads(app.request_opening_name(target)));

        app.chat_ui.channel_names.insert(target, unnamed());
        assert!(reads(app.request_opening_name(target)));
        assert!(
            !reads(app.request_opening_name(target)),
            "the same conversation is read once"
        );
        let failed = app.update(Message::ChatUi(Action::OpeningName(
            card,
            ID.into(),
            Err(ReadFailure::Disconnected {
                device: "fixture-device".into(),
                detail: "connection closed".into(),
            }),
        )));
        assert!(cosmic::iced::runtime::task::into_stream(failed).is_some());
        let key = (card, ID.to_owned());
        let ReadState::RetryAt { at, next_delay } = app.chat_ui.opening_names[&key] else {
            panic!("a disconnected Device must leave the opening eligible for another read");
        };
        assert_eq!(next_delay, FIRST_RETRY_DELAY * 2);
        assert!(!reads(
            app.request_opening_name_at(target, at - Duration::from_millis(1))
        ));
        app.set_workspace_reopening(Some(
            crate::app::shared_views::WorkspaceReopening::Unverified,
        ));
        let held = app.retry_opening_name(card, ID.into(), at, at);
        assert!(cosmic::iced::runtime::task::into_stream(held).is_none());
        app.set_workspace_reopening(None);
        let retry = app.retry_opening_name(card, ID.into(), at, at);
        assert!(cosmic::iced::runtime::task::into_stream(retry).is_some());
        let duplicate = app.retry_opening_name(card, ID.into(), at, at);
        assert!(cosmic::iced::runtime::task::into_stream(duplicate).is_none());

        // An opening with no task in it leaves the channel as it was, and is
        // not read again.
        drop(app.update(Message::ChatUi(Action::OpeningName(
            card,
            ID.into(),
            Ok(None),
        ))));
        assert_eq!(app.durable.channels[0].title, "");
        assert!(!reads(app.request_opening_name(target)));
        app.chat_ui.opening_names.remove(&key);
        assert!(reads(app.request_opening_name(target)));
        let refused = app.opening_name_read(
            card,
            ID.into(),
            Err(ReadFailure::Failed(
                "the device does not support this read".into(),
            )),
        );
        assert!(cosmic::iced::runtime::task::into_stream(refused).is_none());
        assert!(matches!(
            app.chat_ui.opening_names[&key],
            ReadState::Settled(None)
        ));
        assert!(!reads(app.request_opening_name(target)));
        // A read for a conversation the pane no longer shows names nothing.
        drop(app.opening_name_read(card, "another".into(), Ok(Some("Stale task".into()))));
        assert_eq!(app.durable.channels[0].title, "");

        app.chat_ui.opening_names.clear();
        app.chat_ui.channel_names.insert(target, unnamed());
        app.set_workspace_reopening(Some(
            crate::app::shared_views::WorkspaceReopening::Unverified,
        ));
        assert!(!reads(app.request_opening_name(target)));
        assert!(
            cosmic::iced::runtime::task::into_stream(app.refresh_channel_title_suggestions())
                .is_none()
        );
        assert!(app.chat_ui.channel_names[&target].last_view.is_none());

        // The same view revision is eligible once the workspace is writable.
        app.set_workspace_reopening(None);
        assert!(
            cosmic::iced::runtime::task::into_stream(app.refresh_channel_title_suggestions())
                .is_some()
        );
        assert!(
            app.chat_ui
                .opening_names
                .contains_key(&(card, ID.to_owned()))
        );

        // A read that answers during another hold keeps its observation.
        app.set_workspace_reopening(Some(
            crate::app::shared_views::WorkspaceReopening::Unverified,
        ));
        drop(app.opening_name_read(
            card,
            ID.into(),
            Ok(Some("Fix the token refresh race".into())),
        ));
        assert!(app.chat_ui.channel_names[&target].pending);
        assert!(app.durable.channels[0].title.is_empty());
        assert!(requests.try_recv().is_err());
        app.set_workspace_reopening(None);
        drop(app.refresh_channel_title_suggestions());
        let named = |app: &Cagents| {
            (
                app.durable.channels[0].title.clone(),
                app.durable.channels[0].title_source,
            )
        };
        let found = (
            "Fix the token refresh race".to_owned(),
            ChannelTitleSource::Prompt,
        );
        assert_eq!(named(&app), found);
        let suggested =
            |requests: &super::super::super::workspace_model_sync::TestModelRequests| {
                std::iter::from_fn(|| requests.try_recv().ok()).any(|edit| matches!(
                edit,
                ModelEdit::SuggestConversationTitle { id: channel, card: pane, expected_revision: 3, title, source: ChannelTitleSource::Prompt }
                    if channel == id && pane == card && title == "Fix the token refresh race"
            ))
            };
        assert!(suggested(&requests));

        // The pane attaching again, as after a reconnect, offers what the
        // read found without reading again.
        let channel = &mut Arc::make_mut(&mut app.durable).channels[0];
        channel.title = String::new();
        app.chat_ui.channel_names.insert(target, unnamed());
        assert!(!reads(app.request_opening_name(target)));
        assert_eq!(named(&app), found);
        assert!(suggested(&requests));

        // So does a new view of the channel, as when the pane becomes its
        // primary chat.
        Arc::make_mut(&mut app.durable).channels[0].title = String::new();
        app.chat_ui.channel_names.insert(
            target,
            ChannelNameObservation {
                last_view: Some((id, 3)),
                ..unnamed()
            },
        );
        app.workspace_model.views[0].revision = 4;
        assert!(
            cosmic::iced::runtime::task::into_stream(app.refresh_channel_title_suggestions())
                .is_none()
        );
        assert_eq!(named(&app), found);
        assert!(
            std::iter::from_fn(|| requests.try_recv().ok()).any(|edit| matches!(
                edit,
                ModelEdit::SuggestConversationTitle {
                    expected_revision: 4,
                    ..
                }
            ))
        );

        // A name the reader gave while the read ran is never replaced.
        Arc::make_mut(&mut app.durable).channels[0].title.clear();
        app.chat_ui.opening_names.clear();
        app.chat_ui.channel_names.insert(target, unnamed());
        assert!(reads(app.request_opening_name(target)));
        let channel = &mut Arc::make_mut(&mut app.durable).channels[0];
        channel.title = "Auth work".into();
        channel.title_source = ChannelTitleSource::Manual;
        app.chat_ui.channel_names.insert(target, unnamed());
        drop(app.opening_name_read(
            card,
            ID.into(),
            Ok(Some("Fix the token refresh race".into())),
        ));
        assert_eq!(app.durable.channels[0].title, "Auth work");
        assert!(app.chat_ui.channel_names[&target].title.is_none());
        app.chat_ui.opening_names.clear();
        assert!(!reads(app.request_opening_name(target)));
    }
}
