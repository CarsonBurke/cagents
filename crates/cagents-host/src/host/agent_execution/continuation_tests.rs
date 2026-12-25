//! What a limited conversation does next, and what stops it.
use super::{
    super::{
        account_selection::tests::Accounts,
        mailbox::Courier,
        process,
        tests::{
            fixture, fixture_after_a_reboot, install_console, isolated, isolated_retained,
            isolated_with_console_cli, settled as run_ended, when_reopening,
        },
    },
    *,
};
use crate::{
    account::{UsageStatus, routing::AUTOMATIC_MARKER},
    agent::standing::Standing,
    agent_execution::{
        Accepted, Authority, Control, Destination, Operation, Reply, Run, Start, State as RunState,
        Submit,
        mailbox::{Handed, Handoff, Outgoing, To},
    },
    host::{
        chat::{
            REACHED, Reached,
            background_close::{Journal, WriteRetry},
        },
        client::process_request,
        model::AutomationWait,
    },
    model::{AgentId, LaunchRecipe},
    terminal_ipc::{
        ChatCloseOutcome, ClientRequest,
        named::{LimitWaitChange, LimitWaitState, LimitWaits},
    },
    test_timing::eventually,
    update::in_flight::ResumePoint,
};
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

const WINDOW: u64 = 1;
/// A command that ran, and its result, as Claude keeps them.
const TOOL_RAN: &str = concat!(
    r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"make release"}}]}}"#,
    "\n",
    r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"released"}]}}"#,
    "\n",
);

/// A conversation a window shows, on the reader's default account, which a
/// provider that refuses `USAGE_LIMIT` as used up runs.
struct Limited {
    host: SharedHost,
    root: PathBuf,
    accounts: Accounts,
    chat: chat::Session,
    /// The ID its provider was given for the conversation.
    conversation: OnceLock<String>,
    /// Dropped first, so no move outlives its host.
    courier: Option<Courier>,
}

/// Whether a limit stopped the turn. The failure is on record before the turn
/// has ended, and until then no limit stops the conversation. One with a
/// subagent at work has no end until that is done.
fn ran_out(handle: &runtime::Handle) -> bool {
    handle
        .failure()
        .is_some_and(|failure| failure.contains("limit"))
        && !handle.turn_accepted()
        && (handle.finished_at().is_some() || !handle.background_subagents().is_empty())
}

/// Whether this computer has no network, for a test in a process of its own.
fn set_offline(offline: bool) {
    network::OFFLINE.store(offline, std::sync::atomic::Ordering::Relaxed);
}

/// Has the process of a conversation end while it is idle, as one does that
/// nobody used for a while.
fn pause(handle: &runtime::Handle) {
    eventually("its process ending while idle", || {
        let _ = handle.try_retire_idle_provider(
            handle.resident_generation(),
            crate::daemon::owned_children::DetachedWork::Spare,
        );
        handle.provider_parked()
    });
}

impl Drop for Limited {
    fn drop(&mut self) {
        self.courier = None;
        let _ = crate::host::finish_chat_shutdown(&self.host);
    }
}

impl Limited {
    /// Both accounts have a name, and only the second has room.
    fn new() -> Self {
        Self::held("1", |_, _| {})
    }

    /// A daemon with those accounts, and what a new agent there is asked.
    fn installation() -> (SharedHost, Submit, PathBuf, Accounts) {
        let (host, request, path) = fixture();
        let root = path.parent().unwrap().to_owned();
        std::fs::write(root.join("capture-user-frames"), "").unwrap();
        let accounts = Accounts::of(Provider::Claude);
        accounts.edit(|registry| {
            registry.set_label(&accounts.default, Some("Personal".into()));
            registry.set_label(&accounts.other, Some("Work".into()));
        });
        accounts.keep(&accounts.default, UsageStatus::Limited, 1.0);
        accounts.keep(&accounts.other, UsageStatus::Ok, 0.1);
        host.lock().unwrap().register_client(WINDOW);
        (host, request, root, accounts)
    }

    fn held(marker: &str, prepare: impl FnOnce(&Accounts, &Path)) -> Self {
        let (host, _, root, accounts) = Self::installation();
        prepare(&accounts, &root);
        let mut recipe = LaunchRecipe {
            program: root.join("bin/claude").to_str().unwrap().into(),
            arguments: Vec::new(),
            working_directory: root.join("project").canonicalize().unwrap(),
            environment: [
                ("HOME", std::env::var("HOME").unwrap()),
                ("PATH", std::env::var("PATH").unwrap()),
                (AUTOMATIC_MARKER, marker.into()),
            ]
            .map(|(name, value)| (name.to_owned(), value))
            .into(),
            unset_environment: Default::default(),
        };
        accounts.default.bind_launch(&mut recipe).unwrap();
        let started = process_request(
            &host,
            WINDOW,
            ClientRequest::ChatStart {
                session: chat::Session {
                    id: TerminalId::new(),
                    owned_codex_listener: None,
                    native_continuity: Default::default(),
                    proof: None,
                    terminal: None,
                    launch: chat::Launch {
                        provider: Provider::Claude,
                        session_id: None,
                        recipe,
                        draft_model: None,
                    },
                },
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )
        .unwrap();
        let (ServerResponse::ChatAttached { session: chat, .. }, _, _) = started else {
            panic!("the conversation did not start");
        };
        let courier = Some(Courier::start(&host).unwrap());
        Self {
            host,
            root,
            accounts,
            chat,
            conversation: OnceLock::new(),
            courier,
        }
    }

    fn command(&self, chat: TerminalId, command: Command) {
        process_request(
            &self.host,
            WINDOW,
            ClientRequest::ChatCommand {
                chat_id: chat,
                command,
            },
        )
        .unwrap();
    }

    fn prompt(&self, chat: TerminalId, text: &str) {
        self.command(
            chat,
            Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            },
        );
    }

    /// The conversation's turn ends as its account runs out, with its history
    /// where Claude keeps it. A command had run by then.
    fn run_out(&self) {
        self.run_out_with("USAGE_LIMIT");
    }

    fn run_out_with(&self, prompt: &str) {
        // Before the turn, so the move that follows it finds the history.
        let handle = self.handle(self.chat.id);
        eventually("the provider becoming ready", || handle.is_ready());
        let history = self.history(&self.accounts.default);
        std::fs::create_dir_all(history.parent().unwrap()).unwrap();
        std::fs::write(history, TOOL_RAN).unwrap();
        self.prompt(self.chat.id, prompt);
        eventually("the account running out", || ran_out(&handle));
    }

    /// The conversation's transcript under `account`.
    fn history(&self, account: &Account) -> PathBuf {
        // It confirms that only with its first turn, which comes too late for
        // a move that follows the turn.
        let conversation = self.conversation.get_or_init(|| {
            let arguments = std::fs::read_to_string(self.root.join("claude-arguments")).unwrap();
            arguments
                .lines()
                .find_map(|argument| argument.strip_prefix("--session-id="))
                .expect("a new conversation is given its ID")
                .to_owned()
        });
        let project: String = self
            .chat
            .launch
            .recipe
            .working_directory
            .to_str()
            .unwrap()
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character
                } else {
                    '-'
                }
            })
            .collect();
        account
            .resolved_home()
            .unwrap()
            .join("projects")
            .join(project)
            .join(format!("{conversation}.jsonl"))
    }

    fn handle(&self, chat: TerminalId) -> runtime::Handle {
        self.host.chat_presentation().handle(chat).unwrap()
    }

    /// Every prompt a provider was given, as it was given it.
    fn prompts(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.join("user-frames"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The conversations running, and the home each runs under.
    fn running(&self) -> Vec<(TerminalId, String)> {
        let state = self.host.lock().unwrap();
        state
            .chats
            .iter()
            .filter(|(_, record)| !record.handle().is_completed())
            .map(|(id, record)| {
                let recipe = record.current_session().launch.recipe;
                (*id, recipe.environment["CLAUDE_CONFIG_DIR"].clone())
            })
            .collect()
    }

    fn scan(&self) {
        self.courier.as_ref().unwrap().wake_and_wait_for_scan();
    }

    fn continuations(&self) -> mailbox::Handle {
        self.host.services().mailbox().unwrap()
    }

    /// Waits until the conversation has moved, until its move failed, or
    /// until it was found to wait for an account.
    fn settled(&self) {
        let courier = self.continuations();
        eventually("the move ending", || {
            self.scan();
            // A run is held before the turn that ran out settles, and until
            // then a pass finds no stop to follow.
            let waits = with_registry(&self.host, |registry| registry.limit_waits()).unwrap();
            if held_runs(&self.host)
                .unwrap()
                .values()
                .any(|held| !waits.iter().any(|wait| wait.run == Some(held.run)))
            {
                return false;
            }
            {
                let state = courier.continuations().state();
                if state.moving.is_some()
                    || state.stops.values().any(|stop| stop.next != Next::Settled)
                {
                    return false;
                }
            }
            self.wait()
                .is_none_or(|wait| wait.waits_for.is_some() || wait.phase != WaitPhase::Waiting)
        });
    }

    fn wait(&self) -> Option<LimitWait> {
        with_registry(&self.host, |registry| registry.limit_waits())
            .unwrap()
            .pop()
    }

    /// Changes what is saved of the wait, as time or another daemon did.
    fn change_wait(&self, change: impl FnOnce(&mut LimitWait)) {
        let changed = with_registry(&self.host, |registry| {
            let mut wait = registry.limit_waits()?.pop().ok_or("nothing waits")?;
            change(&mut wait);
            registry.change_limit_wait(&mut wait)
        });
        assert_eq!(changed, Ok(true));
    }

    /// The usage it waits for is back since `ago`.
    fn reset_passed(&self, ago: Duration) {
        self.change_wait(|wait| {
            wait.waits_for.as_mut().unwrap().until_ms = Some(now() - ago.as_millis() as u64);
        });
    }

    /// What a window shows of the wait, once it made `change`.
    fn plan(&self, change: Option<LimitWaitChange>) -> Option<LimitWaitState> {
        let request = LimitWaits {
            chats: vec![self.chat.id],
            change,
        };
        let mut waits = plan(&self.host, &request).unwrap().waits;
        waits.pop().map(|wait| wait.state)
    }

    /// The conversation waits for its own account, which someone chose.
    fn waiting() -> Self {
        let chat = Self::held("0", |_, _| {});
        chat.run_out();
        chat.settled();
        assert_eq!(chat.plan(None), Some(LimitWaitState::Waiting));
        chat
    }

    /// A Codex conversation that its account's limit stopped, saved where one
    /// file has all of it. No process has it any more, so a look at it needs
    /// no provider unless it is to go on. Returned with its rollout, before
    /// anything follows it.
    fn stopped_codex() -> (Self, PathBuf) {
        let (host, _, path) = fixture();
        let root = path.parent().unwrap().to_owned();
        let accounts = Accounts::of(Provider::Codex);
        accounts.keep(&accounts.default, UsageStatus::Limited, 1.0);
        accounts.keep(&accounts.other, UsageStatus::Ok, 0.1);
        let conversation = uuid::Uuid::new_v4().to_string();
        let rollout = accounts
            .default
            .resolved_home()
            .unwrap()
            .join("sessions/2026/12/20")
            .join(format!("rollout-2026-12-20T10-00-00-{conversation}.jsonl"));
        std::fs::create_dir_all(rollout.parent().unwrap()).unwrap();
        let meta = serde_json::json!({
            "type": "session_meta",
            "payload": {"id": conversation, "history_mode": "paginated"},
        });
        std::fs::write(&rollout, format!("{meta}\n")).unwrap();
        let mut recipe = LaunchRecipe {
            program: root.join("bin/codex").to_str().unwrap().into(),
            arguments: Vec::new(),
            working_directory: root.join("project").canonicalize().unwrap(),
            environment: [
                ("HOME", std::env::var("HOME").unwrap()),
                (AUTOMATIC_MARKER, "1".into()),
            ]
            .map(|(name, value)| (name.to_owned(), value))
            .into(),
            unset_environment: Default::default(),
        };
        accounts.default.bind_launch(&mut recipe).unwrap();
        let chat = Self {
            host,
            root,
            accounts,
            chat: chat::Session {
                id: TerminalId::new(),
                owned_codex_listener: None,
                native_continuity: Default::default(),
                proof: None,
                terminal: None,
                launch: chat::Launch {
                    provider: Provider::Codex,
                    session_id: Some(conversation),
                    recipe,
                    draft_model: None,
                },
            },
            conversation: OnceLock::new(),
            courier: None,
        };
        chat.save_pane(chat.chat.clone());
        let wait = LimitWait::new(
            lineage_of(&chat.host, chat.chat.id).unwrap(),
            chat.chat.clone(),
            Some(chat.accounts.default.id()),
            now(),
            None,
            Kept::default(),
            None,
        );
        with_registry(&chat.host, |registry| registry.follow_limit_stop(wait)).unwrap();
        (chat, rollout)
    }

    /// Its history can't go to the other account, so it waits for its own
    /// alone, and no attempt counts as failed.
    fn assert_waits_for_its_own(&self) {
        eventually("the look ending", || {
            !self.continuations().continuations().moving()
        });
        let waits = self.wait().unwrap().waits_for.unwrap();
        assert!(waits.own, "{waits:?}");
        assert_eq!(waits.account, Some(self.accounts.default.id()));
        assert_eq!(waits.closed, [self.accounts.other.id()]);
        assert!(waits.until_ms.is_some_and(|until| until > now()));
        let courier = self.continuations();
        let state = courier.continuations().state();
        let followed = state.waits.values().next().unwrap();
        assert_eq!(followed.failures(), 0);
        assert!(followed.failed.is_empty());
    }

    /// Its own account is read again, and has room before the reset it gave.
    fn account_is_back(&self) {
        self.accounts.reported(
            &self.accounts.default,
            UsageStatus::Ok,
            0.05,
            0.0,
            now() + 1,
        );
        self.look_now();
    }

    /// Forgets what was read of the accounts, but for that the default one is
    /// back at `back` and the other had room nine hours ago.
    fn read_long_ago(&self, back: u64) {
        let dirs = crate::instance::project_dirs().unwrap();
        std::fs::remove_file(dirs.cache_dir().join("account-usage.json")).unwrap();
        let Accounts { default, other, .. } = &self.accounts;
        let hour = 3_600_000;
        let day_before = back - 24 * hour;
        self.accounts
            .reported(default, UsageStatus::Limited, 1.0, 0.0, day_before);
        self.accounts
            .reported(other, UsageStatus::Ok, 0.05, 0.0, now() - 9 * hour);
    }

    /// Has the wait looked at as things are now. An attempt and a pass begun
    /// before they changed end first, or they would put the next look off
    /// again.
    fn look_now(&self) {
        eventually("the attempt under way ending", || {
            !self.continuations().continuations().moving()
        });
        self.scan();
        self.continuations().continuations().look_now();
    }

    /// Nothing is looked at while another conversation moves, which one does
    /// from here on. No look has found this one where it is now.
    fn hold_unseen(&self) {
        let courier = self.continuations();
        let mut state = courier.continuations().state();
        state.moving = Some(moving_to(TerminalId::new()));
        for followed in state.waits.values_mut() {
            followed.unseen();
        }
    }

    /// Waits until an attempt at it has failed, and will be made again.
    fn failed_once(&self) {
        self.failed_times(1);
    }

    /// As [`Self::failed_once`], after as many attempts in a row.
    fn failed_times(&self, times: u8) {
        let courier = self.continuations();
        eventually("an attempt failing", || {
            self.scan();
            let state = courier.continuations().state();
            state.moving.is_none() && state.waits.values().any(|wait| wait.failures() == times)
        });
    }

    /// How often a provider was started under `account`.
    fn starts(&self, account: &Account) -> usize {
        let home = account.resolved_home().unwrap();
        std::fs::read_to_string(self.root.join("spawn-accounts"))
            .unwrap_or_default()
            .lines()
            .filter(|started| Path::new(started) == home)
            .count()
    }

    /// Runs out with the stopped message in its history, as Claude has it. A
    /// process opened after a failed move is found at the stop by that.
    fn run_out_with_history(&self) {
        self.hold(true);
        self.run_out();
        self.keep_history(&[]);
        self.hold(false);
    }

    /// The stop is followed, and longer ago than one is acted on unannounced.
    fn stopped_long_ago(&self) {
        eventually("the stop being followed", || {
            self.scan();
            self.wait().is_some()
        });
        self.scan();
        self.change_wait(|wait| wait.stopped_ms -= 2 * RECENT.as_millis() as u64);
    }

    /// Fails as often as it is tried, and is then left as it is.
    fn fails_for_good(&self) {
        self.failed_once();
        let courier = self.continuations();
        for followed in courier.continuations().state().waits.values_mut() {
            followed.nearly_given_up();
        }
        self.look_now();
        eventually("the wait ending", || {
            self.scan();
            self.wait().is_none()
        });
        self.settled();
    }

    /// It is asked to go on once, under the account it has.
    fn assert_goes_on_where_it_is(&self) {
        eventually("the conversation being asked to go on", || {
            self.scan();
            self.prompts().len() == 2
        });
        assert!(self.prompts()[1].contains(chat::CONTINUE_PAST_LIMIT));
        eventually("the wait ending", || {
            self.scan();
            self.wait().is_none()
        });
        let running = self.running();
        let [(chat, home)] = running.as_slice() else {
            panic!("one process runs the conversation: {running:?}");
        };
        let own = self.accounts.default.resolved_home().unwrap();
        assert_eq!(home, own.to_str().unwrap());
        let handle = self.handle(*chat);
        eventually("the work ending", || handle.is_idle());
        self.look_now();
        for _ in 0..3 {
            self.scan();
        }
        assert_eq!(self.prompts().len(), 2, "it is asked once");
    }

    /// The person has the default account's entry archived as a duplicate of
    /// the other one, which has the same login.
    fn archive_duplicate(&self) {
        let Accounts { default, other, .. } = &self.accounts;
        let key = |account: &Account| account.registry_key().unwrap();
        self.accounts.edit(|registry| {
            let login = registry.find(key(other)).unwrap().identity();
            assert!(registry.adopt_identity(key(default), &login));
            assert!(registry.archive_duplicate(key(default), other));
        });
    }

    /// Several looks at it later, the conversation was asked nothing.
    fn assert_rests(&self) {
        for _ in 0..3 {
            self.look_now();
            self.scan();
        }
        eventually("the look ending", || {
            !self.continuations().continuations().moving()
        });
        assert_eq!(self.prompts().len(), 1);
    }

    /// Its pane is saved, as the window that shows it does.
    fn save_pane(&self, session: chat::Session) {
        use crate::workspace_model::{
            ModelEdit,
            views::{Pane, Scope},
        };
        with_registry(&self.host, |registry| {
            registry
                .apply(&ModelEdit::SeedView {
                    scope: Scope::Worktree {
                        repository: self.root.join("project"),
                        path: self.root.join("project"),
                    },
                    closed: Vec::new(),
                    panes: vec![Pane {
                        id: crate::model::CardId::new(),
                        title: "Limited".into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 1.0,
                        kind: crate::model::CardKind::Chat(session),
                        scope: None,
                    }],
                })
                .map(drop)
                .map_err(|error| error.to_string())
        })
        .unwrap();
    }

    /// What Claude keeps of the message the limit stopped, and of `later`.
    fn keep_history(&self, later: &[&str]) {
        let frame: serde_json::Value = serde_json::from_str(&self.prompts()[0]).unwrap();
        let first = (frame["uuid"].as_str().unwrap().to_owned(), "USAGE_LIMIT");
        let later = later
            .iter()
            .map(|text| (uuid::Uuid::new_v4().to_string(), *text));
        let path = self.history(&self.accounts.default);
        let conversation = path.file_stem().unwrap().to_str().unwrap().to_owned();
        let rows: String = std::iter::once(first)
            .chain(later)
            .map(|(uuid, text)| {
                let row = serde_json::json!({
                    "type": "user", "sessionId": conversation, "uuid": uuid, "parentUuid": null,
                    "timestamp": "2026-11-01T00:00:00.000Z",
                    "message": {"role": "user", "content": text},
                });
                format!("{row}\n")
            })
            .collect();
        std::fs::write(path, rows).unwrap();
    }

    /// The daemon ends, and the next one starts after the computer has.
    fn reboot(&mut self) {
        self.courier = None;
        crate::host::finish_chat_shutdown(&self.host).unwrap();
        let (next, _, path) = fixture_after_a_reboot();
        crate::host::model::Registry::at(&path)
            .unwrap()
            .interrupt_unproven_agent_runs(now())
            .unwrap();
        next.lock().unwrap().register_client(WINDOW);
        self.host = next;
        self.courier = Some(Courier::start(&self.host).unwrap());
    }

    /// Waits for its own account over a restart of the computer. `later` is
    /// what someone sent the conversation from elsewhere before the reset.
    fn waiting_over_a_reboot(later: &[&str]) -> Self {
        Self::waiting().over_a_reboot(later)
    }

    fn over_a_reboot(mut self, later: &[&str]) -> Self {
        let waited = self.wait().unwrap();
        assert!(waited.point.is_some());
        self.save_pane(waited.session.clone());
        self.keep_history(later);
        self.reboot();
        self.scan();
        assert!(self.running().is_empty(), "nothing starts before the reset");
        assert_eq!(self.wait().map(|wait| wait.session), Some(waited.session));
        self
    }

    /// The person opens the conversation again. Its new process knows of no
    /// limit.
    fn open_again(&self) {
        let session = self.wait().unwrap().session;
        let opened = resume::reopen(&self.host, &session, resume::Basis::Prompt)
            .unwrap()
            .session
            .id;
        assert_eq!(opened, self.chat.id, "a direct process keeps its ID");
        let handle = self.handle(opened);
        eventually("it taking a prompt", || handle.takes_courier());
        assert_eq!(handle.failure(), None);
    }

    /// Another session's message for the conversation.
    fn mail(&self) -> crate::agent_execution::mailbox::Message {
        let sent = super::super::process(
            &self.host,
            Authority::default(),
            Operation::SendMessage(Outgoing {
                to: To::Session(self.chat.id.to_string()),
                body: "from another session".into(),
                wait_ms: None,
            }),
        );
        let Reply::Sent(mail) = sent.unwrap() else {
            panic!("sent receipt");
        };
        mail.message
    }

    /// How a listing shows the conversation.
    fn listed(&self) -> crate::agent_execution::directory::Member {
        let listing = super::super::directory::sessions(
            &self.host,
            &Authority::default(),
            crate::agent_execution::directory::Scope::All,
        );
        let mut members = listing.unwrap().sessions.into_iter();
        members
            .find(|member| member.session.id == self.chat.id)
            .expect("the conversation is listed")
    }

    fn standing(&self) -> Standing {
        let mut standings = super::super::standings(&self.host).into_iter();
        let (_, standing) = standings
            .find(|(chat, _)| *chat == self.chat.id)
            .expect("the conversation is hosted");
        standing
    }

    fn is_pending(&self, mail: &crate::agent_execution::mailbox::Message) -> bool {
        use crate::agent_execution::mailbox::State;
        let stored = with_registry(&self.host, |registry| registry.message(mail.id));
        stored.unwrap().unwrap().state == State::Pending
    }

    /// The message begins a turn, now that nothing goes before it.
    fn assert_given(&self, mail: &crate::agent_execution::mailbox::Message) {
        eventually("the message being given", || {
            self.scan();
            !self.is_pending(mail) && self.prompts().len() == 2
        });
        assert!(self.prompts()[1].contains(&mail.body));
    }

    /// A window opened it again after a restart of the computer and asked it
    /// nothing, and it was paused.
    fn pause_reopened(&self) {
        let session = self.wait().unwrap().session;
        let opened = resume::reopen(&self.host, &session, resume::Basis::Prompt)
            .unwrap()
            .session
            .id;
        let handle = self.handle(opened);
        eventually("the provider becoming ready", || handle.is_ready());
        pause(&handle);
    }

    /// The person removes the account it has.
    fn remove_account(&self) {
        let key = self.accounts.default.registry_key().unwrap();
        self.accounts
            .edit(|registry| registry.record_sign_out_pending(key));
    }

    /// Several looks later, the conversation is where it was and has been
    /// asked nothing more than `prompts`.
    fn assert_stays(&self, prompts: usize) {
        for _ in 0..3 {
            self.scan();
        }
        assert!(!self.continuations().continuations().moving());
        let home = self.accounts.default.resolved_home().unwrap();
        assert_eq!(
            self.running(),
            [(self.chat.id, home.to_str().unwrap().to_owned())]
        );
        assert_eq!(self.prompts().len(), prompts);
    }

    fn assert_moved(&self) -> TerminalId {
        self.settled();
        let home = self.accounts.other.resolved_home().unwrap();
        let running = self.running();
        let [(successor, at)] = running.as_slice() else {
            panic!("one process runs the conversation: {running:?}");
        };
        assert_ne!(*successor, self.chat.id);
        assert_eq!(at, home.to_str().unwrap());
        *successor
    }

    /// Holds the move back while a test arranges the rest, and then lets it
    /// go on at once.
    fn hold(&self, held: bool) {
        self.keep_here(held);
        self.window_holds(held);
    }

    fn keep_here(&self, kept: bool) {
        let courier = self.continuations();
        courier.continuations().state().kept = kept.then_some(self.chat.id);
    }

    /// A window has a follow-up the person wrote, or has none any more.
    fn window_holds(&self, held: bool) {
        self.window_holds_for(self.chat.id, held);
    }

    fn window_holds_for(&self, chat_id: TerminalId, held: bool) {
        process_request(
            &self.host,
            WINDOW,
            ClientRequest::ChatHoldsFollowups { chat_id, held },
        )
        .unwrap();
    }

    /// The conversation waits for its own account, and a window holds what the
    /// person lined up before that ran out.
    fn waiting_behind_a_follow_up() -> Self {
        let chat = Self::held("0", |_, _| {});
        chat.window_holds(true);
        chat.run_out();
        chat.settled();
        assert_eq!(chat.plan(None), Some(LimitWaitState::Waiting));
        chat
    }

    /// The conversation waits for either account, so the daemon chooses between
    /// them once it is to start. A window may hold what the person `lined_up`
    /// before the limit.
    fn waiting_for_either(lined_up: bool) -> Self {
        let chat = Self::held("1", |accounts, _| {
            accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
        });
        if lined_up {
            chat.window_holds(true);
        }
        chat.run_out();
        chat.settled();
        assert_eq!(chat.plan(None), Some(LimitWaitState::Waiting));
        chat
    }

    /// The conversation moved with what a window held, was asked nothing, and
    /// still waits to be asked.
    fn moved_with_a_follow_up() -> (Self, TerminalId) {
        let chat = Self::new();
        chat.window_holds(true);
        chat.run_out();
        let successor = chat.assert_moved();
        chat.assert_rests();
        assert_eq!(
            chat.wait().map(|wait| (wait.phase, wait.session.id)),
            Some((WaitPhase::Waiting, successor))
        );
        (chat, successor)
    }

    /// Ends the hold where the window's own request would wait for admission.
    fn release_while_nothing_is_admitted(&self) -> mailbox::Handle {
        self.keep_here(false);
        self.host
            .held_followups()
            .set_held(self.chat.id, WINDOW, false);
        let courier = self.continuations();
        courier.wake();
        courier
    }

    /// The conversation as `chat` runs it, as a window that shows it knows it.
    fn session(&self, chat: TerminalId) -> chat::Session {
        self.host.lock().unwrap().chats[&chat].current_session()
    }

    /// The person sends a message on an account with room, which moves the
    /// conversation there first.
    fn switch(&self) -> Result<TerminalId, ProtocolError> {
        self.switch_to(self.chat.id, &self.accounts.other)
    }

    /// Asks again as the window does while a turn's last reports, which can
    /// follow its end, put the state it asked from out of date.
    fn switch_to(&self, chat: TerminalId, account: &Account) -> Result<TerminalId, ProtocolError> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.ask_to_switch(chat, account) {
                Err(refused)
                    if refused.message == crate::chat::failure::ACCOUNT_SWITCH_OUTDATED
                        && Instant::now() < deadline => {}
                answered => return answered,
            }
        }
    }

    fn ask_to_switch(
        &self,
        chat: TerminalId,
        account: &Account,
    ) -> Result<TerminalId, ProtocolError> {
        let source = self.session(chat);
        let generation = self.handle(chat).snapshot(None).unwrap().generation;
        let mut replacement = source.account_successor();
        account.bind_launch(&mut replacement.launch.recipe).unwrap();
        let request = ClientRequest::ChatRecoverAccount {
            source,
            replacement,
            idle_generation: Some(generation),
            execution_environment: Default::default(),
        };
        process_request(&self.host, WINDOW, request).map(|(response, _, _)| match response {
            ServerResponse::ChatAttached { session, .. } => session.id,
            _ => panic!("the conversation was not opened on the other account"),
        })
    }

    /// Keeps receipts of closed panes, as a serving daemon does.
    fn keep_receipts(&self) -> (Arc<Journal>, WriteRetry) {
        let gate = Arc::clone(&self.host.lock().unwrap().control_gate);
        let (journal, retry) = Journal::start(self.root.join("receipts"), gate);
        self.host
            .services()
            .set_background_chat_closes(Some(Arc::clone(&journal)));
        (journal, retry)
    }

    /// The person closes the pane that shows `session`.
    fn close_pane(&self, session: chat::Session) -> uuid::Uuid {
        let receipt = uuid::Uuid::new_v4();
        process_request(
            &self.host,
            WINDOW,
            ClientRequest::BeginChatClose { receipt, session },
        )
        .unwrap();
        receipt
    }

    /// A conversation on its way, whose original has ended and whose next
    /// process does not open it until [`Self::arrive`].
    fn between_processes() -> Self {
        let chat = Self::held("1", |accounts, _| {
            let home = accounts.other.resolved_home().unwrap();
            std::fs::write(home.join("hold-initialize"), "").unwrap();
        });
        chat.run_out();
        let original = chat.handle(chat.chat.id);
        eventually("the original ending", || {
            chat.scan_unless_moving();
            original.is_completed()
        });
        chat
    }

    fn arrive(&self) {
        std::fs::write(self.root.join("initialize-release"), "").unwrap();
    }

    /// The conversation moved to the second account, which ran out as well.
    fn waiting_on_the_second() -> (Self, TerminalId) {
        let chat = Self::new();
        chat.run_out();
        let successor = chat.assert_moved();
        eventually("the conversation being asked to go on", || {
            chat.prompts().len() == 2
        });
        let handle = chat.handle(successor);
        eventually("the work ending", || handle.is_idle());
        chat.accounts
            .keep(&chat.accounts.other, UsageStatus::Limited, 1.0);
        chat.show(successor);
        chat.prompt(successor, "USAGE_LIMIT");
        eventually("the second account running out", || ran_out(&handle));
        eventually("the wait for an account", || {
            chat.scan();
            chat.wait().is_some_and(|wait| wait.waits_for.is_some())
        });
        assert_eq!(chat.prompts().len(), 3);
        (chat, successor)
    }

    /// The first account has room before its reset, and the conversation is
    /// asked there. Returns the process that has it.
    fn returns_to_the_first(&self, left: TerminalId) -> TerminalId {
        self.account_is_back();
        eventually("the conversation being asked on the first again", || {
            self.scan();
            self.prompts().len() == 4
        });
        assert!(self.prompts()[3].contains("Continued on Personal. "));
        let running = self.running();
        let [(back, home)] = running.as_slice() else {
            panic!("one process runs the conversation: {running:?}");
        };
        assert_ne!(*back, left);
        let first = self.accounts.default.resolved_home().unwrap();
        assert_eq!(home, first.to_str().unwrap());
        *back
    }

    /// Shows the window the process the conversation moved to, as its pane
    /// does once that names it. A test can learn the name before the process
    /// is published, which the daemon refuses as something to ask again.
    fn show(&self, successor: TerminalId) {
        eventually("the pane showing the conversation", || {
            let session = self.session(successor);
            match process_request(&self.host, WINDOW, ClientRequest::ChatAttach { session }) {
                Ok(_) => true,
                Err(error) => {
                    assert!(error.retryable, "{error:?}");
                    false
                }
            }
        });
    }
}

/// The work goes on under the account with room, once. When that one runs
/// out as well, nothing goes back to the first.
#[test]
fn a_limited_conversation_goes_on_under_an_account_with_room_once() {
    if isolated("host::agent_execution::continuation::tests::a_limited_conversation_goes_on_under_an_account_with_room_once").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.run_out();
    let successor = chat.assert_moved();
    eventually("the conversation being asked to go on", || {
        chat.prompts().len() == 2
    });
    // What cagents scheduled for it is kept by its lineage.
    let lineage = registry(&chat.host)
        .unwrap()
        .lock()
        .unwrap()
        .session_lineage(successor)
        .unwrap();
    assert_eq!(lineage, Some(Lineage(chat.chat.id)));
    let asked = &chat.prompts()[1];
    assert!(
        asked.contains("Continued on Work. Personal is out until ")
            && asked.contains(chat::CARRY_ON),
        "{asked}"
    );
    assert!(!asked.contains("example.invalid"), "{asked}");
    // It has the result of the command that ran, and isn't given the message
    // that ran it again.
    let history = std::fs::read_to_string(chat.history(&chat.accounts.other)).unwrap();
    assert!(history.starts_with(TOOL_RAN), "{history}");
    assert!(!asked.contains("USAGE_LIMIT"), "{asked}");
    let handle = chat.handle(successor);
    eventually("the work ending", || handle.is_idle());
    let snapshot = handle.snapshot(None).unwrap();
    assert!(
        snapshot
            .items
            .iter()
            .any(|item| format!("{:?}", item.content)
                .contains("Continued on Work. Personal is out until ")),
        "the transcript says what happened: {:?}",
        snapshot.items
    );

    chat.accounts
        .keep(&chat.accounts.other, UsageStatus::Limited, 1.0);
    // Even where a reading from before this stop shows the first with room.
    chat.accounts
        .keep(&chat.accounts.default, UsageStatus::Ok, 0.0);
    chat.show(successor);
    chat.prompt(successor, "USAGE_LIMIT");
    eventually("the second account running out", || ran_out(&handle));
    for _ in 0..3 {
        chat.scan();
    }
    eventually("the look for a third account ending", || {
        !chat.continuations().continuations().moving()
    });
    assert_eq!(chat.running().len(), 1);
    assert_eq!(chat.running()[0].0, successor);
    assert_eq!(chat.prompts().len(), 3);
}

/// An account chosen for a conversation, or for its project, is kept.
#[test]
fn a_conversation_keeps_the_account_chosen_for_it() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_keeps_the_account_chosen_for_it").is_some() {
        return;
    }
    let chat = Limited::held("0", |_, _| {});
    chat.run_out();
    chat.settled();
    chat.assert_stays(1);
}

#[test]
fn a_conversation_keeps_the_account_chosen_for_its_project() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_keeps_the_account_chosen_for_its_project").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, root| {
        accounts.edit(|registry| {
            registry.set_project_default(&root.join("project"), &accounts.default);
        });
    });
    chat.run_out();
    chat.settled();
    chat.assert_stays(1);
}

/// One that started before its project was given another account goes there
/// once its own is out.
#[test]
fn a_conversation_goes_on_under_the_account_its_project_has_since() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_goes_on_under_the_account_its_project_has_since").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, root| {
        accounts.edit(|registry| {
            registry.set_project_default(&root.join("project"), &accounts.other);
        });
    });
    chat.run_out();
    chat.assert_moved();
}

/// So does one that already waits for its own account when the person gives
/// the project another.
#[test]
fn a_waiting_conversation_goes_to_the_account_its_project_is_given() {
    if isolated("host::agent_execution::continuation::tests::a_waiting_conversation_goes_to_the_account_its_project_is_given").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, root| {
        accounts.edit(|registry| {
            registry.set_project_default(&root.join("project"), &accounts.default);
        });
    });
    chat.run_out();
    chat.settled();
    assert!(chat.wait().unwrap().waits_for.unwrap().own);
    chat.accounts.edit(|registry| {
        registry.set_project_default(&chat.root.join("project"), &chat.accounts.other);
    });
    chat.look_now();
    chat.scan();
    chat.assert_moved();
}

/// The person stops the work before it goes on by itself.
#[test]
fn an_interrupt_leaves_a_limited_conversation_stopped() {
    if isolated("host::agent_execution::continuation::tests::an_interrupt_leaves_a_limited_conversation_stopped").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out();
    chat.scan();
    chat.command(chat.chat.id, Command::Interrupt);
    let stopped = |chat: &Limited| chat.wait().map(|wait| wait.phase) == Some(WaitPhase::Ended);
    assert!(stopped(&chat), "the next daemon knows it too");
    chat.hold(false);
    chat.settled();
    chat.assert_stays(1);
    assert!(stopped(&chat));
    assert_eq!(chat.plan(None), None, "it never said that it waits");
}

/// What the person writes next is the turn that would have been started.
#[test]
fn a_newer_message_goes_ahead_of_the_continuation() {
    if isolated("host::agent_execution::continuation::tests::a_newer_message_goes_ahead_of_the_continuation").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out();
    chat.scan();
    chat.prompt(chat.chat.id, "something else");
    eventually("the message being read", || chat.prompts().len() == 2);
    chat.hold(false);
    let handle = chat.handle(chat.chat.id);
    eventually("its turn ending", || handle.is_idle());
    chat.settled();
    chat.assert_stays(2);
}

/// With every account out the conversation waits where it is, and goes on
/// once one has room.
#[test]
fn a_conversation_waits_while_every_account_is_out() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_waits_while_every_account_is_out").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    chat.run_out();
    chat.settled();
    let waits_for = chat.wait().unwrap().waits_for.unwrap();
    assert!(!waits_for.own);
    assert!(waits_for.until_ms.is_some_and(|until| until > now()));
    chat.look_now();
    chat.assert_stays(1);

    chat.accounts
        .keep(&chat.accounts.other, UsageStatus::Ok, 0.0);
    chat.look_now();
    chat.assert_moved();
    eventually("the conversation being asked to go on", || {
        chat.prompts().len() == 2
    });
    eventually("the wait ending", || {
        chat.scan();
        chat.wait().is_none()
    });
}

/// The first account can be back before the reset it gave, such as once the
/// person used a reset they had.
#[test]
fn a_conversation_goes_back_to_an_account_that_has_room_before_its_reset() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_goes_back_to_an_account_that_has_room_before_its_reset").is_some() {
        return;
    }
    let (chat, second) = Limited::waiting_on_the_second();
    let back = chat.returns_to_the_first(second);
    let handle = chat.handle(back);
    eventually("the work ending", || handle.is_idle());
}

/// Two accounts that show room and refuse the work all the same don't pass it
/// back and forth.
#[test]
fn a_conversation_two_accounts_refuse_does_not_go_between_them() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_two_accounts_refuse_does_not_go_between_them").is_some() {
        return;
    }
    let (chat, second) = Limited::waiting_on_the_second();
    let stopped = chat.wait().unwrap().stopped_ms;
    std::fs::write(chat.root.join("out-of-usage"), "").unwrap();
    let first = chat.returns_to_the_first(second);
    eventually("the new stop being followed", || {
        chat.scan();
        chat.wait()
            .is_some_and(|wait| wait.stopped_ms > stopped && wait.waits_for.is_some())
    });
    let other = &chat.accounts.other;
    chat.accounts
        .reported(other, UsageStatus::Ok, 0.05, 0.0, now() + 1);
    for _ in 0..3 {
        chat.look_now();
        chat.scan();
    }
    eventually("the last look ending", || {
        !chat.continuations().continuations().moving()
    });
    assert_eq!(chat.prompts().len(), 4);
    let running: Vec<_> = chat.running().into_iter().map(|(id, _)| id).collect();
    assert_eq!(running, [first]);
}

/// An archived account takes no new work, but what was stopped on it goes on
/// there, also with no process left to tell which account that was.
#[test]
fn a_conversation_goes_on_under_an_account_archived_while_it_waited() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_goes_on_under_an_account_archived_while_it_waited").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    chat.run_out();
    chat.settled();
    let chat = chat.over_a_reboot(&[]);
    let Accounts { default, other, .. } = &chat.accounts;
    chat.accounts.edit(|registry| {
        assert!(registry.archive_duplicate(default.registry_key().unwrap(), other));
    });
    chat.account_is_back();
    chat.assert_goes_on_where_it_is();
}

/// A window's rows say until when, which another account can bring sooner than
/// the one that ran out.
#[test]
fn a_window_is_told_when_the_conversation_goes_on() {
    if isolated("host::agent_execution::continuation::tests::a_window_is_told_when_the_conversation_goes_on").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    chat.run_out();
    chat.settled();
    let subscriber = 9_001;
    let queue = {
        let mut state = chat.host.lock().unwrap();
        let queue = state.register_client(subscriber);
        let record = state.chats.get_mut(&chat.chat.id).unwrap();
        record.stream().subscribers.insert(subscriber, false);
        queue
    };
    let (limits, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Some(outbound) = queue.pop() {
            if let crate::terminal_ipc::ServerMessage::ChatLimit { limit, .. } =
                outbound.into_message()
            {
                let _ = limits.send(limit.and_then(|limit| limit.resets_at));
            }
        }
    });
    let mut last = None;
    let mut told = |wanted: &dyn Fn(Option<i64>) -> bool| {
        eventually("the window being told", || {
            chat.scan();
            last = heard.try_iter().last().or(last);
            last.is_some_and(wanted)
        });
    };
    let until = now() / 1000 + 7_200;
    let goes_on = i64::try_from(until).ok();
    chat.change_wait(|wait| wait.waits_for.as_mut().unwrap().until_ms = Some(until * 1000));
    told(&|resets_at| resets_at == goes_on);
    // Nothing goes on then once the person stopped it.
    chat.plan(Some(LimitWaitChange::Stop));
    told(&|resets_at| resets_at != goes_on);
}

/// The accounts are read again once a reset has passed, and now and then
/// where nobody knows it.
#[test]
fn a_waiting_conversation_reads_its_accounts_again() {
    if isolated("host::agent_execution::continuation::tests::a_waiting_conversation_reads_its_accounts_again").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    chat.run_out();
    chat.settled();
    let ago = |wait: Duration| now() - wait.as_millis() as u64;
    for (until_ms, seen_ms) in [
        (Some(ago(RECHECK)), ago(2 * UNKNOWN_RESET)),
        (None, ago(UNKNOWN_RESET)),
    ] {
        chat.change_wait(|wait| {
            let waits_for = wait.waits_for.as_mut().unwrap();
            waits_for.until_ms = until_ms;
            waits_for.seen_ms = seen_ms;
        });
        chat.look_now();
        eventually("the accounts being read again", || {
            chat.scan();
            chat.wait()
                .and_then(|wait| wait.waits_for)
                .is_some_and(|waits_for| waits_for.seen_ms > ago(RECHECK))
        });
        chat.assert_stays(1);
    }
}

/// An account its saved history can't go to has no room for it, however much
/// that has. It isn't tried over and over, and the conversation goes on where
/// it is.
#[test]
fn a_conversation_waits_where_its_history_can_not_go() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_waits_where_its_history_can_not_go").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    chat.run_out();
    chat.settled();
    let other = chat.accounts.other.id();
    chat.change_wait(|wait| wait.waits_for.as_mut().unwrap().closed = vec![other]);
    chat.accounts
        .keep(&chat.accounts.other, UsageStatus::Ok, 0.0);
    chat.assert_rests();
    chat.assert_stays(1);
    chat.account_is_back();
    chat.assert_goes_on_where_it_is();
}

/// Codex keeps a chat that went back to an earlier message in more than one
/// file, which no account but its own can go on with.
#[test]
fn a_codex_conversation_that_can_not_move_waits_for_its_own_account() {
    if isolated("host::agent_execution::continuation::tests::a_codex_conversation_that_can_not_move_waits_for_its_own_account").is_some() {
        return;
    }
    let (mut chat, rollout) = Limited::stopped_codex();
    let has_room = || {
        let accounts = AccountSelection::current(&chat.host).unwrap();
        others_have_room(
            &chat.host,
            &accounts,
            BTreeSet::new(),
            &chat.chat,
            &chat.accounts.default.id(),
            (None, None),
            |other| history_stays(&chat.chat, other).is_some(),
        )
    };
    assert_eq!(has_room(), Ok(true), "a whole history can move");
    let id = chat.chat.launch.session_id.as_deref().unwrap();
    let revision = rollout.with_file_name(format!(
        "rollout-2026-12-20T11-00-00-{id}_{}.jsonl",
        uuid::Uuid::new_v4()
    ));
    std::fs::copy(&rollout, revision).unwrap();
    assert_eq!(has_room(), Ok(false));

    chat.courier = Some(Courier::start(&chat.host).unwrap());
    chat.settled();
    chat.assert_waits_for_its_own();
    let reset =
        AccountSelection::current(&chat.host)
            .unwrap()
            .back(&chat.accounts.default, None, None);
    let waits = chat.wait().unwrap();
    assert_eq!(waits.until_ms(), reset);
    // The other account has had room all along.
    for _ in 0..3 {
        chat.look_now();
        chat.scan();
    }
    let left = with_registry(&chat.host, |registry| {
        registry.accounts_left(waits.lineage, now())
    });
    assert_eq!(left, Ok(BTreeSet::new()), "no move was begun");
    assert!(chat.host.lock().unwrap().chats.is_empty());
    chat.assert_waits_for_its_own();
    assert_eq!(chat.wait().unwrap().waits_for, waits.waits_for);
}

/// Only the move itself compares what both accounts have of a conversation.
/// Where that differs, it isn't tried again.
#[test]
fn a_conversation_that_differs_on_the_other_account_waits_for_its_own() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_that_differs_on_the_other_account_waits_for_its_own").is_some() {
        return;
    }
    let chat = Limited::new();
    let handle = chat.handle(chat.chat.id);
    eventually("the provider becoming ready", || handle.is_ready());
    let copy = chat.history(&chat.accounts.other);
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::write(&copy, "another conversation\n").unwrap();
    chat.run_out();
    chat.settled();
    chat.assert_waits_for_its_own();
    chat.assert_rests();
    chat.assert_stays(1);
    assert_eq!(chat.starts(&chat.accounts.other), 0);
    assert_eq!(
        std::fs::read_to_string(copy).unwrap(),
        "another conversation\n"
    );
    chat.account_is_back();
    chat.assert_goes_on_where_it_is();
}

/// One whose account someone chose waits for that one, whatever room another
/// has, and goes on there once.
#[test]
fn a_conversation_waits_for_the_account_chosen_for_it() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_waits_for_the_account_chosen_for_it").is_some() {
        return;
    }
    let chat = Limited::waiting();
    let waits_for = chat.wait().unwrap().waits_for.unwrap();
    assert!(waits_for.own);
    assert_eq!(waits_for.account, Some(chat.accounts.default.id()));
    chat.look_now();
    chat.assert_stays(1);
    chat.account_is_back();
    chat.assert_goes_on_where_it_is();
}

/// Usage that is back while the computer has no network, as just after it
/// woke, costs the conversation nothing: it goes on once there is one.
#[test]
fn a_conversation_waits_for_the_network_once_its_usage_is_back() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_waits_for_the_network_once_its_usage_is_back").is_some() {
        return;
    }
    let chat = Limited::waiting();
    set_offline(true);
    chat.reset_passed(RECHECK);
    chat.account_is_back();
    chat.assert_rests();
    assert_eq!(chat.plan(None), Some(LimitWaitState::Waiting));

    set_offline(false);
    chat.look_now();
    chat.assert_goes_on_where_it_is();
}

/// What the person said holds until they say otherwise.
#[test]
fn a_conversation_told_to_stay_stopped_goes_on_only_when_told() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_told_to_stay_stopped_goes_on_only_when_told").is_some() {
        return;
    }
    let chat = Limited::waiting();
    assert_eq!(
        chat.plan(Some(LimitWaitChange::Stop)),
        Some(LimitWaitState::Ended)
    );
    assert_eq!(
        chat.wait().unwrap().phase,
        WaitPhase::Ended,
        "the next daemon knows it too"
    );
    chat.account_is_back();
    chat.assert_rests();
    assert_eq!(
        chat.plan(Some(LimitWaitChange::Again)),
        Some(LimitWaitState::Waiting)
    );
    chat.assert_goes_on_where_it_is();
}

/// The person may know better than what was last read of the account.
#[test]
fn a_waiting_conversation_is_tried_at_once_when_the_person_asks() {
    if isolated("host::agent_execution::continuation::tests::a_waiting_conversation_is_tried_at_once_when_the_person_asks").is_some() {
        return;
    }
    let chat = Limited::waiting();
    chat.plan(Some(LimitWaitChange::Start));
    chat.assert_goes_on_where_it_is();
}

/// The daemon may be finding out by itself whether it can go on when the
/// person presses Start.
#[test]
fn start_counts_while_the_daemon_looks_for_an_account() {
    if isolated("host::agent_execution::continuation::tests::start_counts_while_the_daemon_looks_for_an_account").is_some() {
        return;
    }
    let chat = Limited::waiting_for_either(false);
    let reservations = Arc::clone(chat.host.account_reservations());
    let routing = account_selection::Routing::lock(&reservations);
    let unused = Arc::strong_count(&reservations);
    chat.reset_passed(RECHECK);
    chat.look_now();
    chat.continuations().wake();
    eventually("an account being looked for", || {
        Arc::strong_count(&reservations) > unused
    });
    assert_eq!(
        chat.plan(Some(LimitWaitChange::Start)),
        Some(LimitWaitState::Waiting)
    );
    assert_eq!(chat.prompts().len(), 1, "nothing was asked yet");
    drop(routing);
    chat.assert_goes_on_where_it_is();
}

/// Either is the person's word to go on, so their earlier Stop stands no more.
#[test]
fn having_a_conversation_go_on_lifts_the_stop() {
    if isolated(
        "host::agent_execution::continuation::tests::having_a_conversation_go_on_lifts_the_stop",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::waiting();
    let (chats, _writer) = unfinished::Handle::at(&chat.root.join("chats.sqlite3")).unwrap();
    chat.host.services().set_unfinished(Some(chats));
    let halted = || {
        with_registry(&chat.host, |registry| {
            unfinished::is_halted(&chat.host, registry, chat.chat.id)
        })
    };
    for change in [LimitWaitChange::Again, LimitWaitChange::Start] {
        chat.plan(Some(LimitWaitChange::Stop));
        assert_eq!(halted(), Ok(Some(true)));
        chat.plan(Some(change));
        assert_eq!(halted(), Ok(Some(false)), "{change:?}");
    }
}

/// Work whose usage has long been back would surprise the person, so they
/// start it.
#[test]
fn a_wait_long_over_starts_nothing_by_itself() {
    if isolated(
        "host::agent_execution::continuation::tests::a_wait_long_over_starts_nothing_by_itself",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::waiting();
    chat.reset_passed(Duration::from_secs(25 * 60 * 60));
    chat.account_is_back();
    chat.assert_rests();
    assert_eq!(chat.plan(None), Some(LimitWaitState::Overdue));
    assert_eq!(
        chat.plan(Some(LimitWaitChange::Start)),
        Some(LimitWaitState::Waiting),
        "it is about to go on, so there is nothing left to press"
    );
    chat.assert_goes_on_where_it_is();
}

/// The daemon ended while it asked, so it doesn't ask a second time.
#[test]
fn a_conversation_that_may_have_been_asked_is_left_to_the_person() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_that_may_have_been_asked_is_left_to_the_person").is_some() {
        return;
    }
    let chat = Limited::waiting();
    chat.change_wait(|wait| wait.phase = WaitPhase::Asking);
    chat.account_is_back();
    chat.assert_rests();
    assert_eq!(chat.plan(None), Some(LimitWaitState::Unsure));
    // Nor is one left without a word that never got to wait.
    chat.change_wait(|wait| wait.waits_for = None);
    assert_eq!(chat.plan(None), Some(LimitWaitState::Unsure));
    chat.plan(Some(LimitWaitChange::Start));
    chat.assert_goes_on_where_it_is();
}

/// An account that refuses the work again just after it was back is waited for
/// until its new reset, not asked over and over.
#[test]
fn a_conversation_stopped_again_waits_for_the_new_reset() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_stopped_again_waits_for_the_new_reset").is_some() {
        return;
    }
    let chat = Limited::waiting();
    let first = chat.wait().unwrap();
    std::fs::write(chat.root.join("out-of-usage"), "").unwrap();
    chat.account_is_back();
    eventually("the new stop being followed", || {
        chat.scan();
        chat.wait()
            .is_some_and(|wait| wait.stopped_ms > first.stopped_ms && wait.waits_for.is_some())
    });
    assert_eq!(chat.prompts().len(), 2);
    let default = &chat.accounts.default;
    chat.accounts
        .reported(default, UsageStatus::Limited, 1.0, 0.0, now() + 1);
    chat.look_now();
    eventually("the new reset being known", || {
        chat.scan();
        let until = chat.wait().and_then(|wait| wait.until_ms());
        until.is_some_and(|until| until > now())
    });
    // Nor where its usage says that it has room.
    chat.account_is_back();
    for _ in 0..3 {
        chat.look_now();
        chat.scan();
    }
    chat.assert_stays(2);
    assert_eq!(chat.plan(None), Some(LimitWaitState::Waiting));
}

/// Those that one reset lets go on don't all start at once.
#[test]
fn conversations_that_waited_start_apart() {
    if isolated("host::agent_execution::continuation::tests::conversations_that_waited_start_apart")
        .is_some()
    {
        return;
    }
    let chat = Limited::waiting();
    let courier = chat.continuations();
    let next_start = |at| courier.continuations().state().next_start = at;
    next_start(after(now(), RECENT));
    chat.account_is_back();
    chat.assert_rests();
    next_start(0);
    chat.assert_goes_on_where_it_is();
    assert!(courier.continuations().state().next_start > 0);
}

#[test]
fn an_interrupt_or_a_message_ends_the_wait() {
    if isolated(
        "host::agent_execution::continuation::tests::an_interrupt_or_a_message_ends_the_wait",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::waiting();
    chat.command(chat.chat.id, Command::Interrupt);
    assert_eq!(chat.plan(None), Some(LimitWaitState::Ended));
    chat.account_is_back();
    chat.assert_rests();
    chat.prompt(chat.chat.id, "something else");
    eventually("the wait ending", || {
        chat.scan();
        chat.wait().is_none()
    });
    let handle = chat.handle(chat.chat.id);
    eventually("the message's turn ending", || handle.is_idle());
    chat.assert_stays(2);
}

#[test]
fn a_closed_conversation_waits_for_nothing() {
    if isolated(
        "host::agent_execution::continuation::tests::a_closed_conversation_waits_for_nothing",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::waiting();
    let chat_id = chat.chat.id;
    process_request(&chat.host, WINDOW, ClientRequest::ChatClose { chat_id }).unwrap();
    assert_eq!(chat.wait(), None);
    chat.account_is_back();
    chat.assert_rests();
    assert_eq!(chat.running(), []);
}

/// It goes on by itself after the computer has restarted too, once, with the
/// permission mode it had.
#[test]
fn a_wait_outlives_a_reboot_and_is_asked_once() {
    if isolated(
        "host::agent_execution::continuation::tests::a_wait_outlives_a_reboot_and_is_asked_once",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    chat.change_wait(|wait| wait.kept.permission_mode = Some("plan".into()));
    chat.account_is_back();
    chat.assert_goes_on_where_it_is();
    let handle = chat.handle(chat.running()[0].0);
    assert_eq!(handle.permission_mode().as_deref(), Some("plan"));
}

/// A message from another session doesn't come instead of the stopped turn in
/// a process that was opened since, which reports no limit. It follows.
#[test]
fn a_message_from_another_session_waits_for_usage_after_a_reboot() {
    if isolated("host::agent_execution::continuation::tests::a_message_from_another_session_waits_for_usage_after_a_reboot").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    chat.open_again();
    let mail = chat.mail();
    chat.assert_rests();
    assert!(chat.is_pending(&mail));
    assert_eq!(chat.plan(None), Some(LimitWaitState::Waiting));
    chat.account_is_back();
    eventually("the message following", || {
        chat.scan();
        !chat.is_pending(&mail) && chat.prompts().len() == 3
    });
    let prompts = chat.prompts();
    assert!(
        prompts[1].contains(chat::CONTINUE_PAST_LIMIT),
        "{prompts:?}"
    );
    assert!(prompts[2].contains(&mail.body), "{prompts:?}");
}

/// Who asks it then is told so, and waits for no answer that can't come, until
/// the person has the conversation stay stopped.
#[test]
fn a_conversation_that_waits_after_a_reboot_is_limited_to_whoever_asks() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_that_waits_after_a_reboot_is_limited_to_whoever_asks").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    chat.open_again();
    let asked = process(
        &chat.host,
        Authority::default(),
        Operation::Send(Outgoing {
            to: To::Session(chat.chat.id.to_string()),
            body: "a question".into(),
            wait_ms: Some(60_000),
        }),
    );
    let Reply::Delivered(asked) = asked.unwrap() else {
        panic!("delivery reply");
    };
    assert!(chat.is_pending(&asked.sent.message));
    assert_eq!(asked.sent.message.wait_until_ms, None);
    let limit = asked.recipient.unwrap().limit.expect("the limit is told");
    assert_eq!(limit.summary, "Claude usage limit reached");
    let back = chat.wait().unwrap().until_ms().unwrap();
    assert_eq!(limit.resets_at, Some(back.div_ceil(1000) as i64));
    assert_eq!(chat.listed().limit, Some(limit));
    assert_eq!(chat.standing(), Standing::Limited);

    chat.plan(Some(LimitWaitChange::Stop));
    assert_eq!(chat.listed().limit, None);
    assert_ne!(chat.standing(), Standing::Limited);
}

/// Nor is it limited once its usage is back, though it can't go on yet.
#[test]
fn a_conversation_whose_usage_is_back_after_a_reboot_is_not_limited() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_whose_usage_is_back_after_a_reboot_is_not_limited").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    chat.open_again();
    network::OFFLINE.store(true, std::sync::atomic::Ordering::Relaxed);
    chat.reset_passed(RECHECK);
    assert_eq!(chat.listed().limit, None);
    assert_ne!(chat.standing(), Standing::Limited);
    assert_eq!(chat.plan(None), Some(LimitWaitState::Waiting));
}

/// Nor once the person went on with it, also before the courier sees that.
#[test]
fn a_conversation_the_person_went_on_with_after_a_reboot_is_not_limited() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_the_person_went_on_with_after_a_reboot_is_not_limited").is_some() {
        return;
    }
    let mut chat = Limited::waiting_over_a_reboot(&[]);
    chat.open_again();
    chat.show(chat.chat.id);
    chat.courier = None;
    chat.prompt(chat.chat.id, "something else");
    let handle = chat.handle(chat.chat.id);
    eventually("the message's turn ending", || {
        handle.turn_generation() > 0 && handle.is_idle()
    });
    assert!(chat.wait().is_some(), "nothing has ended the wait yet");
    assert_eq!(chat.listed().limit, None);
    assert_ne!(chat.standing(), Standing::Limited);
}

/// Where nobody knows when usage is back, each look at the accounts puts off
/// when the conversation gives up, but not how long messages wait for it.
#[test]
fn messages_wait_a_day_at_most_for_a_reset_nobody_knows() {
    if isolated("host::agent_execution::continuation::tests::messages_wait_a_day_at_most_for_a_reset_nobody_knows").is_some() {
        return;
    }
    let mut chat = Limited::waiting();
    // Nothing looks at the accounts from here on.
    chat.courier = None;
    let hour = 60 * 60 * 1000;
    for (stopped_ms, held) in [(now() - hour, true), (now() - 25 * hour, false)] {
        chat.change_wait(|wait| {
            wait.stopped_ms = stopped_ms;
            let waits_for = wait.waits_for.as_mut().unwrap();
            waits_for.until_ms = None;
            waits_for.seen_ms = now();
        });
        let wait = chat.wait().unwrap();
        let until = with_registry(&chat.host, |registry| {
            Ok(waits_for_usage_until(registry, wait.lineage, now()))
        });
        let day_after = stopped_ms + 24 * hour;
        assert_eq!(until, Ok(held.then_some(day_after)));
        assert!(!waits::overdue(&wait, now()), "it still goes on by itself");
    }
}

/// No other agent is started in the folder of one that goes on by itself, even
/// while it has no process. Once the person has it stay stopped, or its usage
/// has been back for so long that only the person starts it, nothing waits.
#[test]
fn a_folder_is_waited_for_until_its_stopped_conversation_no_longer_goes_on() {
    if isolated("host::agent_execution::continuation::tests::a_folder_is_waited_for_until_its_stopped_conversation_no_longer_goes_on").is_some() {
        return;
    }
    let folders = |chat: &Limited| {
        with_registry(&chat.host, |registry| folders_waited_in(registry, now())).unwrap()
    };
    let chat = Limited::waiting();
    let project = chat.root.join("project").canonicalize().unwrap();
    assert_eq!(folders(&chat), std::slice::from_ref(&project));
    let chat = chat.over_a_reboot(&[]);
    assert_eq!(folders(&chat), [project]);
    chat.reset_passed(Duration::from_secs(25 * 60 * 60));
    assert!(folders(&chat).is_empty());
    chat.reset_passed(Duration::ZERO);
    assert_eq!(folders(&chat).len(), 1);
    chat.plan(Some(LimitWaitChange::Stop));
    assert!(folders(&chat).is_empty());
}

/// Once the person has the conversation stay stopped, nothing goes before the
/// message.
#[test]
fn a_message_from_another_session_waits_for_no_conversation_that_stays_stopped() {
    if isolated("host::agent_execution::continuation::tests::a_message_from_another_session_waits_for_no_conversation_that_stays_stopped").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    chat.open_again();
    let mail = chat.mail();
    chat.assert_rests();
    assert!(chat.is_pending(&mail));
    chat.plan(Some(LimitWaitChange::Stop));
    chat.assert_given(&mail);
}

/// Nor where its usage has been back for so long that only the person starts
/// it.
#[test]
fn a_message_from_another_session_waits_for_no_wait_long_over() {
    if isolated("host::agent_execution::continuation::tests::a_message_from_another_session_waits_for_no_wait_long_over").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    chat.open_again();
    chat.reset_passed(Duration::from_secs(25 * 60 * 60));
    let mail = chat.mail();
    chat.assert_given(&mail);
}

/// The entry that was kept has the same login, so a conversation that waits
/// for its own account goes on under it.
#[test]
fn a_wait_on_a_duplicate_goes_on_under_the_entry_that_was_kept() {
    if isolated("host::agent_execution::continuation::tests::a_wait_on_a_duplicate_goes_on_under_the_entry_that_was_kept").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    chat.archive_duplicate();
    // Read since the limit, as its own account's usage would have to be.
    let kept = &chat.accounts.other;
    chat.accounts
        .reported(kept, UsageStatus::Ok, 0.05, 0.0, now() + 1);
    chat.look_now();
    eventually("the conversation being asked to go on", || {
        chat.scan();
        chat.prompts().len() == 2
    });
    chat.assert_moved();
    let asked = &chat.prompts()[1];
    assert!(
        asked.contains("Continued on Work. Personal was archived."),
        "{asked}"
    );
    eventually("the wait ending", || {
        chat.scan();
        chat.wait().is_none()
    });
}

/// The entry that was kept is out as well, so nothing is gained by going there.
#[test]
fn a_wait_on_a_duplicate_lasts_until_the_kept_entry_has_room() {
    if isolated("host::agent_execution::continuation::tests::a_wait_on_a_duplicate_lasts_until_the_kept_entry_has_room").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    chat.archive_duplicate();
    let kept = &chat.accounts.other;
    chat.accounts
        .reported(kept, UsageStatus::Limited, 1.0, 0.0, now() + 1);
    chat.look_now();
    chat.look_now();
    assert_eq!(chat.running(), []);
    assert_eq!(chat.plan(None), Some(LimitWaitState::Waiting));
    chat.accounts
        .reported(kept, UsageStatus::Ok, 0.05, 0.0, now() + 2);
    chat.look_now();
    eventually("the conversation being asked to go on", || {
        chat.scan();
        chat.prompts().len() == 2
    });
    chat.assert_moved();
}

/// The person listed its account again before it had room.
#[test]
fn a_wait_goes_on_where_it_is_once_its_account_is_restored() {
    if isolated("host::agent_execution::continuation::tests::a_wait_goes_on_where_it_is_once_its_account_is_restored").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    let own = chat.accounts.default.registry_key().unwrap();
    let kept = &chat.accounts.other;
    chat.archive_duplicate();
    chat.accounts
        .reported(kept, UsageStatus::Limited, 1.0, 0.0, now() + 1);
    chat.look_now();
    chat.look_now();
    let login = crate::account::Identity {
        email: Some(format!("{own}@example.invalid")),
        ..Default::default()
    };
    chat.accounts.edit(|registry| {
        assert!(registry.unarchive(own));
        assert!(registry.adopt_identity(own, &login));
    });
    chat.account_is_back();
    chat.assert_goes_on_where_it_is();
}

/// It has no other account to go on under, and nothing starts on its own. Its
/// row says that it doesn't go on, also where the next look was far off.
#[test]
fn a_wait_on_a_removed_account_ends_where_no_other_is_allowed() {
    if isolated("host::agent_execution::continuation::tests::a_wait_on_a_removed_account_ends_where_no_other_is_allowed").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    let removed = chat.accounts.default.registry_key().unwrap();
    let courier = chat.continuations();
    for followed in courier.continuations().state().waits.values_mut() {
        followed.put_off(Duration::from_secs(3600));
    }
    chat.accounts
        .edit(|registry| registry.record_sign_out_pending(removed));
    eventually("the wait ending", || {
        chat.scan();
        chat.plan(None) == Some(LimitWaitState::Ended)
    });
    assert_eq!(chat.running(), []);
    assert_eq!(chat.prompts().len(), 1);
}

/// Its name doesn't change where the conversation can go on.
#[test]
fn a_renamed_account_has_no_wait_looked_at_early() {
    if isolated(
        "host::agent_execution::continuation::tests::a_renamed_account_has_no_wait_looked_at_early",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    chat.assert_rests();
    let courier = chat.continuations();
    let next_look = || {
        let state = courier.continuations().state();
        state.waits.values().next().unwrap().next_look()
    };
    for followed in courier.continuations().state().waits.values_mut() {
        followed.put_off(Duration::from_secs(3600));
    }
    let put_off = next_look();
    chat.accounts
        .edit(|registry| registry.set_label(&chat.accounts.default, Some("Home".into())));
    for _ in 0..3 {
        chat.scan();
    }
    assert_eq!(next_look(), put_off);
}

/// One that is paused has a process that ended, which holds the account no more
/// than none does.
#[test]
fn a_paused_wait_on_a_removed_account_ends_where_no_other_is_allowed() {
    if isolated("host::agent_execution::continuation::tests::a_paused_wait_on_a_removed_account_ends_where_no_other_is_allowed").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    chat.pause_reopened();
    let starts = chat.starts(&chat.accounts.default);
    chat.remove_account();
    eventually("the wait ending", || {
        chat.scan();
        chat.plan(None) == Some(LimitWaitState::Ended)
    });
    assert_eq!(chat.running(), []);
    assert_eq!(chat.starts(&chat.accounts.default), starts);
    assert_eq!(chat.prompts().len(), 1);
}

/// It goes on under one that has room, and never opens under its own again.
#[test]
fn a_paused_wait_on_a_removed_account_moves_to_one_with_room() {
    if isolated("host::agent_execution::continuation::tests::a_paused_wait_on_a_removed_account_moves_to_one_with_room").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    chat.run_out();
    chat.settled();
    let chat = chat.over_a_reboot(&[]);
    chat.pause_reopened();
    let starts = chat.starts(&chat.accounts.default);
    chat.remove_account();
    chat.accounts
        .keep(&chat.accounts.other, UsageStatus::Ok, 0.0);
    chat.look_now();
    eventually("the conversation being asked to go on", || {
        chat.scan();
        chat.prompts().len() == 2
    });
    chat.assert_moved();
    assert!(chat.prompts()[1].contains("Continued on Work. Personal was archived."));
    assert_eq!(chat.starts(&chat.accounts.default), starts);
}

/// A process with a helper of its own leaves that when it is paused, which
/// doesn't count as the conversation still running.
#[test]
fn a_paused_agent_whose_account_was_removed_opens_under_another() {
    if isolated_retained() {
        return;
    }
    let (host, request, root, accounts) = Limited::installation();
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    let proof = host.lock().unwrap().proof().clone();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let run = submitted(&host, request);
    assert_eq!(run_ended(&host, run.id).state, RunState::Succeeded);
    let id = session(&host, run.agent);
    let source = host.lock().unwrap().chats[&id].current_session();
    let courier = Some(Courier::start(&host).unwrap());
    let chat = Limited {
        host,
        root,
        accounts,
        chat: source,
        conversation: OnceLock::new(),
        courier,
    };
    let history = chat.history(&chat.accounts.default);
    std::fs::create_dir_all(history.parent().unwrap()).unwrap();
    std::fs::write(history, "{}\n").unwrap();
    pause(&chat.handle(id));
    let source = chat.session(id);
    chat.remove_account();
    let begin = Begin {
        wait: LimitWait::new(
            lineage_of(&chat.host, id).unwrap(),
            source.clone(),
            Some(chat.accounts.default.id()),
            now(),
            None,
            Kept::default(),
            None,
        ),
        live: None,
        original: false,
        limit: None,
        pressed: false,
        reread: false,
        not_before: 0,
        pick: None,
        saved: true,
    };
    let courier = chat.continuations();
    let attempt = Attempt {
        host: &chat.host,
        continuations: courier.continuations(),
        chat: id,
        turn: None,
        wait: begin.wait.clone(),
        begin: &begin,
        first: None,
        reopened: None,
        mode: None,
    };
    let mut replacement = source.account_successor();
    let successor = replacement.id;
    chat.accounts
        .other
        .bind_launch(&mut replacement.launch.recipe)
        .unwrap();
    let opened = attempt.open_elsewhere(&source, replacement).unwrap();
    assert_eq!(opened.map(|session| session.id), Some(successor));
    assert_eq!(session(&chat.host, run.agent), successor);
    assert_eq!(chat.assert_moved(), successor);
    let Accounts { default, other, .. } = &chat.accounts;
    assert_eq!((chat.starts(default), chat.starts(other)), (1, 1));
}

/// What the person sent just before its process ended came instead of what the
/// limit stopped, also where the provider never saved it.
#[test]
fn a_message_sent_before_its_process_ended_ends_the_wait() {
    if isolated("host::agent_execution::continuation::tests::a_message_sent_before_its_process_ended_ends_the_wait").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    let turn = Turn::new(uuid::Uuid::new_v4(), 2);
    chat.continuations()
        .continuations()
        .state()
        .written
        .entry(chat.chat.id)
        .or_default()
        .push((turn, now()));
    chat.account_is_back();
    eventually("the wait ending", || {
        chat.scan();
        chat.wait().is_none()
    });
    assert_eq!(chat.running(), []);
    assert_eq!(chat.prompts().len(), 1);
}

#[test]
fn a_conversation_carried_on_elsewhere_is_not_asked_after_a_reboot() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_carried_on_elsewhere_is_not_asked_after_a_reboot").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&["something else"]);
    chat.account_is_back();
    eventually("the wait ending", || {
        chat.scan();
        chat.wait().is_none()
    });
    assert_eq!(chat.running(), []);
    assert_eq!(chat.prompts().len(), 1);
}

/// The provider read what its background work came to before it ended. Opened
/// again, its conversation shows that as the last turn, which nobody sent.
#[test]
fn a_turn_the_provider_began_leaves_the_stopped_one_to_go_on_after_a_reboot() {
    if isolated("host::agent_execution::continuation::tests::a_turn_the_provider_began_leaves_the_stopped_one_to_go_on_after_a_reboot").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    let stopped = chat.wait().unwrap().point.unwrap();
    let path = chat.history(&chat.accounts.default);
    let own = uuid::Uuid::new_v4().to_string();
    let read = serde_json::json!({
        "type": "user", "sessionId": path.file_stem().unwrap().to_str().unwrap(),
        "uuid": own, "parentUuid": stopped.turn(),
        "timestamp": "2026-11-01T00:00:01.000Z",
        "origin": {"kind": "task-notification"},
        "message": {"role": "user", "content": "<task-notification><task-id>agent-1</task-id><status>completed</status><summary>Agent finished</summary><result>Done</result></task-notification>"},
    });
    let saved = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("{saved}{read}\n")).unwrap();
    chat.account_is_back();
    chat.assert_goes_on_where_it_is();
    let snapshot = chat.handle(chat.running()[0].0).snapshot(None).unwrap();
    assert!(
        snapshot.items.iter().any(|item| item.id.starts_with(&own)),
        "the conversation shows the provider's own turn"
    );
}

/// Claude may never have saved the message the limit refused. The last turn in
/// the file is then an older one, which is not someone having gone on.
#[test]
fn a_conversation_whose_stopped_message_was_never_saved_goes_on_when_told() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_whose_stopped_message_was_never_saved_goes_on_when_told").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    let stopped = chat.wait().unwrap().point.unwrap();
    let path = chat.history(&chat.accounts.default);
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.contains(stopped.turn()));
    let older = uuid::Uuid::new_v4().to_string();
    std::fs::write(&path, saved.replace(stopped.turn(), &older)).unwrap();
    chat.account_is_back();
    chat.assert_rests();
    assert_eq!(chat.plan(None), Some(LimitWaitState::Unsure));
    chat.plan(Some(LimitWaitChange::Start));
    chat.assert_goes_on_where_it_is();
}

/// Nothing starts for a conversation whose worktree was deleted meanwhile.
#[test]
fn a_conversation_whose_directory_is_gone_waits_no_more() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_whose_directory_is_gone_waits_no_more").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    std::fs::rename(chat.root.join("project"), chat.root.join("deleted")).unwrap();
    chat.account_is_back();
    chat.scan();
    assert!(chat.wait().is_some(), "its drive may not be mounted yet");
    chat.continuations()
        .continuations()
        .missing_for(Duration::from_secs(11 * 60));
    eventually("the wait ending", || {
        chat.scan();
        chat.wait().is_none()
    });
    assert_eq!(chat.running(), []);
    assert_eq!(chat.prompts().len(), 1);
}

/// A drive can be mounted only after the daemon started.
#[test]
fn a_conversation_goes_on_once_its_directory_is_there_again() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_goes_on_once_its_directory_is_there_again").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    let [project, away] = ["project", "away"].map(|name| chat.root.join(name));
    std::fs::rename(&project, &away).unwrap();
    chat.account_is_back();
    chat.assert_rests();
    assert_eq!(chat.running(), []);
    std::fs::rename(&away, &project).unwrap();
    chat.assert_goes_on_where_it_is();
}

/// The daemon and the provider ended just after the conversation's pane was
/// saved under the account it moved to, and before its wait was.
#[test]
fn a_move_cut_short_goes_on_from_what_its_pane_shows() {
    if isolated(
        "host::agent_execution::continuation::tests::a_move_cut_short_goes_on_from_what_its_pane_shows",
    )
    .is_some()
    {
        return;
    }
    let mut chat = Limited::new();
    let refusal = refuse_modes(&chat.accounts.other);
    chat.choose_mode(chat.chat.id, "plan");
    chat.hold(true);
    chat.run_out();
    chat.keep_history(&[]);
    let handle = chat.handle(chat.chat.id);
    let snapshot = handle.snapshot(None).unwrap();
    let point = ResumePoint::capture(Provider::Claude, &snapshot);
    assert!(point.is_some());
    let cut_short = LimitWait::new(
        lineage_of(&chat.host, chat.chat.id).unwrap(),
        chat.session(chat.chat.id),
        Some(chat.accounts.default.id()),
        handle.finished_at().unwrap(),
        point,
        Kept::of(&snapshot),
        None,
    );
    chat.hold(false);
    let successor = chat.assert_moved();
    assert_eq!(chat.prompts().len(), 1);
    chat.save_pane(chat.session(successor));
    chat.courier = None;
    with_registry(&chat.host, |registry| registry.follow_limit_stop(cut_short)).unwrap();
    // Read since the limit stopped the conversation.
    chat.accounts
        .reported(&chat.accounts.other, UsageStatus::Ok, 0.05, 0.0, now() + 1);
    std::fs::remove_file(refusal).unwrap();
    chat.reboot();

    eventually("the conversation being asked to go on", || {
        chat.scan();
        chat.prompts().len() == 2 && chat.wait().is_none()
    });
    let running = chat.running();
    let [(opened, home)] = running.as_slice() else {
        panic!("one process runs the conversation: {running:?}");
    };
    let other = chat.accounts.other.resolved_home().unwrap();
    assert_eq!(home, other.to_str().unwrap());
    let mode = chat.handle(*opened).permission_mode();
    assert_eq!(mode.as_deref(), Some("plan"));
}

/// The account that is judged is the one its latest process has.
#[test]
fn a_wait_goes_by_the_account_of_the_process_it_has() {
    if isolated(
        "host::agent_execution::continuation::tests::a_wait_goes_by_the_account_of_the_process_it_has",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::waiting();
    let mut wait = chat.wait().unwrap();
    assert_eq!(wait.on, Some(chat.accounts.default.id()));
    let mut moved = wait.session.account_successor();
    let recipe = &mut moved.launch.recipe;
    chat.accounts.other.bind_launch(recipe).unwrap();
    assert_eq!(
        waits::account_in(&wait, &moved),
        Some(chat.accounts.other.id())
    );
    assert_eq!(waits::account_in(&wait, &wait.session), wait.on);
    // Neither launch names one.
    let recipe = &mut wait.session.launch.recipe;
    recipe.environment.remove("CLAUDE_CONFIG_DIR");
    assert_eq!(waits::account_in(&wait, &wait.session), wait.on);
}

/// What an earlier daemon still owed a conversation is owed until a process
/// has it, also where none could be opened.
#[test]
fn a_mode_owed_before_a_failed_opening_is_still_owed() {
    if isolated(
        "host::agent_execution::continuation::tests::a_mode_owed_before_a_failed_opening_is_still_owed",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    let session = chat.wait().unwrap().session;
    let conversation = session.launch.session_id.unwrap();
    owed_modes::owe(&chat.host, &conversation, Some("plan")).unwrap();
    let home = chat.accounts.default.resolved_home().unwrap();
    std::fs::write(home.join("refuse-start"), "").unwrap();
    let spawns = || {
        let spawns = std::fs::read_to_string(chat.root.join("spawns")).unwrap();
        spawns.lines().count()
    };
    let before = spawns();
    chat.account_is_back();
    eventually("the opening failing", || {
        chat.scan();
        spawns() > before && !chat.continuations().continuations().moving()
    });
    let owed = with_registry(&chat.host, |registry| registry.owed_modes()).unwrap();
    assert_eq!(owed.get(&conversation).map(String::as_str), Some("plan"));
    assert_eq!(chat.prompts().len(), 1);
}

/// Nor for one that no worktree or channel shows any more.
#[test]
fn a_conversation_no_pane_shows_waits_no_more() {
    if isolated(
        "host::agent_execution::continuation::tests::a_conversation_no_pane_shows_waits_no_more",
    )
    .is_some()
    {
        return;
    }
    let mut chat = Limited::waiting();
    chat.reboot();
    eventually("the wait ending", || {
        chat.scan();
        chat.wait().is_none()
    });
    chat.account_is_back();
    chat.assert_rests();
    assert_eq!(chat.running(), []);
}

/// A daemon that ends before the next process has the permission mode the
/// conversation had leaves one that takes no message there without it.
#[test]
fn a_permission_mode_owed_before_a_restart_is_owed_after_it() {
    if isolated("host::agent_execution::continuation::tests::a_permission_mode_owed_before_a_restart_is_owed_after_it").is_some() {
        return;
    }
    let mut chat = Limited::held("1", |_, _| {});
    let refusal = refuse_modes(&chat.accounts.other);
    chat.choose_mode(chat.chat.id, "plan");
    chat.run_out();
    let successor = chat.assert_moved();
    let moved = chat.session(successor);
    chat.save_pane(moved.clone());
    chat.reboot();
    let opened = resume::reopen(&chat.host, &moved, resume::Basis::Prompt)
        .unwrap()
        .session
        .id;
    let handle = chat.handle(opened);
    let send = || super::super::admit_chat_input(&chat.host, opened, &handle);
    assert_eq!(
        send().map(drop).map_err(String::from),
        Err(MODE_NOT_RESTORED.into())
    );
    std::fs::remove_file(refusal).unwrap();
    send().map_err(String::from).unwrap().finish(false);
    assert_eq!(handle.permission_mode().as_deref(), Some("plan"));
    eventually("what was owed being forgotten", || {
        chat.scan();
        with_registry(&chat.host, |registry| registry.owed_modes())
            .unwrap()
            .is_empty()
    });
}

/// A turn that never began left no message in the conversation to go on with.
#[test]
fn a_turn_refused_before_it_began_is_not_carried_on() {
    if isolated("host::agent_execution::continuation::tests::a_turn_refused_before_it_began_is_not_carried_on").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.run_out_with("USAGE_LIMIT_BEFORE_TURN");
    chat.settled();
    let id = chat.chat.id;
    assert!(
        chat.continuations()
            .continuations()
            .state()
            .stops
            .contains_key(&id),
        "it is a limit that stopped it"
    );
    chat.assert_stays(1);
}

/// A subagent that still works would end with the process it works in.
#[test]
fn a_move_waits_for_a_subagent_that_still_works() {
    if isolated(
        "host::agent_execution::continuation::tests::a_move_waits_for_a_subagent_that_still_works",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::new();
    chat.run_out_with("USAGE_LIMIT LIMIT_BEHIND_SUBAGENT");
    let handle = chat.handle(chat.chat.id);
    eventually("the subagent working", || {
        !handle.background_subagents().is_empty()
    });
    chat.assert_stays(1);
    std::fs::write(chat.root.join("subagent-release"), "").unwrap();
    // A moment after the subagent, and a look in between finds nothing to move.
    eventually("the turn the subagent held open ending", || {
        handle.finished_at().is_some()
    });
    // It looks again within seconds.
    chat.assert_moved();
}

/// Nobody went on with the conversation when its provider began a turn to read
/// what its subagent came to.
#[test]
fn a_turn_the_provider_begins_by_itself_leaves_the_stopped_one_to_go_on() {
    if isolated("host::agent_execution::continuation::tests::a_turn_the_provider_begins_by_itself_leaves_the_stopped_one_to_go_on").is_some() {
        return;
    }
    let chat = Limited::new();
    std::fs::write(chat.root.join("reads-reports"), "").unwrap();
    chat.hold(true);
    chat.run_out_with("USAGE_LIMIT LIMIT_BEHIND_SUBAGENT");
    let handle = chat.handle(chat.chat.id);
    std::fs::write(chat.root.join("subagent-release"), "").unwrap();
    eventually("the stop being saved", || {
        chat.scan();
        chat.wait().is_some()
    });
    let stopped = handle.turn_generation();
    std::fs::write(chat.root.join("report-turn"), "").unwrap();
    eventually("the provider's own turn ending", || {
        handle.turn_generation() > stopped && handle.is_idle() && handle.finished_at().is_some()
    });
    chat.scan();
    assert!(chat.wait().is_some(), "it still goes on");
    chat.hold(false);
    chat.assert_goes_on_where_it_is();
}

/// A first turn can be seen to run out before it confirms its conversation.
#[test]
fn a_conversation_confirmed_after_its_limit_goes_on() {
    if isolated(
        "host::agent_execution::continuation::tests::a_conversation_confirmed_after_its_limit_goes_on",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::new();
    chat.run_out_with("USAGE_LIMIT LIMIT_BEFORE_SESSION");
    let handle = chat.handle(chat.chat.id);
    assert_eq!(handle.confirmed_session_id(), None);
    chat.assert_stays(1);
    std::fs::write(chat.root.join("name-session"), "").unwrap();
    eventually("the conversation being confirmed", || {
        handle.confirmed_session_id().is_some()
    });
    chat.assert_moved();
}

/// Closing an idle process can be called off, and the conversation then goes
/// on from it.
#[test]
fn a_conversation_whose_process_was_to_be_closed_goes_on_once_it_is_not() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_whose_process_was_to_be_closed_goes_on_once_it_is_not").is_some() {
        return;
    }
    let chat = Limited::new();
    // Nothing is decided before the conversation is confirmed.
    chat.run_out_with("USAGE_LIMIT LIMIT_BEFORE_SESSION");
    let id = chat.chat.id;
    let handle = chat.handle(id);
    chat.host.lock().unwrap().retiring_providers.insert(
        id,
        Arc::new(crate::host::chat::capacity::provider_retirement::Completion::default()),
    );
    std::fs::write(chat.root.join("name-session"), "").unwrap();
    eventually("the conversation being confirmed", || {
        handle.confirmed_session_id().is_some()
    });
    chat.assert_stays(1);
    chat.host.lock().unwrap().retiring_providers.remove(&id);
    // It looks again within seconds.
    chat.assert_moved();
}

/// A move would cancel what only the provider's own process remembers.
#[test]
fn a_conversation_whose_provider_keeps_its_wakeup_stays() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_whose_provider_keeps_its_wakeup_stays").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out_with("USAGE_LIMIT LIMIT_BEFORE_WAKEUP");
    let handle = chat.handle(chat.chat.id);
    assert!(!handle.stops_schedule());
    assert!(handle.schedule_pending_until().is_some());
    chat.hold(false);
    chat.settled();
    chat.assert_stays(1);
}

/// A pane closed while its conversation is between its two processes closes
/// both, and nothing is asked of either.
#[test]
fn a_close_during_the_move_closes_where_the_conversation_arrives() {
    if isolated("host::agent_execution::continuation::tests::a_close_during_the_move_closes_where_the_conversation_arrives").is_some() {
        return;
    }
    let chat = Limited::between_processes();
    let (journal, _retry) = chat.keep_receipts();
    let receipt = chat.close_pane(chat.session(chat.chat.id));
    chat.arrive();
    eventually("the close ending", || {
        journal.read(receipt).unwrap() == ChatCloseOutcome::Finished(Ok(()))
    });
    assert_eq!(chat.running(), []);
    chat.settled();
    assert_eq!(
        chat.prompts().len(),
        1,
        "a closed conversation is asked nothing"
    );
}

/// The window can close the pane before it learns that the conversation has
/// already gone on in another process.
#[test]
fn a_close_that_names_the_process_a_conversation_left_closes_the_one_it_has() {
    if isolated("host::agent_execution::continuation::tests::a_close_that_names_the_process_a_conversation_left_closes_the_one_it_has").is_some() {
        return;
    }
    let chat = Limited::new();
    let (journal, _retry) = chat.keep_receipts();
    chat.hold(true);
    chat.run_out();
    let shown = chat.session(chat.chat.id);
    chat.hold(false);
    let successor = chat.assert_moved();
    assert_ne!(successor, chat.chat.id);
    let receipt = chat.close_pane(shown);
    eventually("the close ending", || {
        journal.read(receipt).unwrap() == ChatCloseOutcome::Finished(Ok(()))
    });
    assert_eq!(chat.running(), []);
}

/// The same where the close waits for no move, as when a window closes every
/// conversation of a worktree or a channel that it listed before.
#[test]
fn a_close_that_waits_for_no_move_also_finds_where_the_conversation_went() {
    if isolated("host::agent_execution::continuation::tests::a_close_that_waits_for_no_move_also_finds_where_the_conversation_went").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.run_out();
    let successor = chat.assert_moved();
    assert_ne!(successor, chat.chat.id);
    let close = |chat_id| process_request(&chat.host, WINDOW, ClientRequest::ChatClose { chat_id });
    // Another process of the same conversation is not where it went.
    let candidate = chat.session(successor).account_successor();
    let error = close(candidate.id).unwrap_err();
    assert!(error.message.contains("not hosted"), "{}", error.message);
    let running: Vec<_> = chat.running().into_iter().map(|(id, _)| id).collect();
    assert_eq!(running, [successor]);
    assert!(matches!(
        close(chat.chat.id),
        Ok((ServerResponse::ChatClosed { chat_id, .. }, ..)) if chat_id == chat.chat.id
    ));
    assert_eq!(chat.running(), []);
}

/// A conversation can run in its first process again after it was closed where
/// it went. A close that fails there closed nothing.
#[test]
fn a_failed_close_is_not_taken_for_an_earlier_one_elsewhere() {
    if isolated("host::agent_execution::continuation::tests::a_failed_close_is_not_taken_for_an_earlier_one_elsewhere").is_some() {
        return;
    }
    let chat = Limited::new();
    let went = TerminalId::new();
    {
        let courier = chat.continuations();
        let mut state = courier.continuations().state();
        state.arrived.insert(chat.chat.id, went);
        state.gone.insert(went, now());
    }
    // Another window, which isn't attached to it, is refused.
    let request = ClientRequest::ChatClose {
        chat_id: chat.chat.id,
    };
    let error = process_request(&chat.host, WINDOW + 1, request).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied, "{error:?}");
    let running: Vec<_> = chat.running().into_iter().map(|(id, _)| id).collect();
    assert_eq!(running, [chat.chat.id]);
}

/// The person can move it on themselves after that. A close that still names
/// its first process ends the one it has now.
#[test]
fn a_close_follows_a_conversation_the_person_moved_on() {
    if isolated("host::agent_execution::continuation::tests::a_close_follows_a_conversation_the_person_moved_on").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.run_out();
    let arrived = chat.assert_moved();
    let handle = chat.handle(arrived);
    // A switch is refused until its new process has confirmed the conversation.
    eventually("the conversation resting where it went", || {
        chat.prompts().len() == 2
            && handle.takes_courier()
            && handle.confirmed_session_id().is_some()
    });
    chat.show(arrived);
    let moved_on = chat.switch_to(arrived, &chat.accounts.default).unwrap();
    let running: Vec<_> = chat.running().into_iter().map(|(id, _)| id).collect();
    assert_eq!(running, [moved_on]);
    let request = ClientRequest::ChatClose {
        chat_id: chat.chat.id,
    };
    process_request(&chat.host, WINDOW, request).unwrap();
    assert_eq!(chat.running(), []);
}

/// Closing a worktree's sessions leaves none of its conversations running
/// under another account.
#[test]
fn closing_a_worktrees_sessions_closes_one_that_is_moving() {
    if isolated("host::agent_execution::continuation::tests::closing_a_worktrees_sessions_closes_one_that_is_moving").is_some() {
        return;
    }
    let chat = Limited::between_processes();
    let path = chat.chat.launch.recipe.working_directory.clone();
    std::thread::scope(|scope| {
        let closed = scope.spawn(|| {
            process_request(
                &chat.host,
                WINDOW,
                ClientRequest::DeviceOperation {
                    operation: crate::device_service::Operation::CloseSessions(
                        crate::device_service::SessionCloseScope::Worktree { path },
                    ),
                },
            )
            .map(drop)
        });
        eventually("the close waiting for the move", || {
            chat.continuations()
                .continuations()
                .state()
                .moving
                .as_ref()
                .is_some_and(|moving| moving.closed)
        });
        chat.arrive();
        closed.join().unwrap().unwrap();
    });
    assert_eq!(chat.running(), []);
    assert_eq!(chat.prompts().len(), 1);
}

/// A close the daemon refuses leaves the conversation as it was, so its work
/// still goes on.
#[test]
fn a_refused_close_leaves_the_conversation_to_go_on() {
    if isolated("host::agent_execution::continuation::tests::a_refused_close_leaves_the_conversation_to_go_on").is_some() {
        return;
    }
    let chat = Limited::new();
    let (journal, _retry) = chat.keep_receipts();
    chat.hold(true);
    chat.run_out();
    let gate = Arc::clone(&chat.host.lock().unwrap().control_gate);
    let admission = gate.shared().retain(Arc::clone(&gate));
    let session = chat.session(chat.chat.id);
    journal
        .begin(&chat.host, uuid::Uuid::new_v4(), session, admission, || {
            true
        })
        .expect_err("its window is gone");
    chat.hold(false);
    chat.assert_moved();
    eventually("the conversation being asked to go on", || {
        chat.prompts().len() == 2
    });
}

/// Not every close waits for the move. The process the conversation arrives
/// in still ends.
#[test]
fn a_close_that_does_not_wait_for_the_move_leaves_nothing_running() {
    if isolated("host::agent_execution::continuation::tests::a_close_that_does_not_wait_for_the_move_leaves_nothing_running").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("hold-initialize"), "").unwrap();
    });
    chat.run_out();
    let original = chat.handle(chat.chat.id);
    eventually("the original ending", || {
        chat.scan_unless_moving();
        original.is_completed()
    });
    assert!(chat.continuations().continuations().moving());
    let close = || {
        process_request(
            &chat.host,
            WINDOW,
            ClientRequest::ChatClose {
                chat_id: chat.chat.id,
            },
        )
    };
    // It isn't closed while a process of it is on its way.
    let error = close().unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::DaemonBusy, "{error:?}");
    std::fs::write(chat.root.join("initialize-release"), "").unwrap();
    chat.settled();
    eventually("the next process ending", || chat.running().is_empty());
    assert_eq!(chat.prompts().len(), 1);
}

/// A close that asks again and again is told that the conversation is closed
/// only once nothing of it runs, whatever the move is at from when the next
/// process has started: while that is given its settings, and while the move ends
/// it.
#[test]
fn a_conversation_on_its_way_is_never_closed_while_it_still_runs() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_on_its_way_is_never_closed_while_it_still_runs").is_some() {
        return;
    }
    // Giving the next process its mode takes as long as the move allows.
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("refuse-setting"), "set_permission_mode").unwrap();
    });
    chat.choose_mode(chat.chat.id, "plan");
    let listed = chat.session(chat.chat.id);
    chat.run_out();
    // Earlier, the first close can already end the move and the process it
    // arrived in, and is then refused nothing.
    eventually("the next process refusing its mode", || {
        chat.scan_unless_moving();
        chat.root.join("setting-refused").exists()
    });
    let mut refused = 0;
    eventually("the conversation closing", || {
        // As the window does that lists it in its old process.
        let _ = process_request(
            &chat.host,
            WINDOW,
            ClientRequest::ChatAttach {
                session: listed.clone(),
            },
        );
        let close = ClientRequest::ChatClose {
            chat_id: chat.chat.id,
        };
        match process_request(&chat.host, WINDOW, close) {
            Ok(_) => {
                assert_eq!(chat.running(), [], "closed after {refused} refusals");
                true
            }
            Err(error) => {
                assert_eq!(error.code, ProtocolErrorCode::DaemonBusy, "{error:?}");
                refused += 1;
                false
            }
        }
    });
    assert!(refused > 0, "the move was still under way");
    assert_eq!(chat.prompts().len(), 1);
}

/// The window shows the next process before it is asked anything. An interrupt
/// there stops the work just as one of the original does.
#[test]
fn an_interrupt_of_where_the_conversation_arrives_asks_nothing_of_it() {
    if isolated("host::agent_execution::continuation::tests::an_interrupt_of_where_the_conversation_arrives_asks_nothing_of_it").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("hold-initialize"), "").unwrap();
    });
    chat.run_out();
    let original = chat.handle(chat.chat.id);
    eventually("the original ending", || {
        chat.scan_unless_moving();
        original.is_completed()
    });
    let successor = chat
        .continuations()
        .continuations()
        .state()
        .moving
        .as_ref()
        .and_then(|moving| moving.successor)
        .expect("the conversation is moving");
    interrupted(&chat.host, successor);
    std::fs::write(chat.root.join("initialize-release"), "").unwrap();
    assert_eq!(chat.assert_moved(), successor);
    assert_eq!(
        chat.prompts().len(),
        1,
        "an interrupted conversation is asked nothing"
    );
}

/// The person's message takes back a move that hasn't closed the original yet.
#[test]
fn a_message_during_the_move_goes_to_the_original_while_it_is_there() {
    if isolated("host::agent_execution::continuation::tests::a_message_during_the_move_goes_to_the_original_while_it_is_there").is_some() {
        return;
    }
    let chat = Limited::new();
    let id = chat.chat.id;
    chat.hold(true);
    chat.run_out();
    let gate = Arc::clone(&chat.host.lock().unwrap().control_gate);
    // The move can't be admitted, so it waits before it closes anything.
    let exclusive = gate.exclusive();
    let courier = chat.release_while_nothing_is_admitted();
    eventually("the move beginning", || courier.continuations().moving());
    let handle = chat.handle(id);
    let work = super::super::admit_chat_input(&chat.host, id, &handle)
        .map_err(String::from)
        .unwrap();
    handle
        .try_command(Command::Prompt {
            text: "something else".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .map_err(String::from)
        .unwrap();
    work.finish(true);
    drop(exclusive);
    eventually("the message being read", || chat.prompts().len() == 2);
    eventually("its turn ending", || handle.is_idle());
    chat.settled();
    chat.assert_stays(2);
}

/// Once the original has closed, a message can't be delivered there. The
/// conversation then waits for the person to send it again.
#[test]
fn a_message_between_the_two_processes_leaves_the_next_word_to_the_person() {
    if isolated("host::agent_execution::continuation::tests::a_message_between_the_two_processes_leaves_the_next_word_to_the_person").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("hold-initialize"), "").unwrap();
    });
    chat.run_out();
    let original = chat.handle(chat.chat.id);
    eventually("the original ending", || {
        chat.scan_unless_moving();
        original.is_completed()
    });
    process_request(
        &chat.host,
        WINDOW,
        ClientRequest::ChatCommand {
            chat_id: chat.chat.id,
            command: Command::Prompt {
                text: "something else".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            },
        },
    )
    .map(drop)
    .expect_err("its process has ended");
    std::fs::write(chat.root.join("initialize-release"), "").unwrap();
    chat.assert_moved();
    assert_eq!(chat.prompts().len(), 1, "it is asked nothing else");
}

/// A message their window could only keep at the limit comes instead of what
/// was stopped, however long the window keeps it, and also where the window
/// held an earlier one already.
#[test]
fn a_message_kept_at_the_limit_is_not_overtaken_by_the_old_task() {
    if isolated("host::agent_execution::continuation::tests::a_message_kept_at_the_limit_is_not_overtaken_by_the_old_task").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out();
    chat.scan();
    chat.window_holds(true);
    chat.keep_here(false);
    chat.assert_stays(1);
    chat.hold(false);
    chat.assert_stays(1);
}

/// Its window sends it once it shows where the conversation moved to, and the
/// old turn is then asked for no more.
#[test]
fn a_message_lined_up_before_the_limit_goes_ahead_of_the_old_task() {
    if isolated("host::agent_execution::continuation::tests::a_message_lined_up_before_the_limit_goes_ahead_of_the_old_task").is_some() {
        return;
    }
    let (chat, successor) = Limited::moved_with_a_follow_up();
    // Another session's message doesn't come between, though no window says
    // yet that it holds anything.
    let Reply::Sent(mail) = super::super::process(
        &chat.host,
        Authority::default(),
        Operation::SendMessage(Outgoing {
            to: To::Session(successor.to_string()),
            body: "from another session".into(),
            wait_ms: None,
        }),
    )
    .unwrap() else {
        panic!("sent receipt");
    };
    chat.assert_rests();
    chat.show(successor);
    chat.window_holds_for(successor, true);
    chat.assert_rests();
    assert!(chat.wait().is_some(), "it says only what it held before");
    // The window lets go of it just before the prompt with it arrives.
    chat.window_holds_for(successor, false);
    chat.scan();
    chat.prompt(successor, "the lined up message");
    eventually("the wait ending", || {
        chat.scan();
        chat.wait().is_none()
    });
    eventually("the other session's message following", || {
        chat.scan();
        chat.prompts().len() == 3
    });
    let handle = chat.handle(successor);
    eventually("its turn ending", || handle.is_idle());
    for _ in 0..3 {
        chat.scan();
    }
    let prompts = chat.prompts();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    assert!(prompts[1].contains("the lined up message"), "{prompts:?}");
    assert!(prompts[2].contains(&mail.message.body), "{prompts:?}");
}

/// A window that closed during the move never says what it held, so the old
/// turn is finished under the account the conversation has now, once.
#[test]
fn a_follow_up_no_window_has_after_the_move_keeps_the_old_task_only_briefly() {
    if isolated("host::agent_execution::continuation::tests::a_follow_up_no_window_has_after_the_move_keeps_the_old_task_only_briefly").is_some() {
        return;
    }
    let (chat, successor) = Limited::moved_with_a_follow_up();
    // As when the time a window has to say it again is over.
    chat.host.held_followups().clear_chat(successor);
    eventually("the conversation being asked to go on", || {
        chat.scan();
        chat.prompts().len() == 2
    });
    assert!(chat.prompts()[1].contains("Continued on Work. Personal is out until "));
    eventually("the wait ending", || {
        chat.scan();
        chat.wait().is_none()
    });
    assert_eq!(chat.assert_moved(), successor);
    let handle = chat.handle(successor);
    eventually("the work ending", || handle.is_idle());
    for _ in 0..3 {
        chat.scan();
    }
    assert_eq!(chat.prompts().len(), 2, "it is asked once");
}

/// Where its own account is back, a window that never sends what it holds
/// keeps the old turn from being finished for [`FOLLOW_UP_FIRST`].
#[test]
fn a_follow_up_a_window_never_sends_stops_holding_the_old_task_back() {
    if isolated("host::agent_execution::continuation::tests::a_follow_up_a_window_never_sends_stops_holding_the_old_task_back").is_some() {
        return;
    }
    let chat = Limited::waiting_behind_a_follow_up();
    chat.account_is_back();
    chat.assert_rests();
    let gave_way = |ago: Duration| {
        chat.continuations().continuations().gave_way_for(ago);
        chat.look_now();
    };
    gave_way(FOLLOW_UP_FIRST - Duration::from_secs(30));
    chat.assert_rests();
    gave_way(FOLLOW_UP_FIRST);
    chat.assert_goes_on_where_it_is();
}

/// The person's Start is their latest word, so it neither waits for what they
/// had lined up nor for what they line up while it is carried out.
#[test]
fn start_goes_ahead_of_what_the_person_lined_up() {
    if isolated(
        "host::agent_execution::continuation::tests::start_goes_ahead_of_what_the_person_lined_up",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::waiting_for_either(true);
    chat.started_while_accounts_are_read(|| chat.window_holds(true));
    chat.assert_goes_on_where_it_is();
}

/// Also where what they wrote since the limit had ended the wait.
#[test]
fn start_goes_ahead_of_what_the_person_wrote_since_the_limit() {
    if isolated("host::agent_execution::continuation::tests::start_goes_ahead_of_what_the_person_wrote_since_the_limit").is_some() {
        return;
    }
    let chat = Limited::waiting();
    chat.window_holds(true);
    eventually("the wait ending", || {
        chat.scan();
        chat.wait().is_none()
    });
    chat.plan(Some(LimitWaitChange::Start));
    chat.assert_goes_on_where_it_is();
}

/// The person can press Start again just as a wait ends. What is known of the
/// old one is forgotten before that can save another, so it isn't lost.
#[test]
fn no_start_is_saved_until_the_wait_before_it_is_forgotten() {
    if isolated("host::agent_execution::continuation::tests::no_start_is_saved_until_the_wait_before_it_is_forgotten").is_some() {
        return;
    }
    let mut chat = Limited::waiting();
    let (host, id) = (Arc::clone(&chat.host), chat.chat.id);
    let courier = chat.continuations();
    chat.courier = None;
    let continuations = courier.continuations();
    let registry = registry(&host).unwrap();
    // Whether `act` keeps the registry while it can't get at what is known.
    let keeps_the_registry = |act: &(dyn Fn() + Sync)| {
        std::thread::scope(|scope| {
            let state = continuations.state();
            let acting = scope.spawn(act);
            let mut kept: Option<Instant> = None;
            eventually("the registry being kept", || {
                if registry.try_lock().is_ok() {
                    kept = None;
                    return false;
                }
                kept.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(200)
            });
            drop(state);
            acting.join().unwrap();
        });
    };
    let lineage = lineage_of(&host, id).unwrap();
    let turn = Turn::of(&host, id).unwrap();
    keeps_the_registry(&|| {
        continuations
            .over(&courier, &host, lineage, Some((id, turn)))
            .unwrap();
    });
    assert!(chat.wait().is_none());
    assert!(continuations.has_ended(id, &turn));
    keeps_the_registry(&|| {
        continuations.step_waits(&courier, &host, &BTreeMap::new(), &BTreeMap::new(), now());
    });
}

/// A look that found that the person wrote can end the wait only as it read
/// it. They pressed Start before it did, so that stands.
#[test]
fn a_look_from_before_start_does_not_end_the_wait() {
    if isolated("host::agent_execution::continuation::tests::a_look_from_before_start_does_not_end_the_wait").is_some() {
        return;
    }
    let chat = Limited::waiting();
    chat.keep_here(true);
    let (id, courier) = (chat.chat.id, chat.continuations());
    let turn = Turn::of(&chat.host, id).unwrap();
    let judged = chat.wait().unwrap();
    chat.plan(Some(LimitWaitChange::Start));
    let continuations = courier.continuations();
    let over = continuations.over_as_judged(&courier, &chat.host, &judged, Some((id, turn)));
    assert_eq!(over, Ok(false));
    assert!(chat.wait().is_some());
    assert!(continuations.pressed(judged.lineage));
    assert!(!continuations.has_ended(id, &turn));
    chat.keep_here(false);
    chat.assert_goes_on_where_it_is();
}

/// The wait ends for what the person wrote just after their Start read it.
#[test]
fn start_goes_ahead_where_the_wait_it_read_has_ended() {
    if isolated("host::agent_execution::continuation::tests::start_goes_ahead_where_the_wait_it_read_has_ended").is_some() {
        return;
    }
    let chat = Limited::waiting();
    let (id, courier) = (chat.chat.id, chat.continuations());
    let turn = Turn::of(&chat.host, id).unwrap();
    let read = chat.wait().unwrap();
    let lineage = read.lineage;
    courier
        .continuations()
        .over(&courier, &chat.host, lineage, Some((id, turn)))
        .unwrap();
    assert!(chat.wait().is_none());
    let start = LimitWaitChange::Start;
    waits::wait_again(&courier, &chat.host, id, lineage, start, Some(read)).unwrap();
    chat.assert_goes_on_where_it_is();
}

/// A message that is sent, rather than held, takes a Start back.
#[test]
fn a_message_sent_after_start_comes_instead_of_the_old_task() {
    if isolated("host::agent_execution::continuation::tests::a_message_sent_after_start_comes_instead_of_the_old_task").is_some() {
        return;
    }
    let chat = Limited::waiting_for_either(false);
    chat.started_while_accounts_are_read(|| chat.prompt(chat.chat.id, "something else"));
    eventually("the wait ending", || {
        chat.scan();
        chat.wait().is_none()
    });
    let handle = chat.handle(chat.chat.id);
    eventually("the message's turn ending", || handle.is_idle());
    chat.assert_stays(2);
    assert!(chat.prompts()[1].contains("something else"));
}

/// Its window says again what it holds once it shows the next process. That is
/// nothing the person did since they pressed Start.
#[test]
fn start_goes_ahead_of_what_is_lined_up_across_a_move() {
    if isolated("host::agent_execution::continuation::tests::start_goes_ahead_of_what_is_lined_up_across_a_move").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("hold-initialize"), "").unwrap();
    });
    chat.window_holds(true);
    chat.run_out();
    chat.settled();
    chat.accounts
        .keep(&chat.accounts.other, UsageStatus::Ok, 0.0);
    chat.plan(Some(LimitWaitChange::Start));
    let courier = chat.continuations();
    let successor = || {
        let state = courier.continuations().state();
        state.moving.as_ref().and_then(|moving| moving.successor)
    };
    eventually("the next process starting", || {
        successor().is_some_and(|id| chat.host.chat_presentation().handle(id).is_some())
    });
    let successor = successor().unwrap();
    chat.show(successor);
    chat.window_holds_for(successor, true);
    // And one more, which follows the old turn too.
    chat.window_holds_for(successor, true);
    chat.arrive();
    eventually("the conversation being asked to go on", || {
        chat.prompts().len() == 2
    });
    assert!(chat.prompts()[1].contains("Continued on Work."));
    assert_eq!(chat.assert_moved(), successor);
}

/// What a person lined up for an agent goes before the run a limit stopped,
/// which goes on where no window sends anything after all.
#[test]
fn an_agents_stopped_run_waits_for_what_a_person_lined_up() {
    if isolated("host::agent_execution::continuation::tests::an_agents_stopped_run_waits_for_what_a_person_lined_up").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    agent.chat.keep_here(false);
    let successor = agent.chat.assert_moved();
    for _ in 0..3 {
        agent.chat.look_now();
        agent.chat.scan();
    }
    assert!(agent.is_held(run));
    assert_eq!(agent.chat.prompts().len(), 2);
    agent.chat.host.held_followups().clear_chat(successor);
    agent.chat.look_now();
    agent.chat.scan();
    agent.assert_succeeded(run);
    assert_eq!(agent.chat.prompts().len(), 3, "it is asked to go on once");
}

/// The same where the limit was gone again before the stop was followed. A
/// window that never sends the message doesn't leave the run waiting for good.
#[test]
fn a_held_run_no_limit_stops_any_more_waits_for_what_a_person_lined_up() {
    if isolated("host::agent_execution::continuation::tests::a_held_run_no_limit_stops_any_more_waits_for_what_a_person_lined_up").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    let chat = agent.chat.chat.id;
    let handle = agent.chat.handle(chat);
    eventually("its turn settling", || {
        handle.finished_at().is_some() && handle.takes_courier()
    });
    let held = held_runs(&agent.chat.host).unwrap();
    let stopped = held[&chat].stopped_ms;
    let look = |at| {
        let (mut held, limits) = (held.clone(), BTreeMap::new());
        Continuations::default().settle_held(&agent.chat.host, &mut held, &[], &limits, at)
    };
    let until = after(stopped, FOLLOW_UP_FIRST);
    assert_eq!(look(after(stopped, RETRY)), Some(until));
    assert!(agent.is_held(run));
    // The message is still lined up. The run goes on, rather than ending at
    // the limit it was held for.
    assert_eq!(look(until), None);
    assert!(!agent.is_held(run));
    agent.assert_succeeded(run);
    let prompts = agent.chat.prompts();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    assert!(prompts[2].contains(chat::CARRY_ON), "{prompts:?}");
}

/// A window sends what it holds at a model's limit, which another model can
/// take, and so goes first there. At the account's it waits itself.
#[test]
fn a_window_goes_first_only_where_it_would_send() {
    if isolated(
        "host::agent_execution::continuation::tests::a_window_goes_first_only_where_it_would_send",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::new();
    let id = chat.chat.id;
    chat.window_holds(true);
    let courier = chat.continuations();
    let handle = chat.handle(id);
    let wait = LimitWait::new(
        Lineage(id),
        chat.session(id),
        None,
        now(),
        None,
        Kept::default(),
        None,
    );
    let ready = |summary: Option<&str>| {
        let limit = summary.map(|summary| UsageLimit {
            summary: summary.into(),
            reset: None,
            resets_at: None,
        });
        courier
            .continuations()
            .ready(&chat.host, &wait, id, &handle, limit.as_ref(), now())
    };
    eventually("the conversation being idle", || {
        ready(Some("Claude weekly limit reached")).is_ok()
    });
    assert!(matches!(
        ready(Some("Claude Opus limit reached")),
        Err(Some(_))
    ));
    assert!(matches!(ready(None), Err(Some(_))));
}

/// The courier reads the limits before it looks at the turns they stopped. A
/// turn the person began and finished in between is not the one that ran out.
#[test]
fn a_turn_finished_since_the_limits_were_read_is_not_carried_on() {
    if isolated("host::agent_execution::continuation::tests::a_turn_finished_since_the_limits_were_read_is_not_carried_on").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out();
    let id = chat.chat.id;
    let limits = std::collections::BTreeMap::from([(
        id,
        UsageLimit {
            summary: "Claude usage limit reached".into(),
            reset: None,
            resets_at: None,
        },
    )]);
    let ran_out = Turn::of(&chat.host, id).unwrap();
    chat.prompt(id, "something else");
    let handle = chat.handle(id);
    eventually("the person's turn finishing", || {
        Turn::of(&chat.host, id) != Some(ran_out) && handle.finished_at().is_some()
    });
    chat.hold(false);
    let courier = chat.continuations();
    courier
        .continuations()
        .step(&courier, &chat.host, &limits, now());
    chat.assert_stays(2);
}

/// A pass that saw the person's window hold a message looks again once the
/// window lets go of it, not at the end of the longest wait for one.
#[test]
fn a_released_hold_lets_the_conversation_go_on_at_once() {
    if isolated("host::agent_execution::continuation::tests::a_released_hold_lets_the_conversation_go_on_at_once").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out();
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("the turn settling", || handle.finished_at().is_some());
    eventually("the stop being followed", || {
        chat.scan();
        chat.wait().is_some()
    });
    chat.hold(false);
    chat.assert_moved();
}

/// The person's own switch can end the original while a move that was not yet
/// admitted waits. What runs next is theirs, so that move opens nothing.
#[test]
fn a_move_never_admitted_reopens_nothing() {
    if isolated("host::agent_execution::continuation::tests::a_move_never_admitted_reopens_nothing")
        .is_some()
    {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out();
    let id = chat.chat.id;
    let original = chat.handle(id);
    let courier = chat.continuations();
    // Its failure is known before the turn settles and confirms the
    // conversation. A move begun on what was read until then is refused before
    // it comes to wait.
    eventually("the turn settling", || {
        original.finished_at().is_some()
            && original.takes_courier()
            && original.confirmed_session_id().is_some()
    });
    let source = chat.session(id);
    let snapshot = original.snapshot(None).unwrap();
    let turn = Turn::of(&chat.host, id).unwrap();
    courier.continuations().state().moving = Some(Moving {
        source: id,
        turn: Some(turn),
        successor: None,
        closed: false,
        ends: false,
        wrote: false,
        stopped: false,
        picked: false,
        done: Arc::default(),
    });
    // A pass that began before that can still change the wait saved below, and
    // the attempt would no longer hold the current one.
    chat.scan();
    let wait = LimitWait::new(
        Lineage(id),
        source.clone(),
        None,
        original.finished_at().unwrap(),
        None,
        Kept::of(&snapshot),
        None,
    );
    // An attempt goes on only while its wait is the one that is saved.
    let wait = with_registry(&chat.host, |registry| registry.follow_limit_stop(wait)).unwrap();
    let begin = Begin {
        wait: wait.clone(),
        live: Some((id, turn, original.clone())),
        original: true,
        limit: None,
        pressed: false,
        reread: false,
        not_before: 0,
        pick: None,
        saved: true,
    };
    let mut attempt = Attempt {
        host: &chat.host,
        continuations: courier.continuations(),
        chat: id,
        turn: Some(turn),
        wait,
        begin: &begin,
        first: None,
        reopened: None,
        mode: None,
    };
    let mut replacement = source.account_successor();
    chat.accounts
        .other
        .bind_launch(&mut replacement.launch.recipe)
        .unwrap();
    let host = Arc::clone(&chat.host);
    let closing = original.clone();
    let generation = snapshot.generation;
    let staged = std::rc::Rc::new(std::cell::Cell::new(false));
    let staging = std::rc::Rc::clone(&staged);
    REACHED.set(Some(Box::new(move |step| {
        assert_eq!(step, Reached::Staging, "it goes no further");
        staging.set(true);
        assert!(wrote(&host, id));
        closing
            .close_if_idle_for_resume(generation, Default::default())
            .unwrap();
        eventually("the original ending", || closing.is_completed());
    })));
    let outcome = attempt
        .recover(
            &source,
            &original,
            replacement,
            &chat.accounts.other,
            &Kept::of(&snapshot),
        )
        .expect_err("the person came first");
    REACHED.set(None);
    assert!(
        staged.get(),
        "refused before it waited: {:?}",
        outcome.after
    );
    assert!(outcome.successor.is_none());
    assert_eq!(chat.running(), []);
    courier.continuations().state().moving = None;
}

/// A window that can't send to a process that has ended, or one still
/// starting, keeps the message and says it holds one.
#[test]
fn a_message_a_window_could_not_send_keeps_the_conversation_from_going_on() {
    if isolated("host::agent_execution::continuation::tests::a_message_a_window_could_not_send_keeps_the_conversation_from_going_on").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("hold-initialize"), "").unwrap();
    });
    chat.run_out();
    let original = chat.handle(chat.chat.id);
    eventually("the original ending", || {
        chat.scan_unless_moving();
        original.is_completed()
    });
    process_request(
        &chat.host,
        WINDOW,
        ClientRequest::ChatHoldsFollowups {
            chat_id: chat.chat.id,
            held: true,
        },
    )
    .unwrap();
    std::fs::write(chat.root.join("initialize-release"), "").unwrap();
    chat.assert_moved();
    assert_eq!(chat.prompts().len(), 1, "it is asked nothing else");
}

/// One sent to the next process waits until that has the permission mode the
/// conversation had, and is the only one it gets.
#[test]
fn a_message_to_the_next_process_waits_for_the_settings_it_had() {
    if isolated("host::agent_execution::continuation::tests::a_message_to_the_next_process_waits_for_the_settings_it_had").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("hold-initialize"), "").unwrap();
    });
    let mode = |handle: &runtime::Handle| handle.snapshot(None).unwrap().permission_mode;
    let original = chat.handle(chat.chat.id);
    eventually("the provider becoming ready", || original.is_ready());
    chat.command(
        chat.chat.id,
        Command::SetPermissionMode {
            mode: "plan".into(),
        },
    );
    eventually("the mode changing", || {
        mode(&original).as_deref() == Some("plan")
    });
    chat.run_out();
    eventually("the original ending", || {
        chat.scan_unless_moving();
        original.is_completed()
    });
    let courier = chat.continuations();
    let moving = |look: &dyn Fn(&Moving) -> bool| {
        courier
            .continuations()
            .state()
            .moving
            .as_ref()
            .is_some_and(look)
    };
    let successor = courier
        .continuations()
        .state()
        .moving
        .as_ref()
        .and_then(|moving| moving.successor)
        .expect("the conversation is moving");
    eventually("the next process starting", || {
        chat.host.chat_presentation().handle(successor).is_some()
    });
    let handle = chat.handle(successor);
    std::thread::scope(|scope| {
        let sent = scope.spawn(|| {
            super::super::admit_chat_input(&chat.host, successor, &handle)
                .map_err(String::from)
                .map(|work| (work, mode(&handle)))
        });
        eventually("the message waiting", || moving(&|moving| moving.wrote));
        std::fs::write(chat.root.join("initialize-release"), "").unwrap();
        let (work, mode) = sent.join().unwrap().unwrap();
        work.finish(false);
        assert_eq!(mode.as_deref(), Some("plan"));
    });
    assert_eq!(chat.assert_moved(), successor);
    assert_eq!(chat.prompts().len(), 1, "it is asked nothing else");
}

/// A move already closing the original's input off yields to a message too.
#[test]
fn a_message_waits_for_the_move_it_takes_back() {
    if isolated(
        "host::agent_execution::continuation::tests::a_message_waits_for_the_move_it_takes_back",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::new();
    let id = chat.chat.id;
    let handle = chat.handle(id);
    let courier = chat.continuations();
    courier.continuations().state().moving = Some(Moving {
        source: id,
        turn: Turn::of(&chat.host, id),
        successor: None,
        closed: false,
        ends: false,
        wrote: false,
        stopped: false,
        picked: false,
        done: Arc::default(),
    });
    chat.host
        .lock()
        .unwrap()
        .account_moves
        .insert(id, TerminalId::new());
    std::thread::scope(|scope| {
        let sent = scope.spawn(|| {
            super::super::admit_chat_input(&chat.host, id, &handle).map_err(String::from)
        });
        eventually("the move being taken back", || {
            courier
                .continuations()
                .state()
                .moving
                .as_ref()
                .is_some_and(|moving| moving.wrote)
        });
        assert!(!sent.is_finished());
        courier.continuations().state().moving = None;
        chat.host.lock().unwrap().account_moves.remove(&id);
        sent.join().unwrap().unwrap().finish(false);
    });
}

/// A window sends to a conversation whose account is out by moving it itself.
/// That takes a move of its own back as well.
#[test]
fn a_message_sent_on_another_account_takes_the_move_back() {
    if isolated("host::agent_execution::continuation::tests::a_message_sent_on_another_account_takes_the_move_back").is_some() {
        return;
    }
    let chat = Limited::new();
    let id = chat.chat.id;
    chat.hold(true);
    chat.run_out();
    let courier = chat.continuations();
    courier.continuations().state().moving = Some(Moving {
        source: id,
        turn: Turn::of(&chat.host, id),
        successor: None,
        closed: false,
        ends: false,
        wrote: false,
        stopped: false,
        picked: false,
        done: Arc::default(),
    });
    let mut state = chat.host.lock().unwrap();
    state.account_moves.insert(id, TerminalId::new());
    drop(state);
    let successor = std::thread::scope(|scope| {
        let switched = scope.spawn(|| chat.switch());
        eventually("the move being taken back", || {
            let state = courier.continuations().state();
            state.moving.as_ref().is_some_and(|moving| moving.wrote)
        });
        assert!(!switched.is_finished());
        chat.host.lock().unwrap().account_moves.remove(&id);
        courier.continuations().state().moving = None;
        switched.join().unwrap().unwrap()
    });
    chat.scan();
    let home = chat.accounts.other.resolved_home().unwrap();
    assert_eq!(
        chat.running(),
        [(successor, home.to_str().unwrap().to_owned())]
    );
    assert_eq!(chat.prompts().len(), 1, "the next word is the person's");
}

/// Once the original has closed, the window's own switch comes too late. It
/// keeps the message, and the conversation waits for it where it arrives.
#[test]
fn a_message_sent_on_another_account_between_the_two_processes_comes_first() {
    if isolated("host::agent_execution::continuation::tests::a_message_sent_on_another_account_between_the_two_processes_comes_first").is_some() {
        return;
    }
    let chat = Limited::between_processes();
    let refused = chat.switch().expect_err("its process has ended");
    assert_eq!(refused.code, ProtocolErrorCode::NotAdmitted);
    assert_eq!(refused.message, super::super::CHANGING_ACCOUNTS);
    chat.arrive();
    chat.assert_moved();
    assert_eq!(chat.prompts().len(), 1, "it is asked nothing else");
}

/// The settings that count are those the conversation has when it moves.
#[test]
fn settings_changed_while_an_account_is_chosen_come_along() {
    if isolated("host::agent_execution::continuation::tests::settings_changed_while_an_account_is_chosen_come_along").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out();
    let gate = Arc::clone(&chat.host.lock().unwrap().control_gate);
    let exclusive = gate.exclusive();
    let courier = chat.release_while_nothing_is_admitted();
    eventually("the move beginning", || courier.continuations().moving());
    // The window's own command would wait for admission.
    chat.choose_mode_unadmitted("plan");
    let mode = |handle: &runtime::Handle| handle.snapshot(None).unwrap().permission_mode;
    drop(exclusive);
    let successor = chat.assert_moved();
    eventually("the conversation being asked to go on", || {
        chat.prompts().len() == 2
    });
    assert_eq!(mode(&chat.handle(successor)).as_deref(), Some("plan"));
}

/// Nor is a mode chosen meanwhile undone where the conversation stays on its
/// account.
#[test]
fn a_mode_chosen_while_no_account_has_room_holds() {
    if isolated(
        "host::agent_execution::continuation::tests::a_mode_chosen_while_no_account_has_room_holds",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    chat.run_out();
    chat.settled();
    chat.started_while_accounts_are_read(|| chat.choose_mode(chat.chat.id, "plan"));
    chat.assert_goes_on_where_it_is();
    let mode = chat.handle(chat.chat.id).permission_mode();
    assert_eq!(mode.as_deref(), Some("plan"));
}

#[test]
fn a_mode_chosen_while_an_agents_run_starts_holds() {
    if isolated("host::agent_execution::continuation::tests::a_mode_chosen_while_an_agents_run_starts_holds").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    let run = agent.waiting_run();
    let chat = &agent.chat;
    // The window's own command would take the agent over.
    chat.started_while_accounts_are_read(|| chat.choose_mode_unadmitted("plan"));
    let ended = run_ended(&chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    assert_eq!(chat.prompts().len(), 3);
    let mode = chat.handle(chat.chat.id).permission_mode();
    assert_eq!(mode.as_deref(), Some("plan"));
}

/// A mode its provider refused leaves the one the conversation had.
#[test]
fn a_refused_mode_leaves_the_one_that_was_kept() {
    if isolated(
        "host::agent_execution::continuation::tests::a_refused_mode_leaves_the_one_that_was_kept",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::waiting();
    let kept = || {
        let wait = chat.wait().unwrap();
        (wait.kept.permission_mode, wait.mode_chosen)
    };
    let before = kept();
    let choose = |mode| choosing_mode(&chat.host, chat.chat.id, mode);
    let choosing = choose("plan").unwrap();
    assert_eq!(kept(), (Some("plan".into()), true));
    assert_eq!(
        choose("acceptEdits").err().as_deref(),
        Some(SETTINGS_ON_THE_WAY),
        "one choice is made at a time"
    );
    choosing.refused(&chat.host);
    assert_eq!(kept(), before);
}

/// One that waits must not go on later in a mode the person took back.
#[test]
fn a_mode_that_cannot_be_saved_is_refused() {
    if isolated(
        "host::agent_execution::continuation::tests::a_mode_that_cannot_be_saved_is_refused",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::waiting();
    let id = chat.chat.id;
    let conversation = chat.wait().unwrap().session.launch.session_id.unwrap();
    owed_modes::owe(&chat.host, &conversation, Some("acceptEdits")).unwrap();
    let saves = |allowed: bool| {
        let change = if allowed {
            "DROP TRIGGER full"
        } else {
            "CREATE TRIGGER full BEFORE UPDATE ON chat_limit_waits
             BEGIN SELECT RAISE(ABORT, 'disk full'); END"
        };
        let database = rusqlite::Connection::open(chat.root.join("registry.sqlite3")).unwrap();
        database.execute_batch(change).unwrap();
    };
    let kept = chat.wait().unwrap().kept;
    saves(false);
    let choose = Command::SetPermissionMode {
        mode: "plan".into(),
    };
    let refused = process_request(
        &chat.host,
        WINDOW,
        ClientRequest::ChatCommand {
            chat_id: id,
            command: choose,
        },
    )
    .map(drop)
    .unwrap_err();
    saves(true);
    assert_eq!(refused.message, MODE_NOT_SAVED);
    assert_eq!(chat.wait().unwrap().kept, kept);
    let owed = chat.host.services().owed_modes().get(&conversation);
    assert_eq!(owed.as_deref(), Some("acceptEdits"), "the choice is undone");
    assert_eq!(chat.modes_given(), [""; 0]);
}

/// Nor is it undone in a process that was opened since the limit stopped the
/// conversation, not even until the next look.
#[test]
fn a_mode_chosen_after_a_reboot_while_accounts_are_read_holds() {
    if isolated("host::agent_execution::continuation::tests::a_mode_chosen_after_a_reboot_while_accounts_are_read_holds").is_some() {
        return;
    }
    let chat = Limited::waiting_for_any_over_a_reboot();
    let session = chat.wait().unwrap().session;
    let opened = resume::reopen(&chat.host, &session, resume::Basis::Prompt)
        .unwrap()
        .session
        .id;
    assert_eq!(opened, chat.chat.id, "a direct process keeps its ID");
    chat.show(opened);
    chat.started_while_accounts_are_read(|| chat.choose_mode(opened, "plan"));
    chat.assert_goes_on_where_it_is();
    assert_eq!(chat.modes_given(), ["plan"], "it is given no older one");
}

/// Nor in one that is only opened after the choice.
#[test]
fn a_mode_chosen_before_the_conversation_is_opened_holds() {
    if isolated("host::agent_execution::continuation::tests::a_mode_chosen_before_the_conversation_is_opened_holds").is_some() {
        return;
    }
    let chat = Limited::waiting_for_any_over_a_reboot();
    chat.started_while_accounts_are_read(|| {
        drop(choosing_mode(&chat.host, chat.chat.id, "plan").unwrap());
    });
    chat.assert_goes_on_where_it_is();
    assert_eq!(chat.modes_given(), ["plan"]);
}

/// While the conversation is opened to go on, the person learns that it takes
/// no other mode yet, and it takes one once it goes on.
#[test]
fn a_mode_chosen_while_the_conversation_is_opened_is_refused_until_it_goes_on() {
    if isolated("host::agent_execution::continuation::tests::a_mode_chosen_while_the_conversation_is_opened_is_refused_until_it_goes_on").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    let id = chat.chat.id;
    chat.change_wait(|wait| wait.kept.permission_mode = Some("acceptEdits".into()));
    std::fs::write(chat.root.join("hold-initialize"), "").unwrap();
    chat.account_is_back();
    chat.continuations().wake();
    eventually("the conversation being opened", || {
        chat.host.chat_presentation().handle(id).is_some()
    });
    assert_eq!(
        choosing_mode(&chat.host, id, "plan").err().as_deref(),
        Some(SETTINGS_ON_THE_WAY)
    );
    chat.arrive();
    chat.assert_goes_on_where_it_is();
    assert_eq!(chat.modes_given(), ["acceptEdits"]);
    chat.show(id);
    chat.choose_mode(id, "plan");
    assert_eq!(chat.modes_given(), ["acceptEdits", "plan"]);
}

/// A mode chosen once a conversation is still owed an older one takes its
/// place, also while an attempt looks for an account.
#[test]
fn a_mode_chosen_while_accounts_are_read_is_the_one_owed() {
    if isolated("host::agent_execution::continuation::tests::a_mode_chosen_while_accounts_are_read_is_the_one_owed").is_some() {
        return;
    }
    let chat = Limited::waiting_for_any_over_a_reboot();
    let session = chat.wait().unwrap().session;
    let conversation = session.launch.session_id.clone().unwrap();
    resume::reopen(&chat.host, &session, resume::Basis::Prompt).unwrap();
    chat.show(chat.chat.id);
    owed_modes::owe(&chat.host, &conversation, Some("acceptEdits")).unwrap();
    let owed = || {
        with_registry(&chat.host, |registry| registry.owed_modes())
            .unwrap()
            .remove(&conversation)
    };
    chat.started_while_accounts_are_read(|| {
        drop(choosing_mode(&chat.host, chat.chat.id, "plan").unwrap());
        assert_eq!(owed().as_deref(), Some("plan"));
    });
    chat.assert_goes_on_where_it_is();
    assert_eq!(chat.modes_given(), ["plan"]);
    assert_eq!(owed(), None);
}

/// An account that can't run the conversation leaves it where it was.
#[test]
fn a_move_that_fails_reopens_the_conversation_where_it_was() {
    if isolated("host::agent_execution::continuation::tests::a_move_that_fails_reopens_the_conversation_where_it_was").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("refuse-start"), "").unwrap();
    });
    chat.run_out_with_history();
    chat.fails_for_good();
    let home = chat.accounts.default.resolved_home().unwrap();
    let running = chat.running();
    assert_eq!(running.len(), 1, "{running:?}");
    assert_eq!(running[0].1, home.to_str().unwrap());
    assert_eq!(chat.prompts().len(), 1);
    let Accounts { default, other, .. } = &chat.accounts;
    assert_eq!(
        (chat.starts(default), chat.starts(other)),
        (3, 2),
        "no account but the failed one has room, so it is tried again"
    );
}

/// What kept the other account from running it can pass.
#[test]
fn a_move_that_failed_is_made_again() {
    if isolated("host::agent_execution::continuation::tests::a_move_that_failed_is_made_again")
        .is_some()
    {
        return;
    }
    let refusal = |accounts: &Accounts| {
        let home = accounts.other.resolved_home().unwrap();
        home.join("refuse-start")
    };
    let chat = Limited::held("1", |accounts, _| {
        std::fs::write(refusal(accounts), "").unwrap();
    });
    // Its history lacks the message the limit refused, so nothing there tells
    // whether anyone went on. It was asked nothing all the same.
    chat.run_out();
    chat.failed_once();
    std::fs::remove_file(refusal(&chat.accounts)).unwrap();
    chat.look_now();
    eventually("the conversation being asked to go on", || {
        chat.scan();
        chat.prompts().len() == 2
    });
    assert!(chat.prompts()[1].contains("Continued on Work. Personal is out until "));
    chat.assert_moved();
    assert_eq!(chat.prompts().len(), 2, "it is asked once");
}

/// The person has an answer in the process a failed move opened again, before
/// the daemon has seen where that left the conversation. They may have
/// `pressed` for the move. Returns where they wrote.
fn answered_after_a_failed_move(pressed: bool) -> (Limited, TerminalId) {
    let refusal = |accounts: &Accounts| {
        let home = accounts.other.resolved_home().unwrap();
        home.join("refuse-start")
    };
    let chat = Limited::held("1", |accounts, _| {
        std::fs::write(refusal(accounts), "").unwrap();
    });
    chat.run_out();
    chat.failed_once();
    if pressed {
        chat.plan(Some(LimitWaitChange::Start));
        chat.failed_once();
    }
    let running = chat.running();
    let [(reopened, _)] = running.as_slice() else {
        panic!("one process runs the conversation: {running:?}");
    };
    let reopened = *reopened;
    chat.hold_unseen();
    let handle = chat.handle(reopened);
    chat.prompt(reopened, "a message of my own");
    eventually("its turn ending", || {
        chat.prompts().len() == 2 && handle.finished_at().is_some()
    });
    assert_eq!(handle.turn_generation(), 1);
    std::fs::remove_file(refusal(&chat.accounts)).unwrap();
    let courier = chat.continuations();
    courier.continuations().state().moving = None;
    for _ in 0..3 {
        chat.look_now();
        chat.scan();
    }
    assert!(!courier.continuations().moving());
    let moves = if pressed { 2 } else { 1 };
    assert_eq!(chat.starts(&chat.accounts.other), moves, "it stays there");
    let prompts = chat.prompts();
    assert_eq!(prompts.len(), 2, "it is asked nothing: {prompts:?}");
    (chat, reopened)
}

/// It isn't asked to go on after that.
#[test]
fn a_conversation_answered_before_a_failed_move_is_looked_at_is_not_asked() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_answered_before_a_failed_move_is_looked_at_is_not_asked").is_some() {
        return;
    }
    answered_after_a_failed_move(false);
}

/// What they pressed was for the turn the limit stopped. Pressing again, after
/// a turn of their own, has the conversation go on.
#[test]
fn a_press_before_an_answer_of_their_own_is_not_acted_on_but_one_after_is() {
    if isolated("host::agent_execution::continuation::tests::a_press_before_an_answer_of_their_own_is_not_acted_on_but_one_after_is").is_some() {
        return;
    }
    let (chat, reopened) = answered_after_a_failed_move(true);
    assert_eq!(chat.plan(None), Some(LimitWaitState::Unsure));
    chat.hold_unseen();
    chat.plan(Some(LimitWaitChange::Start));
    assert!(Turn::of(&chat.host, reopened).unwrap().number > 0);
    chat.continuations().continuations().state().moving = None;
    chat.look_now();
    eventually("the conversation being asked to go on", || {
        chat.scan();
        chat.prompts().len() == 3
    });
    assert!(chat.prompts()[2].contains(chat::CONTINUE_PAST_LIMIT));
}

/// The person was told when it goes on. An account that has room before then,
/// and can't run it, doesn't end that.
#[test]
fn a_waiting_conversation_keeps_its_time_where_moves_fail_before_it() {
    if isolated("host::agent_execution::continuation::tests::a_waiting_conversation_keeps_its_time_where_moves_fail_before_it").is_some() {
        return;
    }
    let refusal = |accounts: &Accounts| {
        let home = accounts.other.resolved_home().unwrap();
        home.join("refuse-start")
    };
    let chat = Limited::held("1", |accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
        std::fs::write(refusal(accounts), "").unwrap();
    });
    chat.run_out();
    chat.settled();
    let until = chat.wait().unwrap().until_ms();
    assert!(until.is_some_and(|until| until > now()));
    let Accounts { other, .. } = &chat.accounts;
    chat.accounts.keep(other, UsageStatus::Ok, 0.0);
    chat.look_now();
    chat.failed_once();
    let courier = chat.continuations();
    for followed in courier.continuations().state().waits.values_mut() {
        followed.nearly_given_up();
    }
    chat.look_now();
    // The last attempt leaves one on record.
    chat.failed_once();
    assert_eq!(chat.starts(other), 2);
    assert_eq!(chat.plan(None), Some(LimitWaitState::Waiting));
    assert_eq!(chat.wait().unwrap().until_ms(), until);
    let next = {
        let state = courier.continuations().state();
        state.waits.values().next().unwrap().next_look()
    };
    assert!(next > until, "it isn't tried again before then");
    for _ in 0..3 {
        chat.scan();
    }
    assert_eq!(chat.starts(other), 2);
    assert_eq!(chat.plan(None), Some(LimitWaitState::Waiting));
    assert_eq!(chat.prompts().len(), 1);

    std::fs::remove_file(refusal(&chat.accounts)).unwrap();
    chat.look_now();
    eventually("the conversation being asked to go on", || {
        chat.scan();
        chat.prompts().len() == 2
    });
    chat.assert_moved();
}

/// A message the person writes while a move fails comes instead of what was
/// stopped, so no other attempt goes on over it.
#[test]
fn a_message_written_while_a_move_fails_leaves_the_next_word_to_the_person() {
    if isolated("host::agent_execution::continuation::tests::a_message_written_while_a_move_fails_leaves_the_next_word_to_the_person").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("hold-initialize"), "").unwrap();
        std::fs::write(home.join("end-at-mode"), "").unwrap();
    });
    chat.choose_mode(chat.chat.id, "plan");
    chat.run_out_with_history();
    let original = chat.handle(chat.chat.id);
    eventually("the original ending", || {
        chat.scan_unless_moving();
        original.is_completed()
    });
    chat.window_holds(true);
    chat.arrive();
    eventually("the move ending", || {
        !chat.continuations().continuations().moving()
    });
    assert_eq!(chat.wait(), None, "it is not tried again");
    assert_eq!(chat.starts(&chat.accounts.other), 1);
    assert_eq!(chat.prompts().len(), 1);
}

/// Someone can choose another account for the project while one is found for
/// its conversation, which then stays with theirs.
#[test]
fn an_account_chosen_for_the_project_during_the_choice_keeps_the_conversation() {
    if isolated("host::agent_execution::continuation::tests::an_account_chosen_for_the_project_during_the_choice_keeps_the_conversation").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.hold(true);
    chat.run_out();
    let reservations = Arc::clone(chat.host.account_reservations());
    let routing = account_selection::Routing::lock(&reservations);
    let unused = Arc::strong_count(&reservations);
    let courier = chat.release_while_nothing_is_admitted();
    eventually("an account being chosen", || {
        Arc::strong_count(&reservations) > unused
    });
    chat.accounts.edit(|registry| {
        registry.set_project_default(&chat.root.join("project"), &chat.accounts.default);
    });
    drop(routing);
    chat.settled();
    let waits_for = chat.wait().unwrap().waits_for.unwrap();
    assert!(waits_for.own, "{waits_for:?}");
    chat.assert_stays(1);
    assert_eq!(chat.starts(&chat.accounts.other), 0);
    let state = courier.continuations().state();
    assert!(state.waits.values().all(|wait| wait.failures() == 0));
}

/// A process that can't be given the permission mode the conversation had
/// takes no message, nor mail, until it has one the person chose.
#[test]
fn nothing_runs_in_the_launch_mode_where_the_one_it_had_is_refused() {
    if isolated("host::agent_execution::continuation::tests::nothing_runs_in_the_launch_mode_where_the_one_it_had_is_refused").is_some() {
        return;
    }
    let chat = Limited::held("1", |_, _| {});
    let refusal = refuse_modes(&chat.accounts.other);
    chat.choose_mode(chat.chat.id, "plan");
    chat.run_out();
    let successor = chat.assert_moved();
    let handle = chat.handle(successor);
    assert_ne!(handle.permission_mode().as_deref(), Some("plan"));
    assert_eq!(chat.prompts().len(), 1, "it is not asked to go on");
    let send = || super::super::admit_chat_input(&chat.host, successor, &handle);
    assert_eq!(
        send().map(drop).map_err(String::from),
        Err(MODE_NOT_RESTORED.into())
    );
    assert!(super::super::begin_courier_work(&chat.host, successor, &handle).is_none());
    assert_eq!(chat.prompts().len(), 1);

    // The provider can refuse that one too, after it was asked.
    chat.show(successor);
    let choose = || {
        chat.command(
            successor,
            Command::SetPermissionMode {
                mode: "acceptEdits".into(),
            },
        );
    };
    choose();
    assert_eq!(
        send().map(drop).map_err(String::from),
        Err(MODE_NOT_RESTORED.into())
    );
    assert!(super::super::begin_courier_work(&chat.host, successor, &handle).is_none());

    std::fs::remove_file(refusal).unwrap();
    choose();
    let work = send().map_err(String::from).unwrap();
    assert_eq!(handle.permission_mode().as_deref(), Some("acceptEdits"));
    work.finish(false);
    super::super::begin_courier_work(&chat.host, successor, &handle)
        .unwrap()
        .finish(false);
}

/// One reopened under its own account gets the mode back too, with the next
/// message where it could not be set before.
#[test]
fn a_conversation_reopened_after_a_failed_move_has_the_mode_it_had() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_reopened_after_a_failed_move_has_the_mode_it_had").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("refuse-start"), "").unwrap();
    });
    chat.choose_mode(chat.chat.id, "plan");
    let refusal = refuse_modes(&chat.accounts.default);
    let left = Turn::of(&chat.host, chat.chat.id).unwrap();
    chat.run_out_with_history();
    chat.fails_for_good();
    let running = chat.running();
    let [(reopened, _)] = running.as_slice() else {
        panic!("one process runs the conversation: {running:?}");
    };
    assert_eq!(*reopened, chat.chat.id, "a direct process keeps its ID");
    let handle = chat.handle(*reopened);
    assert_ne!(handle.permission_mode().as_deref(), Some("plan"));
    // While the move still ends, mail for that ID is no longer for the process
    // that had the mode.
    let courier = chat.continuations();
    let moving = |moving| courier.continuations().state().moving = moving;
    moving(Some(Moving {
        source: *reopened,
        turn: Some(left),
        successor: None,
        closed: false,
        ends: false,
        wrote: false,
        stopped: false,
        picked: false,
        done: Arc::default(),
    }));
    assert!(super::super::begin_courier_work(&chat.host, *reopened, &handle).is_none());
    moving(None);
    std::fs::remove_file(refusal).unwrap();
    let work = super::super::admit_chat_input(&chat.host, *reopened, &handle)
        .map_err(String::from)
        .unwrap();
    assert_eq!(handle.permission_mode().as_deref(), Some("plan"));
    work.finish(false);
    assert_eq!(chat.prompts().len(), 1);
}

/// A provider under `account` changes no permission mode while this is there.
fn refuse_modes(account: &Account) -> PathBuf {
    let refusal = account.resolved_home().unwrap().join("refuse-setting");
    std::fs::write(&refusal, "set_permission_mode").unwrap();
    refusal
}

impl Limited {
    fn choose_mode(&self, chat: TerminalId, mode: &str) {
        let handle = self.handle(chat);
        eventually("the provider becoming ready", || handle.is_ready());
        self.command(chat, Command::SetPermissionMode { mode: mode.into() });
        eventually("the mode changing", || {
            handle.permission_mode().as_deref() == Some(mode)
        });
    }

    /// Every permission mode a provider was given, in that order.
    fn modes_given(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.join("permission-modes"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Waits for either account over a restart of the computer, and keeps a
    /// mode its next process does not start in.
    fn waiting_for_any_over_a_reboot() -> Self {
        let chat = Self::held("1", |accounts, _| {
            accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
        });
        chat.run_out();
        chat.settled();
        let chat = chat.over_a_reboot(&[]);
        chat.change_wait(|wait| wait.kept.permission_mode = Some("acceptEdits".into()));
        chat
    }

    /// The person chooses `mode`, past what admits a window's command.
    fn choose_mode_unadmitted(&self, mode: &str) {
        let handle = self.handle(self.chat.id);
        let choosing = choosing_mode(&self.host, self.chat.id, mode).unwrap();
        handle
            .try_command(Command::SetPermissionMode { mode: mode.into() })
            .map_err(String::from)
            .unwrap();
        drop(choosing);
        eventually("the mode changing", || {
            handle.permission_mode().as_deref() == Some(mode)
        });
    }

    /// The person has the conversation start now, and does `meanwhile` while
    /// the daemon looks for an account, which it does only where it may choose
    /// another.
    fn started_while_accounts_are_read(&self, meanwhile: impl FnOnce()) {
        let reservations = Arc::clone(self.host.account_reservations());
        let routing = account_selection::Routing::lock(&reservations);
        let unused = Arc::strong_count(&reservations);
        self.plan(Some(LimitWaitChange::Start));
        eventually("an account being chosen", || {
            Arc::strong_count(&reservations) > unused
        });
        meanwhile();
        drop(routing);
    }

    fn scan_unless_moving(&self) {
        if !self.continuations().continuations().moving() {
            self.scan();
        }
    }
}

/// An agent someone asked for, whose account runs out during its second run.
struct LimitedAgent {
    chat: Limited,
    agent: AgentId,
}

impl LimitedAgent {
    /// Its first run ends well under the reader's default account, or under
    /// `account` where its owner named one.
    fn new(prepare: impl FnOnce(&Accounts, &mut Submit)) -> Self {
        let (host, mut request, root, accounts) = Limited::installation();
        // Out only once the agent is under way there.
        accounts.keep(&accounts.default, UsageStatus::Ok, 0.9);
        prepare(&accounts, &mut request);
        let courier = Some(Courier::start(&host).unwrap());
        let run = submitted(&host, request);
        assert_eq!(run_ended(&host, run.id).state, RunState::Succeeded);
        let agent = run.agent;
        let id = session(&host, agent);
        let chat = {
            let mut state = host.lock().unwrap();
            let record = state.chats.get_mut(&id).unwrap();
            // A window shows it.
            record.stream().subscribers.insert(WINDOW, false);
            record.current_session()
        };
        accounts.keep(&accounts.default, UsageStatus::Limited, 1.0);
        let chat = Limited {
            host,
            root,
            accounts,
            chat,
            conversation: OnceLock::new(),
            courier,
        };
        let history = chat.history(&chat.accounts.default);
        std::fs::create_dir_all(history.parent().unwrap()).unwrap();
        std::fs::write(history, "{}\n").unwrap();
        Self { chat, agent }
    }

    fn submit(&self, prompt: &str) -> RunId {
        submitted(&self.chat.host, follow_up(self.agent, prompt)).id
    }

    /// Runs out, and holds the decision about it back.
    fn stopped_and_undecided(&self) -> RunId {
        self.chat.hold(true);
        let run = self.submit("USAGE_LIMIT");
        eventually("the run being held", || self.is_held(run));
        run
    }

    /// Runs out with no account to go on under.
    fn waiting_run(&self) -> RunId {
        let run = self.submit("USAGE_LIMIT");
        eventually("the run waiting", || {
            self.chat.scan();
            // The wait is written before the look for an account that found
            // none is over, and until then nobody can have it start.
            !self.chat.continuations().continuations().moving()
                && self
                    .chat
                    .wait()
                    .is_some_and(|wait| wait.run == Some(run) && wait.waits_for.is_some())
        });
        assert!(self.is_held(run));
        run
    }

    /// It waits as an automation's run does that lost its connection, and is
    /// due to be asked again.
    fn lost_its_connection(&self) {
        self.chat.change_wait(|wait| {
            let due = now() - RECHECK.as_millis() as u64;
            wait.automation = Some(AutomationWait {
                cause: Cause::Connection,
                again_ms: Some(due),
            });
            let waits = wait.waits_for.as_mut().unwrap();
            (waits.own, waits.account, waits.until_ms) = (true, wait.on.clone(), Some(due));
        });
    }

    /// Begins a turn that stays open, and has Claude keep what it said and
    /// used in it so far.
    fn at_work(&self) -> RunId {
        let run = self.submit("HOLD_UNTIL_INTERRUPT");
        eventually("the turn beginning", || {
            self.chat.root.join("turn-open").exists()
        });
        eventually("the turn being recorded", || {
            let state = self.registry(|registry| registry.agent_run(run).unwrap().state);
            state == RunState::Running
        });
        self.chat.keep_history(&[]);
        let uuid = |prompt: &str| {
            let frame: serde_json::Value = serde_json::from_str(prompt).unwrap();
            frame["uuid"].clone()
        };
        let prompts = self.chat.prompts();
        let path = self.chat.history(&self.chat.accounts.default);
        let conversation = path.file_stem().unwrap().to_str().unwrap();
        let mut rows = std::fs::read_to_string(&path).unwrap();
        for row in [
            serde_json::json!({
                "type": "user", "sessionId": conversation,
                "uuid": uuid(&prompts[1]), "parentUuid": uuid(&prompts[0]),
                "timestamp": "2026-11-01T00:00:01.000Z",
                "message": {"role": "user", "content": "HOLD_UNTIL_INTERRUPT"},
            }),
            serde_json::json!({
                "type": "assistant", "sessionId": conversation,
                "uuid": uuid::Uuid::new_v4(), "parentUuid": uuid(&prompts[1]),
                "timestamp": "2026-11-01T00:00:02.000Z",
                "message": {
                    "id": "cut", "role": "assistant", "model": "claude-opus-5-6",
                    "content": [{"type": "text", "text": "Read the code."}],
                    "usage": {"input_tokens": 20, "output_tokens": 5},
                },
            }),
        ] {
            rows.push_str(&format!("{row}\n"));
        }
        std::fs::write(path, rows).unwrap();
        run
    }

    /// The run has what it did before it was cut off, once, and after.
    fn assert_reports_all(&self, run: RunId) {
        let ended = run_ended(&self.chat.host, run);
        assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
        let result = ended.result;
        assert_eq!(result.text, "Read the code.\n\nSERVICE_RESULT_1");
        let usage = (result.usage.input_tokens, result.usage.output_tokens);
        assert_eq!(usage, (27, 8));
    }

    /// Names the conversation in the agent's record, as a retained provider's
    /// does. The pane of a console can't.
    fn name_conversation(&self) {
        with_registry(&self.chat.host, |registry| {
            let bound = registry.agent(self.agent)?.session;
            let named = HostedSession::Chat(self.chat.chat.clone());
            registry
                .bind_agent(self.agent, bound.as_ref(), named)
                .map(drop)
        })
        .unwrap();
    }

    fn interrupt(&self) {
        interrupt(&self.chat.host, self.agent);
    }

    /// The person removes the account its conversation has.
    fn remove_account(&self) {
        self.chat.remove_account();
    }

    /// When a listing says the agent can work again.
    fn limited_until(&self) -> Option<i64> {
        self.listed_limit().resets_at
    }

    /// The limit a listing says the agent is stopped at.
    fn listed_limit(&self) -> UsageLimit {
        let listing = super::super::directory::sessions(
            &self.chat.host,
            &Authority::default(),
            crate::agent_execution::directory::Scope::All,
        )
        .unwrap();
        let mut members = listing.sessions.into_iter();
        members
            .find_map(|member| {
                let agent = member.session.delegation.as_ref()?.agent;
                (agent == self.agent).then_some(member.limit)
            })
            .expect("the agent is listed")
            .expect("a limit stops it")
    }

    /// Whether a held run can be sent on, as where the disk is full it can't.
    fn takes_prompts(&self, takes: bool) {
        let change = if takes {
            "DROP TRIGGER full"
        } else {
            "CREATE TRIGGER full BEFORE UPDATE OF prompt ON agent_run_limits
             WHEN NEW.prompt IS NOT NULL
             BEGIN SELECT RAISE(ABORT, 'disk full'); END"
        };
        let database = rusqlite::Connection::open(self.chat.root.join("registry.sqlite3")).unwrap();
        database.execute_batch(change).unwrap();
    }

    /// The run ended well under the other account, asked once and told why it
    /// went there.
    fn assert_said_it_moved(&self, run: RunId) {
        let ended = run_ended(&self.chat.host, run);
        assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
        self.chat.assert_moved();
        let prompts = self.chat.prompts();
        let [_, _, on] = prompts.as_slice() else {
            panic!("it is asked once: {prompts:?}");
        };
        assert!(
            on.contains("Continued on Work. Personal is out until "),
            "{on}"
        );
    }

    fn is_held(&self, run: RunId) -> bool {
        self.registry(|registry| registry.agent_run_is_held(run).unwrap())
    }

    fn registry<T>(&self, read: impl FnOnce(&crate::host::model::Registry) -> T) -> T {
        read(&registry(&self.chat.host).unwrap().lock().unwrap())
    }

    /// Its owner learns that the limit stopped the run, which was asked
    /// nothing more.
    fn assert_failed_at_the_limit(&self, run: RunId) {
        let ended = run_ended(&self.chat.host, run);
        assert_eq!(ended.state, RunState::Failed, "{ended:?}");
        let said = ended.result.diagnostic.unwrap();
        assert!(said.contains("hit your weekly limit"), "{said}");
        assert_eq!(self.chat.prompts().len(), 2);
    }
}

/// A conversation on its way to `successor`, which has yet to be given the
/// settings it had.
fn moving_to(successor: TerminalId) -> Moving {
    Moving {
        source: TerminalId::new(),
        turn: None,
        successor: Some(successor),
        closed: false,
        ends: false,
        wrote: false,
        stopped: false,
        picked: false,
        done: Arc::default(),
    }
}

fn interrupt(host: &SharedHost, agent: AgentId) {
    let reply = process(
        host,
        Authority::default(),
        Operation::Control {
            agent,
            command: Control::Interrupt {
                including_subagents: false,
            },
        },
    )
    .unwrap();
    assert!(matches!(reply, Reply::Requests(requests) if requests.is_empty()));
}

fn follow_up(agent: AgentId, prompt: &str) -> Submit {
    Submit {
        name: None,
        destination: Destination::Existing(agent),
        prompt: prompt.into(),
        idempotency_key: prompt.into(),
    }
}

fn submitted(host: &SharedHost, request: Submit) -> Run {
    super::super::submit(host, &Authority::default(), request)
        .unwrap()
        .run
}

fn session(host: &SharedHost, agent: AgentId) -> TerminalId {
    let registry = registry(host).unwrap();
    let agent = registry.lock().unwrap().agent(agent).unwrap();
    agent.session.unwrap().id()
}

/// The computer shuts down while the agent works. It goes on as the same run
/// once cagents runs again, looks at what it had done first, and has the
/// permission mode it had by then.
#[test]
fn an_agent_cut_off_by_a_reboot_goes_on_with_what_it_had() {
    if isolated("host::agent_execution::continuation::tests::an_agent_cut_off_by_a_reboot_goes_on_with_what_it_had").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let accounts = &agent.chat.accounts;
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    // Choosing it in a window would take the agent over from its owner.
    agent.chat.choose_mode_unadmitted("plan");
    let run = agent.at_work();
    // What names the conversation once its process is gone.
    agent.chat.save_pane(agent.chat.session(agent.chat.chat.id));
    // Its mode is read from it too, as an approved plan changes that as well.
    with_registry(&agent.chat.host, |registry| {
        registry.choose_agent_mode(agent.agent, None)
    })
    .unwrap();
    keep_modes(&agent.chat.host);
    // The next look must not find it before the daemon is gone.
    agent.chat.courier = None;
    cut_off_at_exit(&agent.chat.host);
    agent.chat.reboot();

    agent.assert_reports_all(run);
    let prompts = agent.chat.prompts();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    assert!(prompts[2].contains(chat::CONTINUE_AFTER_CUT), "{prompts:?}");
    assert!(prompts[2].contains("(attempt 1 of 3)"), "{prompts:?}");
    let opened = agent.chat.handle(session(&agent.chat.host, agent.agent));
    assert_eq!(opened.permission_mode().as_deref(), Some("plan"));
}

/// Its owner still learns what it had done where its conversation can't be
/// opened again.
#[test]
fn an_agent_cut_off_that_cannot_be_reopened_reports_what_it_did() {
    if isolated("host::agent_execution::continuation::tests::an_agent_cut_off_that_cannot_be_reopened_reports_what_it_did").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let accounts = &agent.chat.accounts;
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    let run = agent.at_work();
    agent.name_conversation();
    let home = accounts.default.resolved_home().unwrap();
    std::fs::write(home.join("refuse-start"), "").unwrap();
    // The next look must not find it before the daemon is gone.
    agent.chat.courier = None;
    cut_off_at_exit(&agent.chat.host);
    let starts = || {
        let root = std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap();
        let starts = std::fs::read_to_string(Path::new(&root).join("directories"));
        starts.unwrap().lines().count()
    };
    let before = starts();
    agent.chat.reboot();

    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Interrupted, "{ended:?}");
    let reason = ended.result.diagnostic.as_deref().unwrap_or_default();
    assert!(
        reason.contains("cagents could not carry it on: "),
        "{reason}"
    );
    // An attempt starts no provider while the one before still holds the
    // conversation, so how many get that far depends on when it lets go.
    let tried = starts() - before;
    assert!((1..=5).contains(&tried), "{tried} providers were started");
    assert_eq!(ended.result.text, "Read the code.");
    assert_eq!(ended.result.usage.output_tokens, 5);
    assert_eq!(agent.chat.prompts().len(), 2, "it is asked nothing more");
}

/// What a person says to an agent whose run was cut off, and what it answers
/// them, are not the run's. Its owner has what it did before.
#[test]
fn a_person_who_takes_over_a_cut_off_agent_leaves_the_run_its_own_words() {
    if isolated("host::agent_execution::continuation::tests::a_person_who_takes_over_a_cut_off_agent_leaves_the_run_its_own_words").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let run = agent.at_work();
    // Nothing has the run go on before the person writes.
    agent.chat.courier = None;
    let host = &agent.chat.host;
    cut_off_at_exit(host);
    let waits = agent.registry(|registry| registry.uncounted_cut_run(agent.agent).unwrap());
    assert_eq!(waits, Some(run));

    let path = agent.chat.history(&agent.chat.accounts.default);
    let request = ClientRequest::ChatCommand {
        chat_id: agent.chat.chat.id,
        command: Command::Prompt {
            text: "Are you there?".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        },
    };
    let answered = super::super::interactive(host, WINDOW, request, |_| {
        let asked = uuid::Uuid::new_v4();
        let mut rows = std::fs::read_to_string(&path).unwrap();
        for row in [
            serde_json::json!({
                "type": "user", "uuid": asked, "parentUuid": null,
                "timestamp": "2026-11-01T00:00:03.000Z",
                "message": {"role": "user", "content": "Are you there?"},
            }),
            serde_json::json!({
                "type": "assistant", "uuid": uuid::Uuid::new_v4(), "parentUuid": asked,
                "timestamp": "2026-11-01T00:00:04.000Z",
                "message": {
                    "id": "theirs", "role": "assistant", "model": "claude-opus-5-6",
                    "content": [{"type": "text", "text": "Yes, I am."}],
                    "usage": {"input_tokens": 300, "output_tokens": 70},
                },
            }),
        ] {
            rows.push_str(&format!("{row}\n"));
        }
        std::fs::write(&path, rows).unwrap();
        Ok(ServerResponse::Accepted)
    });
    assert!(
        matches!(answered, Ok(ServerResponse::Accepted)),
        "{answered:?}"
    );

    let accepted = agent.registry(|registry| Accepted {
        agent: registry.agent(agent.agent).unwrap(),
        run: registry.agent_run(run).unwrap(),
        created: true,
    });
    assert_eq!(accepted.run.state, RunState::Accepted);
    let why = "a person took this agent over";
    super::super::fail_dispatch(host, &accepted, RunState::Interrupted, why.into());
    let ended = agent.registry(|registry| registry.agent_run(run).unwrap());
    assert_eq!(ended.state, RunState::Interrupted, "{ended:?}");
    assert_eq!(ended.result.text, "Read the code.");
    let usage = &ended.result.usage;
    assert_eq!((usage.input_tokens, usage.output_tokens), (20, 5));
}

/// Nor does the message wait on a transcript nobody can read.
#[test]
fn a_person_takes_over_a_cut_off_agent_whose_transcript_is_gone() {
    if isolated("host::agent_execution::continuation::tests::a_person_takes_over_a_cut_off_agent_whose_transcript_is_gone").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let run = agent.at_work();
    agent.chat.courier = None;
    cut_off_at_exit(&agent.chat.host);
    std::fs::remove_file(agent.chat.history(&agent.chat.accounts.default)).unwrap();

    super::super::take_over(&agent.chat.host, WINDOW, agent.chat.chat.id).unwrap();
    assert!(agent.registry(|registry| registry.agent_is_interactive(agent.agent).unwrap()));
    let waits = agent.registry(|registry| registry.agent_run(run).unwrap());
    assert_eq!(waits.state, RunState::Accepted, "{waits:?}");
}

/// One row of an event as Codex saves it.
fn codex_event(payload: serde_json::Value) -> String {
    let row = serde_json::json!({"type": "event_msg", "payload": payload});
    format!("{row}\n")
}

fn codex_finished() -> String {
    codex_event(serde_json::json!({"type": "task_complete", "last_agent_message": "Done."}))
}

/// A Codex agent's run that was cut off after it said "Done.", and the file
/// its conversation is saved in, which doesn't have the turn's end yet.
fn cut_off_codex_run() -> (SharedHost, chat::Session, RunId, PathBuf) {
    let (host, mut request, path) = fixture();
    host.lock().unwrap().register_client(WINDOW);
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Codex;
    let conversation = "01a1b0ba-e200-7000-8000-000000000002";
    let mut session = chat::fresh_session(
        Provider::Codex,
        TerminalId::new(),
        path.parent().unwrap().join("project"),
        &Account::system(Provider::Codex),
    )
    .unwrap();
    session.launch.session_id = Some(conversation.into());
    session.proof = Some(host.proof().clone());
    let run = with_registry(&host, |registry| {
        let accepted =
            registry.submit_agent(&crate::agent_execution::Origin::User, &request, now())?;
        assert!(registry.claim_agent_dispatch(&accepted, now())?);
        let bound = HostedSession::Chat(session.clone());
        registry.bind_agent(accepted.agent.id, None, bound)?;
        let started = Update::Started {
            provider_key: "codex:run".into(),
        };
        let run = accepted.run;
        registry.update_agent_run(run.id, run.revision, started, now())?;
        Ok(run.id)
    })
    .unwrap();
    cut_off_at_exit(&host);

    let home = Provider::Codex.session_root(&session.launch.recipe);
    let day = home.unwrap().join("sessions/2026/11/06");
    std::fs::create_dir_all(&day).unwrap();
    let said = serde_json::json!({"type": "response_item", "payload": {
        "type": "message", "id": "a", "role": "assistant",
        "content": [{"type": "output_text", "text": "Done."}],
    }});
    let saved = [
        codex_event(serde_json::json!({"type": "task_started"})),
        codex_event(serde_json::json!({"type": "item_completed", "item": {
            "type": "UserMessage", "id": "item", "client_id": "run", "content": [],
        }})),
        format!("{said}\n"),
    ]
    .concat();
    let rollout = day.join(format!("rollout-2026-11-06T12-00-00-{conversation}.jsonl"));
    std::fs::write(&rollout, saved).unwrap();
    (host, session, run, rollout)
}

fn append(path: &Path, rows: &str) {
    let mut saved = std::fs::read_to_string(path).unwrap();
    saved.push_str(rows);
    std::fs::write(path, saved).unwrap();
}

/// Codex saved that it had finished the turn, so its owner has the answer, as
/// they would have had if nobody had taken the agent over.
#[test]
fn a_person_who_takes_over_leaves_a_finished_codex_run_its_answer() {
    if isolated("host::agent_execution::continuation::tests::a_person_who_takes_over_leaves_a_finished_codex_run_its_answer").is_some() {
        return;
    }
    let (host, session, run, rollout) = cut_off_codex_run();
    append(&rollout, &codex_finished());

    super::super::take_over(&host, WINDOW, session.id).unwrap();
    let ended = with_registry(&host, |registry| registry.agent_run(run)).unwrap();
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    assert_eq!(ended.result.text, "Done.");
}

/// A Codex process that outlived the daemon may finish the turn after the
/// person took over, and its owner has that answer too.
#[test]
fn a_codex_run_that_finishes_after_a_person_took_over_keeps_its_answer() {
    if isolated("host::agent_execution::continuation::tests::a_codex_run_that_finishes_after_a_person_took_over_keeps_its_answer").is_some() {
        return;
    }
    let (host, session, run, rollout) = cut_off_codex_run();

    super::super::take_over(&host, WINDOW, session.id).unwrap();
    let accepted = with_registry(&host, |registry| {
        let run = registry.agent_run(run)?;
        Ok(Accepted {
            agent: registry.agent(run.agent)?,
            run,
            created: true,
        })
    })
    .unwrap();
    assert_eq!(accepted.run.state, RunState::Accepted);
    assert_eq!(accepted.run.result.text, "");

    append(&rollout, &codex_finished());
    let why = "a person took this agent over";
    super::super::fail_dispatch(&host, &accepted, RunState::Interrupted, why.into());
    let ended = with_registry(&host, |registry| registry.agent_run(run)).unwrap();
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    assert_eq!(ended.result.text, "Done.");
}

/// The console of an agent, which its pane shows.
struct Console {
    session: crate::model::TerminalSession,
    worker: crate::terminal::TerminalHandle,
}

impl LimitedAgent {
    /// As [`Self::new`], for an agent that was asked for in a terminal.
    fn in_a_terminal(prepare: impl FnOnce(&Accounts, &mut Submit)) -> (Self, Console) {
        use crate::workspace_model::{ModelEdit, views::Pane};
        let agent = Self::new(|accounts, request| {
            let root = std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap();
            install_console(Path::new(&root));
            let Destination::New(spec) = &mut request.destination else {
                unreachable!()
            };
            spec.surface = crate::agent_execution::Surface::Terminal;
            prepare(accounts, request);
        });
        with_registry(&agent.chat.host, |registry| {
            let bound = registry.agent(agent.agent)?;
            registry
                .apply(&ModelEdit::SeedView {
                    scope: bound.placement,
                    closed: Vec::new(),
                    panes: vec![Pane {
                        id: crate::model::CardId::from_uuid(agent.agent.as_uuid()),
                        title: "Agent".into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 1.0,
                        kind: crate::model::CardKind::Terminal(bound.console.unwrap()),
                        scope: None,
                    }],
                })
                .map(drop)
                .map_err(|error| error.to_string())
        })
        .unwrap();
        let console = agent.console();
        (agent, console)
    }

    /// The one console there is. It runs, belongs to the agent and to the
    /// process that has its conversation, and is what its pane shows.
    fn console(&self) -> Console {
        let bound = self.registry(|registry| registry.agent(self.agent).unwrap());
        let session = bound.console.expect("the agent has a console");
        assert_eq!(session.id, bound.session.unwrap().id());
        assert_eq!(
            self.shown(),
            crate::model::CardKind::Terminal(session.clone())
        );
        let state = self.chat.host.lock().unwrap();
        assert_eq!(state.terminals.len(), 1);
        let worker = state.terminals[&session.id].handle.clone();
        assert!(!worker.is_completed());
        assert!(state.chats[&session.id].owns_execution_console());
        Console { session, worker }
    }

    /// What the agent's pane shows.
    fn shown(&self) -> crate::model::CardKind {
        let id = crate::model::CardId::from_uuid(self.agent.as_uuid());
        self.registry(|registry| {
            let mut panes = registry.pane_view(id).unwrap().unwrap().panes;
            panes.retain(|pane| pane.id == id);
            panes.remove(0).kind
        })
    }

    fn assert_succeeded(&self, run: RunId) {
        let ended = run_ended(&self.chat.host, run);
        assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    }

    /// The computer restarts, which ends `console` with everything else.
    fn reboot(&mut self, console: &Console) {
        console.worker.shutdown().unwrap();
        self.chat.reboot();
    }
}

/// Its console ends with the process it was paired with, and the next process
/// has another where that one was.
#[test]
fn an_agent_in_a_terminal_goes_on_under_an_account_with_room() {
    if isolated_with_console_cli("host::agent_execution::continuation::tests::an_agent_in_a_terminal_goes_on_under_an_account_with_room").is_some() {
        return;
    }
    let (agent, console) = LimitedAgent::in_a_terminal(|_, _| {});
    agent.chat.choose_mode_unadmitted("plan");
    let run = agent.stopped_and_undecided();
    let original = agent.chat.handle(agent.chat.chat.id);
    agent.chat.hold(false);
    let successor = agent.chat.assert_moved();
    agent.assert_succeeded(run);
    assert_eq!(agent.chat.prompts().len(), 3, "it is asked to go on once");
    assert!(original.is_completed());
    assert!(console.worker.is_completed());
    assert_eq!(agent.console().session.id, successor);
    let mode = agent.chat.handle(successor).permission_mode();
    assert_eq!(mode.as_deref(), Some("plan"));
}

/// It keeps its console where it goes on under the account it has.
#[test]
fn an_agent_in_a_terminal_waits_while_every_account_is_out() {
    if isolated_with_console_cli("host::agent_execution::continuation::tests::an_agent_in_a_terminal_waits_while_every_account_is_out").is_some() {
        return;
    }
    let (agent, console) = LimitedAgent::in_a_terminal(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    let run = agent.waiting_run();
    assert_eq!(agent.console().session, console.session);
    agent.chat.account_is_back();
    agent.chat.scan();
    agent.assert_succeeded(run);
    agent.chat.settled();
    agent.chat.assert_stays(3);
    let kept = agent.console();
    assert_eq!(kept.session, console.session);
    assert!(kept.worker.same_worker(&console.worker));
}

/// The console it had is gone with the computer, so it opens with another.
#[test]
fn an_agent_in_a_terminal_that_waits_outlives_a_reboot() {
    if isolated_with_console_cli("host::agent_execution::continuation::tests::an_agent_in_a_terminal_that_waits_outlives_a_reboot").is_some() {
        return;
    }
    let (mut agent, console) = LimitedAgent::in_a_terminal(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    let run = agent.waiting_run();
    agent.reboot(&console);
    agent.chat.scan();
    assert!(agent.is_held(run));
    assert!(agent.chat.running().is_empty());
    let accounts = &agent.chat.accounts;
    accounts.keep(&accounts.other, UsageStatus::Ok, 0.0);
    agent.chat.look_now();
    agent.chat.scan();
    agent.assert_succeeded(run);
    assert_eq!(agent.chat.prompts().len(), 3, "it is asked to go on once");
    assert_eq!(agent.chat.running().len(), 1);
    assert_ne!(agent.console().session, console.session);
}

/// As an agent in a chat does.
#[test]
fn an_agent_in_a_terminal_cut_off_by_a_reboot_goes_on() {
    if isolated_with_console_cli("host::agent_execution::continuation::tests::an_agent_in_a_terminal_cut_off_by_a_reboot_goes_on").is_some() {
        return;
    }
    let (mut agent, console) = LimitedAgent::in_a_terminal(|_, _| {});
    let accounts = &agent.chat.accounts;
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    agent.chat.choose_mode_unadmitted("plan");
    let run = agent.at_work();
    agent.name_conversation();
    // The next daemon learns the mode it is at work with.
    keep_modes(&agent.chat.host);
    // The next look must not find it before the daemon is gone.
    agent.chat.courier = None;
    cut_off_at_exit(&agent.chat.host);
    agent.reboot(&console);

    agent.assert_reports_all(run);
    let prompts = agent.chat.prompts();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    assert!(prompts[2].contains(chat::CONTINUE_AFTER_CUT), "{prompts:?}");
    assert_eq!(agent.chat.running().len(), 1);
    let opened = agent.console();
    assert_ne!(opened.session, console.session);
    let mode = agent.chat.handle(opened.session.id).permission_mode();
    assert_eq!(mode.as_deref(), Some("plan"));
}

/// The account it went to can't run it. Until its next prompt reopens it where
/// it was, its pane shows its conversation.
#[test]
fn an_agent_in_a_terminal_whose_move_fails_has_a_console_again() {
    if isolated_with_console_cli("host::agent_execution::continuation::tests::an_agent_in_a_terminal_whose_move_fails_has_a_console_again").is_some() {
        return;
    }
    let (agent, console) = LimitedAgent::in_a_terminal(|accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("refuse-start"), "").unwrap();
    });
    let run = agent.stopped_and_undecided();
    agent.chat.hold(false);
    agent.chat.fails_for_good();
    agent.assert_failed_at_the_limit(run);
    assert!(console.worker.is_completed());
    assert!(matches!(agent.shown(), crate::model::CardKind::Chat(_)));
    let (next, start) = super::super::prompt(
        &agent.chat.host,
        &Authority::default(),
        follow_up(agent.agent, "and then this"),
        false,
    )
    .unwrap();
    assert_eq!(start, Start::Sent { resumed: true });
    agent.assert_succeeded(next.run.id);
    let opened = agent.console();
    assert!(!opened.worker.same_worker(&console.worker));
}

/// Opening it takes seconds, in which its owner can change their mind.
#[test]
fn an_interrupt_while_a_conversation_is_opened_again_stops_its_prompt() {
    if isolated("host::agent_execution::continuation::tests::an_interrupt_while_a_conversation_is_opened_again_stops_its_prompt").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    // Only the prompt opens it.
    agent.chat.courier = None;
    let accounts = &agent.chat.accounts;
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    agent.name_conversation();
    let handle = agent.chat.handle(agent.chat.chat.id);
    eventually("its process ending while idle", || {
        handle.snapshot(None).is_some_and(|idle| {
            handle.try_close_if_idle(idle.generation).ok()
                == Some(runtime::IdleCloseOutcome::Granted)
        })
    });
    assert!(handle.is_completed());

    let (host, id) = (agent.chat.host.clone(), agent.agent);
    when_reopening(move || interrupt(&host, id));
    let error = super::super::prompt(
        &agent.chat.host,
        &Authority::default(),
        follow_up(agent.agent, "never mind"),
        false,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains(super::super::WITHDRAWN), "{error}");
    let run = agent.registry(|registry| registry.latest_agent_run(agent.agent).unwrap());
    assert_eq!(run.state, RunState::Cancelled, "{run:?}");
    assert_eq!(agent.chat.running().len(), 1, "it was opened all the same");
    assert_eq!(agent.chat.prompts().len(), 1);
}

/// Its owner waits for one run, and that run is what goes on and ends. What
/// was asked of the agent after it still comes after it.
#[test]
fn an_agents_run_goes_on_under_an_account_with_room_as_the_same_run() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_goes_on_under_an_account_with_room_as_the_same_run").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    let next = agent.submit("and then this");
    agent.chat.scan();
    // Its owner asking again learns that it was sent, and sends it no more.
    let (again, start) = super::super::prompt(
        &agent.chat.host,
        &Authority::default(),
        follow_up(agent.agent, "USAGE_LIMIT"),
        false,
    )
    .unwrap();
    assert_eq!((again.run.id, again.created), (run, false));
    assert_eq!(start, Start::Sent { resumed: false });
    assert!(agent.is_held(run));
    assert_eq!(agent.chat.prompts().len(), 2);

    agent.chat.hold(false);
    let successor = agent.chat.assert_moved();
    assert_eq!(session(&agent.chat.host, agent.agent), successor);
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    assert_eq!(run_ended(&agent.chat.host, next).state, RunState::Succeeded);
    let prompts = agent.chat.prompts();
    let [_, _, on, then] = prompts.as_slice() else {
        panic!("each prompt is sent once: {prompts:?}");
    };
    assert!(
        on.contains("Continued on Work. Personal is out until ") && on.contains(chat::CARRY_ON),
        "{on}"
    );
    assert!(then.contains("and then this"), "{then}");
}

/// The accounts can't be read again, so what the other one showed long ago
/// decides, unless the wait for a reset is short.
#[test]
fn an_agents_run_goes_on_under_an_account_read_long_ago() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_goes_on_under_an_account_read_long_ago").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    agent.chat.read_long_ago(now() + 5 * 3_600_000);
    let run = agent.submit("USAGE_LIMIT");
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    agent.chat.assert_moved();
}

#[test]
fn an_agents_run_waits_for_a_near_reset_before_an_account_read_long_ago() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_waits_for_a_near_reset_before_an_account_read_long_ago").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let back = now() / 1_000 * 1_000 + 600_000;
    agent.chat.read_long_ago(back);
    agent.waiting_run();
    let waits_for = agent.chat.wait().unwrap().waits_for.unwrap();
    assert_eq!(waits_for.until_ms, Some(back));
    assert_eq!(waits_for.account, Some(agent.chat.accounts.default.id()));
}

/// The account read long ago would come first, but isn't worth the move this
/// close to the reset. The nearly spent one is, since it was read just now.
#[test]
fn an_agents_run_near_a_reset_goes_on_under_an_account_read_just_now() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_near_a_reset_goes_on_under_an_account_read_just_now").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    agent.chat.read_long_ago(now() / 1_000 * 1_000 + 600_000);
    let read_now = agent.chat.accounts.another();
    agent.chat.accounts.keep(&read_now, UsageStatus::Ok, 0.98);
    let run = agent.submit("USAGE_LIMIT");
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    let home = read_now.resolved_home().unwrap();
    let running = agent.chat.running();
    let [(_, at)] = running.as_slice() else {
        panic!("one process runs the conversation: {running:?}");
    };
    assert_eq!(at, home.to_str().unwrap());
}

/// Nothing holds the decision back here, so it may be made before the run's
/// end is recorded.
#[test]
fn an_agents_run_goes_on_whichever_is_seen_first_its_end_or_the_limit() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_goes_on_whichever_is_seen_first_its_end_or_the_limit").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.submit("USAGE_LIMIT");
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    assert_eq!(agent.chat.prompts().len(), 3);
    agent.chat.assert_moved();
}

/// A move that arrives without asking for more leaves no run waiting to be
/// sent on later.
#[test]
fn an_interrupt_while_an_agent_moves_ends_its_run() {
    if isolated("host::agent_execution::continuation::tests::an_interrupt_while_an_agent_moves_ends_its_run").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("hold-initialize"), "").unwrap();
    });
    let run = agent.stopped_and_undecided();
    agent.chat.hold(false);
    let original = agent.chat.handle(agent.chat.chat.id);
    eventually("the original ending", || {
        agent.chat.scan_unless_moving();
        original.is_completed()
    });
    interrupted(&agent.chat.host, agent.chat.chat.id);
    std::fs::write(agent.chat.root.join("initialize-release"), "").unwrap();
    agent.assert_failed_at_the_limit(run);
    agent.chat.assert_moved();
    assert_eq!(agent.chat.prompts().len(), 2);
}

/// Its owner closes the agent once. The close waits for the move, which closes
/// the process the conversation arrives in, and nothing goes on there.
#[test]
fn closing_an_agent_while_it_moves_closes_it_where_it_arrives() {
    if isolated("host::agent_execution::continuation::tests::closing_an_agent_while_it_moves_closes_it_where_it_arrives").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("hold-initialize"), "").unwrap();
    });
    let run = agent.stopped_and_undecided();
    agent.chat.hold(false);
    let original = agent.chat.handle(agent.chat.chat.id);
    eventually("the original ending", || {
        agent.chat.scan_unless_moving();
        original.is_completed()
    });
    let host = Arc::clone(&agent.chat.host);
    let id = agent.agent;
    let closing = std::thread::spawn(move || {
        let request = ClientRequest::Agent {
            authority: Authority::default(),
            operation: Operation::Close(id),
        };
        process_request(&host, WINDOW, request).map(|(response, ..)| response)
    });
    eventually("the close waiting for the move", || {
        let courier = agent.chat.continuations();
        let state = courier.continuations().state();
        state.moving.as_ref().is_some_and(|moving| moving.ends)
    });
    let host = &agent.chat.host;
    let token = host.lock().unwrap().peers.issue(
        1,
        uuid::Uuid::new_v4(),
        Lineage(TerminalId::new()),
        crate::agent_execution::permission::Ceiling::unknown(),
    );
    assert!(
        closes_on_arrival(host, &Authority::session(token), id).is_none(),
        "only its owner waits for that"
    );
    closes_on_arrival(host, &Authority::default(), id)
        .unwrap()
        .settled_within(Duration::ZERO)
        .expect_err("the owner waits no longer than they can");
    agent.chat.arrive();
    let response = closing.join().unwrap().unwrap();
    assert!(
        matches!(
            &response,
            ServerResponse::Agent(Reply::Closed(agent)) if agent.id == id && agent.closed
        ),
        "{response:?}"
    );
    agent.chat.scan();
    let arrived = session(&agent.chat.host, id);
    assert!(
        agent
            .chat
            .host
            .chat_presentation()
            .handle(arrived)
            .is_none_or(|handle| handle.is_completed())
    );
    agent.registry(|registry| {
        assert!(registry.agent_run(run).unwrap().state.is_terminal());
    });
    assert_eq!(agent.chat.prompts().len(), 2, "it is asked nothing else");
}

/// Its owner still waits for the run when the other account can take it again.
#[test]
fn an_agents_run_outlasts_a_move_that_failed() {
    if isolated(
        "host::agent_execution::continuation::tests::an_agents_run_outlasts_a_move_that_failed",
    )
    .is_some()
    {
        return;
    }
    let refusal = |accounts: &Accounts| {
        let home = accounts.other.resolved_home().unwrap();
        home.join("refuse-start")
    };
    let agent = LimitedAgent::new(|accounts, _| {
        std::fs::write(refusal(accounts), "").unwrap();
    });
    let run = agent.submit("USAGE_LIMIT");
    agent.chat.failed_once();
    assert!(agent.is_held(run));
    assert_eq!(agent.chat.prompts().len(), 2);
    std::fs::remove_file(refusal(&agent.chat.accounts)).unwrap();
    agent.chat.look_now();
    agent.chat.scan();
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    agent.chat.assert_moved();
    assert_eq!(agent.chat.prompts().len(), 3, "it is asked once");
}

/// What kept one account from running it says nothing of the next, which has
/// less left and is tried before the first is again.
#[test]
fn an_agents_run_goes_on_past_an_account_that_cannot_start_it() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_goes_on_past_an_account_that_cannot_start_it").is_some() {
        return;
    }
    let mut third = None;
    let agent = LimitedAgent::new(|accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("refuse-start"), "").unwrap();
        let another = accounts.another();
        accounts.keep(&another, UsageStatus::Ok, 0.8);
        third = Some(another);
    });
    let third = third.unwrap();
    let run = agent.submit("USAGE_LIMIT");
    agent.chat.failed_once();
    assert_eq!(agent.chat.starts(&third), 0);
    agent.chat.look_now();
    agent.chat.scan();
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    agent.chat.settled();
    let running = agent.chat.running();
    let [(_, at)] = running.as_slice() else {
        panic!("one process runs the conversation: {running:?}");
    };
    assert_eq!(at, third.resolved_home().unwrap().to_str().unwrap());
    assert_eq!(agent.chat.starts(&agent.chat.accounts.other), 1);
    let prompts = agent.chat.prompts();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    assert!(prompts[2].contains("Personal is out until "), "{prompts:?}");
}

/// The account it moved to may start it once and never again. It is tried there
/// a few times, not for the day that usage is waited for.
#[test]
fn an_agents_run_ends_where_the_account_it_moved_to_no_longer_starts() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_ends_where_the_account_it_moved_to_no_longer_starts").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("end-at-mode"), "").unwrap();
    });
    // The window's own command would take the agent over.
    agent.chat.choose_mode_unadmitted("plan");
    let run = agent.submit("USAGE_LIMIT");
    agent.chat.failed_once();
    let wait = agent.chat.wait().unwrap();
    let other = agent.chat.accounts.other.id();
    assert!(wait.unsaid_on(Some(&other)).is_some(), "{wait:?}");
    assert!(agent.is_held(run));
    agent.chat.fails_for_good();
    agent.assert_failed_at_the_limit(run);
    let said = run_ended(&agent.chat.host, run).result.diagnostic.unwrap();
    assert!(said.contains(". cagents could not carry it on: "), "{said}");
}

/// Every attempt to ask it says where it went on and why, until one is taken,
/// and none starts it anywhere else.
#[test]
fn a_prompt_refused_after_a_move_still_says_where_the_run_went() {
    if isolated("host::agent_execution::continuation::tests::a_prompt_refused_after_a_move_still_says_where_the_run_went").is_some() {
        return;
    }
    let mut third = None;
    let agent = LimitedAgent::new(|accounts, _| {
        let another = accounts.another();
        accounts.keep(&another, UsageStatus::Ok, 0.8);
        third = Some(another);
    });
    let third = third.unwrap();
    agent.takes_prompts(false);
    let run = agent.submit("USAGE_LIMIT");
    agent.chat.failed_once();
    agent.chat.look_now();
    agent.chat.failed_times(2);
    agent.takes_prompts(true);
    agent.chat.look_now();
    agent.chat.scan();
    agent.assert_said_it_moved(run);
    let other = &agent.chat.accounts.other;
    assert_eq!(
        (agent.chat.starts(other), agent.chat.starts(&third)),
        (1, 0)
    );
}

/// The account it left can be back by the time it is asked, and is then said to
/// be out no more.
#[test]
fn a_run_asked_after_the_reset_is_not_told_a_time_that_has_passed() {
    if isolated("host::agent_execution::continuation::tests::a_run_asked_after_the_reset_is_not_told_a_time_that_has_passed").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    agent.takes_prompts(false);
    let run = agent.submit("USAGE_LIMIT");
    agent.chat.failed_once();
    agent.chat.change_wait(|wait| {
        wait.unsaid.as_mut().unwrap().moved.back_ms = Some(now() - 1_000);
    });
    agent.takes_prompts(true);
    agent.chat.look_now();
    agent.chat.scan();
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    let prompts = agent.chat.prompts();
    let [_, _, on] = prompts.as_slice() else {
        panic!("it is asked once: {prompts:?}");
    };
    assert!(on.contains("Continued on Work. Personal was out."), "{on}");
}

/// The account it moved to ran out before it was asked there, and can't be read
/// any more. It would only refuse the prompt before its own reset.
#[test]
fn a_moved_run_is_not_asked_where_an_old_reading_shows_its_account_out() {
    if isolated("host::agent_execution::continuation::tests::a_moved_run_is_not_asked_where_an_old_reading_shows_its_account_out").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    agent.takes_prompts(false);
    let run = agent.submit("USAGE_LIMIT");
    let chat = &agent.chat;
    chat.failed_once();
    chat.read_long_ago(now() + 15 * 3_600_000);
    let read = now() - 8 * 3_600_000;
    chat.accounts
        .reported(&chat.accounts.other, UsageStatus::Limited, 1.0, 0.0, read);
    agent.takes_prompts(true);
    chat.look_now();
    chat.settled();
    let wait = chat.wait().unwrap();
    assert!(
        wait.unsaid_on(Some(&chat.accounts.other.id())).is_some(),
        "{wait:?}"
    );
    assert!(wait.until_ms().is_some_and(|until| until > now()));
    assert!(agent.is_held(run));
    assert_eq!(chat.prompts().len(), 2);
}

/// A daemon that ends between the move and the prompt leaves the next one to say
/// where the run went on and why.
#[test]
fn a_daemon_that_ends_before_it_asks_leaves_what_to_say_to_the_next() {
    if isolated("host::agent_execution::continuation::tests::a_daemon_that_ends_before_it_asks_leaves_what_to_say_to_the_next").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    agent.takes_prompts(false);
    let run = agent.submit("USAGE_LIMIT");
    agent.chat.failed_once();
    agent.takes_prompts(true);
    agent.chat.reboot();
    agent.chat.look_now();
    agent.chat.scan();
    agent.assert_said_it_moved(run);
}

/// As after the computer slept between two attempts, though a failed move has
/// opened the conversation again since the limit.
#[test]
fn an_agents_run_left_alone_between_attempts_ends_at_the_limit() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_left_alone_between_attempts_ends_at_the_limit").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("refuse-start"), "").unwrap();
    });
    let run = agent.submit("USAGE_LIMIT");
    agent.chat.failed_once();
    let courier = agent.chat.continuations();
    for followed in courier.continuations().state().waits.values_mut() {
        followed.left_alone_for(2 * RECENT);
    }
    agent.chat.look_now();
    agent.chat.scan();
    agent.assert_failed_at_the_limit(run);
    assert_eq!(agent.chat.starts(&agent.chat.accounts.other), 1);
}

/// Its owner is told at once where the work would only be refused: what another
/// account had long ago may be gone, and a wakeup its provider keeps would end
/// with the process a move closes.
#[test]
fn a_limited_agent_has_room_only_where_its_work_could_move_now() {
    if isolated("host::agent_execution::continuation::tests::a_limited_agent_has_room_only_where_its_work_could_move_now").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let chat = &agent.chat;
    let has_room = || {
        let record = agent.registry(|registry| registry.agent(agent.agent).unwrap());
        has_room_elsewhere(&chat.host, &record)
    };
    assert!(has_room());
    chat.read_long_ago(now() + 5 * 3_600_000);
    assert!(!has_room());
    chat.accounts
        .keep(&chat.accounts.other, UsageStatus::Ok, 0.1);
    assert!(has_room());

    chat.hold(true);
    agent.submit("USAGE_LIMIT LIMIT_BEFORE_WAKEUP");
    let handle = chat.handle(chat.chat.id);
    eventually("the account running out", || ran_out(&handle));
    assert!(loses_schedule(&handle, now()));
    assert!(!has_room());
}

/// Something else can keep it from moving for long, as a subagent does. Only
/// one that nothing followed meanwhile is too old to go on by itself.
#[test]
fn an_agents_run_goes_on_after_a_long_wait_for_its_turn() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_goes_on_after_a_long_wait_for_its_turn").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    let chat = &agent.chat;
    chat.stopped_long_ago();
    chat.look_now();
    chat.scan();
    assert!(agent.is_held(run));
    chat.hold(false);
    chat.look_now();
    chat.scan();
    let ended = run_ended(&chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    chat.assert_moved();
}

/// As after the computer slept, when nobody expects it to start by itself.
#[test]
fn an_agents_run_that_nothing_followed_for_long_ends_at_the_limit() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_that_nothing_followed_for_long_ends_at_the_limit").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    let chat = &agent.chat;
    chat.stopped_long_ago();
    let courier = chat.continuations();
    for followed in courier.continuations().state().waits.values_mut() {
        followed.left_alone_for(2 * RECENT);
    }
    chat.hold(false);
    chat.look_now();
    chat.scan();
    agent.assert_failed_at_the_limit(run);
}

/// Nothing holds a run, since its owner ended the last one, and the limit still
/// stops the conversation.
#[test]
fn a_limited_agent_takes_a_prompt_where_another_account_has_room() {
    if isolated("host::agent_execution::continuation::tests::a_limited_agent_takes_a_prompt_where_another_account_has_room").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    agent.stopped_and_undecided();
    agent.interrupt();
    agent.chat.hold(false);
    agent.chat.settled();
    agent.chat.assert_stays(2);
    let run = agent.submit("USAGE_LIMIT once more");
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    agent.chat.assert_moved();
}

/// Codex doesn't count a turn it refuses before that begins. The prompt is new
/// all the same, and nobody ended its work.
#[test]
fn a_limited_agent_goes_on_with_a_prompt_refused_before_a_turn_is_counted() {
    if isolated("host::agent_execution::continuation::tests::a_limited_agent_goes_on_with_a_prompt_refused_before_a_turn_is_counted").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    agent.stopped_and_undecided();
    agent.interrupt();
    agent.chat.hold(false);
    agent.chat.settled();
    agent.chat.assert_stays(2);
    let (host, id) = (&agent.chat.host, agent.chat.chat.id);
    let courier = agent.chat.continuations();
    // Claude does count it, so the turn that was ended has the number that the
    // refused one gets.
    let counted = {
        let mut state = courier.continuations().state();
        let ended = state.ended.get_mut(&id).unwrap();
        assert!(ended.finished.is_some());
        ended.turn.number += 1;
        ended.turn
    };
    agent.chat.hold(true);
    let run = agent.submit("USAGE_LIMIT_BEFORE_TURN once more");
    let handle = agent.chat.handle(id);
    eventually("the run being held and its turn over", || {
        agent.is_held(run) && handle.finished_at().is_some()
    });
    assert_eq!(Turn::of(host, id), Some(counted));
    agent.chat.hold(false);
    agent.chat.settled();
    let ended = run_ended(host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    agent.chat.assert_moved();
    assert_eq!(agent.chat.prompts().len(), 4, "it is asked once there");
}

/// One that is stopped while its provider has yet to answer stays stopped when
/// that refuses it.
#[test]
fn a_prompt_interrupted_before_it_is_refused_stays_stopped() {
    if isolated("host::agent_execution::continuation::tests::a_prompt_interrupted_before_it_is_refused_stays_stopped").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.submit("USAGE_LIMIT_BEFORE_TURN LIMIT_ONCE_RELEASED");
    let chat = &agent.chat;
    eventually("the prompt being sent", || {
        chat.root.join("turn-open").exists()
    });
    interrupted_by(&chat.host, chat.chat.id, Who::Owner);
    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    let ended = run_ended(&chat.host, run);
    assert_ne!(ended.state, RunState::Succeeded, "{ended:?}");
    chat.settled();
    chat.assert_stays(2);
    let courier = chat.continuations();
    let state = courier.continuations().state();
    assert!(state.ended[&chat.chat.id].finished.is_some());
}

/// Asks the agent's conversation a question and waits a minute for the answer.
fn ask(agent: &LimitedAgent) -> Handed {
    let reply = process(
        &agent.chat.host,
        Authority::default(),
        Operation::Deliver(Outgoing {
            to: To::Session(agent.chat.chat.id.to_string()),
            body: "Which test fails?".into(),
            wait_ms: Some(60_000),
        }),
    )
    .unwrap();
    let Reply::Handed(handed) = reply else {
        panic!("the message was not handed over: {reply:?}");
    };
    let recipient = handed.delivery.recipient.as_ref().unwrap();
    assert!(recipient.limit.is_some(), "a limit stops it");
    handed
}

/// Its answer can come, so whoever asks waits for it.
#[test]
fn a_question_to_a_limited_agent_is_waited_on_where_another_account_has_room() {
    if isolated("host::agent_execution::continuation::tests::a_question_to_a_limited_agent_is_waited_on_where_another_account_has_room").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    agent.stopped_and_undecided();
    agent.interrupt();
    agent.chat.hold(false);
    agent.chat.settled();
    let handed = ask(&agent);
    assert!(
        matches!(handed.agent, Some(Handoff::Run { .. })),
        "{handed:?}"
    );
    assert!(handed.delivery.sent.message.wait_until_ms.is_some());
}

/// Nobody can answer before the reset, and the message waits for that.
#[test]
fn a_question_to_a_limited_agent_is_not_waited_on_where_no_account_has_room() {
    if isolated("host::agent_execution::continuation::tests::a_question_to_a_limited_agent_is_not_waited_on_where_no_account_has_room").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, request| {
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.account = Some(accounts.default.id());
    });
    agent.stopped_and_undecided();
    agent.interrupt();
    agent.chat.hold(false);
    agent.chat.settled();
    let handed = ask(&agent);
    assert!(
        matches!(handed.agent, Some(Handoff::Held { .. })),
        "{handed:?}"
    );
    assert_eq!(handed.delivery.sent.message.wait_until_ms, None);
}

/// It would be refused there at once, so its owner is told now.
#[test]
fn a_limited_agent_refuses_a_prompt_where_no_account_has_room() {
    if isolated("host::agent_execution::continuation::tests::a_limited_agent_refuses_a_prompt_where_no_account_has_room").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, request| {
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.account = Some(accounts.default.id());
    });
    agent.stopped_and_undecided();
    agent.interrupt();
    agent.chat.hold(false);
    agent.chat.settled();
    let refused = super::super::prompt(
        &agent.chat.host,
        &Authority::default(),
        follow_up(agent.agent, "USAGE_LIMIT once more"),
        false,
    )
    .map(|(accepted, _)| accepted.run.id)
    .expect_err("its account was chosen for it");
    let refused = refused.to_string();
    assert!(
        refused.starts_with(crate::agent_execution::LIMITED_REFUSAL),
        "{refused}"
    );
    agent.chat.assert_stays(2);
}

/// Its owner waits for the run, which goes on once its account is back. One
/// whose account they named has no other to go to.
#[test]
fn an_agents_run_waits_for_the_account_its_owner_named() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_waits_for_the_account_its_owner_named").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, request| {
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.account = Some(accounts.default.id());
    });
    let run = agent.waiting_run();
    agent.chat.account_is_back();
    agent.chat.scan();
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    agent.chat.settled();
    agent.chat.assert_stays(3);
    assert_eq!(agent.chat.wait(), None);
}

/// What was asked of the agent after the run still comes after it.
#[test]
fn an_agents_run_waits_while_every_account_is_out() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_waits_while_every_account_is_out").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    let run = agent.waiting_run();
    let until = now() / 1000 * 1000 + 7_200_000;
    agent
        .chat
        .change_wait(|wait| wait.waits_for.as_mut().unwrap().until_ms = Some(until));
    assert_eq!(
        agent.limited_until(),
        Some(until as i64 / 1000),
        "a listing says when the run goes on"
    );
    let next = agent.submit("and then this");
    agent.chat.look_now();
    agent.chat.assert_stays(2);
    assert!(agent.is_held(run));

    agent
        .chat
        .accounts
        .keep(&agent.chat.accounts.other, UsageStatus::Ok, 0.0);
    agent.chat.look_now();
    agent.chat.scan();
    for run in [run, next] {
        let ended = run_ended(&agent.chat.host, run);
        assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    }
    let prompts = agent.chat.prompts();
    let [_, _, on, then] = prompts.as_slice() else {
        panic!("each prompt is sent once: {prompts:?}");
    };
    assert!(on.contains(chat::CARRY_ON), "{on}");
    assert!(then.contains("and then this"), "{then}");
}

#[test]
fn an_owners_interrupt_ends_a_run_that_waits() {
    if isolated(
        "host::agent_execution::continuation::tests::an_owners_interrupt_ends_a_run_that_waits",
    )
    .is_some()
    {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    let run = agent.waiting_run();
    assert!(super::waits_for_usage(&agent.chat.host));
    agent.interrupt();
    assert_eq!(run_ended(&agent.chat.host, run).state, RunState::Cancelled);
    agent
        .chat
        .accounts
        .keep(&agent.chat.accounts.other, UsageStatus::Ok, 0.0);
    eventually("the wait ending", || {
        agent.chat.scan();
        agent.chat.wait().is_none()
    });
    assert!(!super::waits_for_usage(&agent.chat.host));
    agent.chat.assert_stays(2);
}

/// The run its owner waits for goes on after the computer has restarted, with
/// nobody there to start it.
#[test]
fn an_agents_run_that_waits_outlives_a_reboot() {
    if isolated(
        "host::agent_execution::continuation::tests::an_agents_run_that_waits_outlives_a_reboot",
    )
    .is_some()
    {
        return;
    }
    let mut agent = LimitedAgent::new(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    let run = agent.waiting_run();
    agent.chat.reboot();
    agent.chat.scan();
    assert!(agent.is_held(run));
    assert!(agent.chat.running().is_empty());
    agent
        .chat
        .accounts
        .keep(&agent.chat.accounts.other, UsageStatus::Ok, 0.0);
    agent.chat.look_now();
    agent.chat.scan();
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    let prompts = agent.chat.prompts();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    assert!(prompts[2].contains(chat::CARRY_ON), "{prompts:?}");
}

/// Nothing starts under the account it waited for, which was removed while no
/// process had it. An automation's run would wait for a sign-in there that
/// never comes.
#[test]
fn an_agents_run_leaves_an_account_removed_while_it_waited() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_leaves_an_account_removed_while_it_waited").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    let run = agent.waiting_run();
    agent.chat.reboot();
    agent.chat.scan();
    agent.chat.change_wait(|wait| {
        wait.automation = Some(AutomationWait {
            cause: Cause::SignIn,
            again_ms: None,
        });
    });
    let starts = agent.chat.starts(&agent.chat.accounts.default);
    agent.remove_account();
    let accounts = &agent.chat.accounts;
    accounts.keep(&accounts.other, UsageStatus::Ok, 0.0);
    agent.chat.look_now();
    agent.chat.scan();
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    agent.chat.assert_moved();
    assert_eq!(agent.chat.starts(&agent.chat.accounts.default), starts);
    let prompts = agent.chat.prompts();
    let [_, _, on] = prompts.as_slice() else {
        panic!("it is asked once: {prompts:?}");
    };
    assert!(
        on.contains("Continued on Work. Personal was archived."),
        "{on}"
    );
}

/// Its owner is told why, rather than left to wait for a run that never goes
/// on.
#[test]
fn an_agents_run_ends_where_its_only_account_was_removed() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_ends_where_its_only_account_was_removed").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|accounts, request| {
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.account = Some(accounts.default.id());
    });
    let run = agent.waiting_run();
    agent.chat.reboot();
    agent.chat.scan();
    assert!(agent.is_held(run));
    agent.remove_account();
    agent.chat.look_now();
    agent.chat.scan();
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Failed, "{ended:?}");
    assert_eq!(ended.result.diagnostic.as_deref(), Some(ACCOUNT_ARCHIVED));
    eventually("the wait ending", || {
        agent.chat.scan();
        agent.chat.wait().is_none()
    });
    assert_eq!(agent.chat.running(), []);
    assert_eq!(agent.chat.prompts().len(), 2);
}

/// Removing a linked account leaves nothing of it in the list. Its home is still
/// there, and nothing starts in it.
#[test]
fn an_agents_run_ends_where_its_linked_account_was_removed() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_ends_where_its_linked_account_was_removed").is_some() {
        return;
    }
    let mut linked = None;
    let mut agent = LimitedAgent::new(|accounts, request| {
        let account = accounts.link(&accounts.default);
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.account = Some(account.id());
        linked = account.registry_key();
    });
    let linked = linked.unwrap();
    let run = agent.waiting_run();
    agent.chat.reboot();
    agent.chat.scan();
    assert!(agent.is_held(run));
    let starts = agent.chat.starts(&agent.chat.accounts.default);
    agent.chat.accounts.edit(|registry| {
        assert!(registry.unregister(linked).is_some());
    });
    agent.chat.look_now();
    agent.chat.scan();
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Failed, "{ended:?}");
    assert_eq!(ended.result.diagnostic.as_deref(), Some(ACCOUNT_GONE));
    assert_eq!(agent.chat.running(), []);
    assert_eq!(agent.chat.starts(&agent.chat.accounts.default), starts);
    assert_eq!(agent.chat.prompts().len(), 2);
}

/// Removing the account clears the project's choice, which is no leave to use
/// any other.
#[test]
fn an_agents_run_ends_where_its_projects_account_was_removed() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_ends_where_its_projects_account_was_removed").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let project = agent.chat.root.join("project");
    let accounts = &agent.chat.accounts;
    accounts.edit(|registry| registry.set_project_default(&project, &accounts.default));
    let run = agent.waiting_run();
    assert!(agent.chat.wait().unwrap().project_chose);
    agent.chat.reboot();
    agent.chat.scan();
    agent.remove_account();
    agent.chat.look_now();
    agent.chat.scan();
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Failed, "{ended:?}");
    assert_eq!(
        ended.result.diagnostic.as_deref(),
        Some(PROJECT_ACCOUNT_ARCHIVED)
    );
    assert_eq!(agent.chat.running(), []);
    assert_eq!(agent.chat.starts(&agent.chat.accounts.other), 0);
}

/// An account archived as a duplicate that nothing listed has the login of. No
/// one can sign in to it, and its run may use no other.
#[test]
fn an_agents_run_ends_where_nobody_can_sign_in_to_its_duplicate() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_ends_where_nobody_can_sign_in_to_its_duplicate").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|accounts, request| {
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.account = Some(accounts.default.id());
    });
    let run = agent.waiting_run();
    agent.chat.reboot();
    agent.chat.scan();
    agent.chat.change_wait(|wait| {
        wait.automation = Some(AutomationWait {
            cause: Cause::SignIn,
            again_ms: None,
        });
    });
    let accounts = &agent.chat.accounts;
    let own = accounts.default.registry_key().unwrap();
    accounts.edit(|registry| assert!(registry.archive_duplicate(own, &accounts.other)));
    agent.chat.look_now();
    agent.chat.scan();
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Failed, "{ended:?}");
    assert_eq!(ended.result.diagnostic.as_deref(), Some(ACCOUNT_ARCHIVED));
    assert_eq!(agent.chat.running(), []);
}

/// A lost connection comes back whatever account the run is on, so another can
/// take it once there is a network, and not before.
#[test]
fn a_run_that_lost_its_connection_leaves_an_account_removed_meanwhile() {
    if isolated("host::agent_execution::continuation::tests::a_run_that_lost_its_connection_leaves_an_account_removed_meanwhile").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    let run = agent.waiting_run();
    agent.chat.reboot();
    agent.chat.scan();
    agent.lost_its_connection();
    let starts = agent.chat.starts(&agent.chat.accounts.default);
    set_offline(true);
    agent.remove_account();
    let accounts = &agent.chat.accounts;
    accounts.keep(&accounts.other, UsageStatus::Ok, 0.0);
    // The second waits for what the first began.
    for _ in 0..2 {
        agent.chat.look_now();
        agent.chat.scan();
    }
    eventually("the attempt under way ending", || {
        !agent.chat.continuations().continuations().moving()
    });
    assert!(agent.is_held(run));
    assert_eq!(agent.chat.prompts().len(), 2);
    let automation = agent.chat.wait().unwrap().automation.unwrap();
    assert_eq!(automation.cause, Cause::Connection);

    set_offline(false);
    agent.chat.look_now();
    agent.chat.scan();
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    agent.chat.assert_moved();
    assert_eq!(agent.chat.starts(&agent.chat.accounts.default), starts);
    let prompts = agent.chat.prompts();
    let [_, _, on] = prompts.as_slice() else {
        panic!("it is asked once: {prompts:?}");
    };
    assert!(
        on.contains("Continued on Work. Personal was archived."),
        "{on}"
    );
}

/// No network brings back an account that was removed, so its owner is told
/// without one.
#[test]
fn a_run_that_lost_its_connection_ends_where_its_only_account_was_removed() {
    if isolated("host::agent_execution::continuation::tests::a_run_that_lost_its_connection_ends_where_its_only_account_was_removed").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|accounts, request| {
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.account = Some(accounts.default.id());
    });
    let run = agent.waiting_run();
    agent.chat.reboot();
    agent.chat.scan();
    agent.lost_its_connection();
    set_offline(true);
    agent.remove_account();
    agent.chat.look_now();
    agent.chat.scan();
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Failed, "{ended:?}");
    assert_eq!(ended.result.diagnostic.as_deref(), Some(ACCOUNT_ARCHIVED));
    assert_eq!(agent.chat.running(), []);
    assert_eq!(agent.chat.prompts().len(), 2);
}

/// It waited for a sign-in, which can't come any more, and now waits for the
/// usage of the accounts it may still use.
#[test]
fn a_run_whose_account_was_removed_waits_for_the_others() {
    if isolated("host::agent_execution::continuation::tests::a_run_whose_account_was_removed_waits_for_the_others").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    let run = agent.waiting_run();
    agent.chat.reboot();
    agent.chat.scan();
    agent.chat.change_wait(|wait| {
        wait.automation = Some(AutomationWait {
            cause: Cause::SignIn,
            again_ms: None,
        });
        // As where nothing said when anything is back.
        let waits = wait.waits_for.as_mut().unwrap();
        (waits.own, waits.account, waits.until_ms) = (true, wait.on.clone(), None);
    });
    agent.remove_account();
    agent.chat.look_now();
    eventually("it waiting for the others", || {
        agent.chat.scan();
        let wait = agent.chat.wait().unwrap();
        wait.automation
            .is_some_and(|wait| wait.cause == Cause::Usage)
    });
    let waits = agent.chat.wait().unwrap().waits_for.unwrap();
    assert!(!waits.own, "{waits:?}");
    assert_eq!(waits.account, Some(agent.chat.accounts.other.id()));
    assert!(waits.until_ms.is_some_and(|until| until > now()));
    assert!(agent.is_held(run));
    assert_eq!(agent.chat.running(), []);
}

/// The other account has room, and its history can't be read however often that
/// is tried. The run waits for its own account rather than fail.
#[test]
fn an_agents_run_waits_for_its_own_account_where_the_others_history_stays_unreadable() {
    if isolated("host::agent_execution::continuation::tests::an_agents_run_waits_for_its_own_account_where_the_others_history_stays_unreadable").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("projects"), "").unwrap();
    });
    let run = agent.submit("USAGE_LIMIT");
    agent.chat.failed_once();
    let courier = agent.chat.continuations();
    for followed in courier.continuations().state().waits.values_mut() {
        followed.nearly_given_up();
    }
    agent.chat.look_now();
    eventually("it waiting for its own account", || {
        agent.chat.scan();
        let wait = agent.chat.wait();
        wait.is_some_and(|wait| wait.waits_for.is_some())
    });
    agent.chat.assert_waits_for_its_own();
    assert!(agent.is_held(run));
    assert_eq!(agent.chat.starts(&agent.chat.accounts.other), 0);
    agent.chat.account_is_back();
    agent.chat.scan();
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
}

/// Why nothing carried the run on follows what its provider said of the limit,
/// and can hold a time as well. When the agent can work again is read from the
/// provider's own words alone.
#[test]
fn the_reason_a_run_ended_for_does_not_change_when_its_limit_resets() {
    if isolated("host::agent_execution::continuation::tests::the_reason_a_run_ended_for_does_not_change_when_its_limit_resets").is_some() {
        return;
    }
    const WHY: &str = "Session limit reached. Try again at 11:11 AM.";
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    let gave_up = with_registry(&agent.chat.host, |registry| {
        registry.give_up_held_run(run, Some(WHY), now())
    });
    assert_eq!(gave_up, Ok(true));
    let said = run_ended(&agent.chat.host, run).result.diagnostic.unwrap();
    assert_eq!(
        said,
        format!(
            "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver). cagents could not carry it on: {WHY}"
        )
    );
    assert_eq!(
        agent.listed_limit().reset.as_deref(),
        Some("Nov 8, 8am (America/Vancouver)")
    );
}

/// Taking back the prompt that carries a run on, as a Stop does while its
/// provider gets ready, doesn't make a run that already worked one that was
/// never sent.
#[test]
fn a_run_stopped_before_it_goes_on_keeps_what_the_limit_left() {
    if isolated("host::agent_execution::continuation::tests::a_run_stopped_before_it_goes_on_keeps_what_the_limit_left").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let host = &agent.chat.host;
    let run = agent.stopped_and_undecided();
    let control = host.lock().unwrap().control_gate.clone();
    let gate = super::super::agent_gate(host, agent.agent);
    let mut dispatch = gate.lock().unwrap();
    {
        // As its dispatcher does, once the conversation has another account.
        let registry = registry(host).unwrap();
        let mut registry = registry.lock().unwrap();
        let chat = agent.chat.chat.id;
        assert!(registry.carry_on_held_run(run, chat, "Go on").unwrap());
        let accepted = Accepted {
            agent: registry.agent(agent.agent).unwrap(),
            run: registry.agent_run(run).unwrap(),
            created: true,
        };
        assert!(registry.claim_agent_dispatch(&accepted, now()).unwrap());
    }
    *dispatch = Some(super::super::Undelivered {
        run,
        admission: Some(control.shared().retain(std::sync::Arc::clone(&control))),
    });
    assert!(super::super::withdraw_undelivered(host, &mut dispatch, Some(run)).unwrap());
    *dispatch = None;
    drop(dispatch);
    let ended = run_ended(host, run);
    assert_eq!(ended.state, RunState::Cancelled);
    let said = ended.result.diagnostic.unwrap();
    assert!(said.contains("hit your weekly limit"), "{said}");
    assert_eq!(agent.chat.prompts().len(), 2);
}

#[test]
fn an_owners_interrupt_ends_a_run_a_limit_stopped() {
    if isolated("host::agent_execution::continuation::tests::an_owners_interrupt_ends_a_run_a_limit_stopped").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    agent.interrupt();
    assert_eq!(run_ended(&agent.chat.host, run).state, RunState::Cancelled);
    agent.chat.hold(false);
    agent.chat.settled();
    agent.chat.assert_stays(2);
}

/// A person who writes to the agent decides what it does next.
#[test]
fn a_person_who_takes_an_agent_over_ends_its_limited_run() {
    if isolated("host::agent_execution::continuation::tests::a_person_who_takes_an_agent_over_ends_its_limited_run").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    agent.chat.prompt(agent.chat.chat.id, "something else");
    eventually("the message being read", || agent.chat.prompts().len() == 3);
    agent.chat.hold(false);
    agent.chat.scan();
    assert_eq!(run_ended(&agent.chat.host, run).state, RunState::Failed);
    agent.chat.settled();
    agent.chat.assert_stays(3);
}

/// The turn the person began there ran out as well. It is theirs, not the
/// run's, and goes on as in any conversation of theirs.
#[test]
fn a_persons_own_turn_goes_on_after_the_run_they_took_over_ended() {
    if isolated("host::agent_execution::continuation::tests::a_persons_own_turn_goes_on_after_the_run_they_took_over_ended").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    agent.chat.prompt(agent.chat.chat.id, "USAGE_LIMIT again");
    eventually("the message being read", || agent.chat.prompts().len() == 3);
    agent.chat.hold(false);
    assert_eq!(run_ended(&agent.chat.host, run).state, RunState::Failed);
    eventually("the person's turn going on", || {
        agent.chat.scan();
        agent.chat.prompts().len() == 4
    });
    agent.chat.assert_moved();
    let prompts = agent.chat.prompts();
    assert!(prompts[3].contains(chat::CARRY_ON), "{prompts:?}");
}

/// The owner is told that a run ended at the limit after a person had taken the
/// agent over, and may give the work out again. The conversation doesn't go on
/// with it as well.
#[test]
fn a_run_that_ran_out_after_a_takeover_leaves_its_conversation_where_it_is() {
    if isolated("host::agent_execution::continuation::tests::a_run_that_ran_out_after_a_takeover_leaves_its_conversation_where_it_is").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.submit("USAGE_LIMIT LIMIT_ONCE_RELEASED");
    eventually("the run being under way", || {
        agent.chat.root.join("turn-open").exists()
            && agent.registry(|registry| registry.agent_run(run).unwrap().state)
                == RunState::Running
    });
    with_registry(&agent.chat.host, |registry| {
        registry.claim_agent_interaction(agent.agent, None)
    })
    .unwrap();
    // The limit can be seen before the run it stopped has settled. Until then
    // nobody can tell whose turn it was.
    let host = &agent.chat.host;
    let chat = agent.chat.chat.id;
    let judged = |continuations: &Continuations| {
        let stop = Stop::new(Turn::of(host, chat).unwrap(), now());
        continuations.judge(host, chat, stop, None, now()).unwrap()
    };
    let courier = agent.chat.continuations();
    assert!(matches!(judged(courier.continuations()), Verdict::Wait(_)));
    std::fs::write(agent.chat.root.join("limit-release"), "").unwrap();
    agent.assert_failed_at_the_limit(run);
    agent.chat.settled();
    assert!(matches!(judged(courier.continuations()), Verdict::Leave));
    agent.chat.assert_stays(2);
}

/// What a person began after a run had stopped is theirs, however often they
/// wrote before the daemon looked at that run.
#[test]
fn only_what_came_before_a_persons_first_message_was_the_runs() {
    if isolated("host::agent_execution::continuation::tests::only_what_came_before_a_persons_first_message_was_the_runs").is_some() {
        return;
    }
    let (host, _, _) = fixture();
    let continuations = Continuations::default();
    let chat = TerminalId::new();
    let process = uuid::Uuid::new_v4();
    let turn = |number| Turn::new(process, number);
    let before = now();
    continuations.write(chat, Some(turn(2)));
    continuations.write(chat, Some(turn(3)));
    assert_eq!(
        continuations.last_turn_of_run(&host, chat, before),
        Some(turn(2))
    );
    assert!(continuations.wrote_since(chat, &Stop::new(turn(2), before)));
    assert!(continuations.wrote_since(chat, &Stop::new(turn(3), before)));
    assert!(!continuations.wrote_since(chat, &Stop::new(turn(4), before)));
    // They wrote before it stopped, so its own turn is the last one there.
    assert_eq!(
        continuations.last_turn_of_run(&host, chat, now() + 1),
        None,
        "nothing runs there"
    );
}

/// Taking the agent over would end the run its conversation moves with.
#[test]
fn a_setting_refused_during_a_move_does_not_take_the_agent_over() {
    if isolated("host::agent_execution::continuation::tests::a_setting_refused_during_a_move_does_not_take_the_agent_over").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let chat = agent.chat.chat.id;
    let courier = agent.chat.continuations();
    courier.continuations().state().moving = Some(moving_to(chat));
    let refused = process_request(
        &agent.chat.host,
        WINDOW,
        ClientRequest::ChatCommand {
            chat_id: chat,
            command: Command::SetPermissionMode {
                mode: "plan".into(),
            },
        },
    )
    .map(drop)
    .unwrap_err();
    courier.continuations().state().moving = None;
    assert_eq!(refused.message, SETTINGS_ON_THE_WAY);
    let taken = |registry: &crate::host::model::Registry| {
        registry.agent_is_interactive(agent.agent).unwrap()
    };
    assert!(!agent.registry(taken));
    agent.chat.choose_mode(chat, "plan");
    assert!(agent.registry(taken));
}

/// A mode the conversation has back is owed no more, so that one it changes to
/// next isn't undone. Only its own move keeps it owed.
#[test]
fn a_mode_given_back_is_forgotten_while_another_conversation_moves() {
    if isolated("host::agent_execution::continuation::tests::a_mode_given_back_is_forgotten_while_another_conversation_moves").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let chat = agent.chat.chat.id;
    agent.chat.choose_mode(chat, "plan");
    let handle = agent.chat.handle(chat);
    let (owed, _) = conversation(&agent.chat.host, chat).unwrap();
    let courier = agent.chat.continuations();
    courier.continuations().state().moving = Some(moving_to(chat));
    owed_modes::owe(&agent.chat.host, &owed, Some("plan")).unwrap();
    let modes = agent.chat.host.services().owed_modes();
    for (moves, still) in [(chat, Some("plan")), (TerminalId::new(), None)] {
        courier.continuations().state().moving = Some(moving_to(moves));
        assert_eq!(owed_mode(&agent.chat.host, chat, &handle), None);
        assert_eq!(modes.get(&owed).as_deref(), still);
    }
    courier.continuations().state().moving = None;
}

/// A scheduled run that is due as usage comes back lets what the limit stopped
/// go on first, though not for ever.
#[test]
fn a_conversation_about_to_go_on_comes_before_its_schedule() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_about_to_go_on_comes_before_its_schedule").is_some() {
        return;
    }
    let chat = Limited::waiting();
    chat.reset_passed(Duration::ZERO);
    let lineage = Lineage(chat.chat.id);
    let back = chat.wait().unwrap().until_ms().unwrap();
    assert!(goes_on_soon(&chat.host, lineage, back));
    // As after a night without a network, which it needs to go on.
    let day = Duration::from_secs(24 * 60 * 60);
    assert!(goes_on_soon(&chat.host, lineage, after(back, day)));
    assert!(!goes_on_soon(&chat.host, lineage, after(back, day) + 1));
    assert!(!goes_on_soon(&chat.host, Lineage(TerminalId::new()), back));
    chat.plan(Some(LimitWaitChange::Stop));
    assert!(!goes_on_soon(&chat.host, lineage, back));
}

/// The next daemon doesn't host the conversation. Where the last one hadn't
/// saved how the run goes on, its owner is told.
#[test]
fn a_run_held_when_its_daemon_ended_fails_at_the_limit() {
    if isolated("host::agent_execution::continuation::tests::a_run_held_when_its_daemon_ended_fails_at_the_limit").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    agent.chat.courier = None;
    with_registry(&agent.chat.host, |registry| {
        let wait = registry.limit_waits()?.pop();
        wait.map_or(Ok(false), |wait| registry.forget_limit_wait(&wait))
    })
    .unwrap();
    crate::host::finish_chat_shutdown(&agent.chat.host).unwrap();
    assert!(agent.is_held(run));

    let (next, _, path) = fixture();
    crate::host::model::Registry::at(&path)
        .unwrap()
        .interrupt_unproven_agent_runs(now())
        .unwrap();
    let courier = Courier::start(&next).unwrap();
    agent.assert_failed_at_the_limit(run);
    drop(courier);
}

/// Sent on, but with its daemon gone before it went: the process it would go
/// in now may run with other permissions than the one it was in.
#[test]
fn a_run_sent_on_when_its_daemon_ended_does_not_start_in_another_process() {
    if isolated("host::agent_execution::continuation::tests::a_run_sent_on_when_its_daemon_ended_does_not_start_in_another_process").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    let chat = agent.chat.chat.id;
    agent.chat.courier = None;
    assert!(
        registry(&agent.chat.host)
            .unwrap()
            .lock()
            .unwrap()
            .carry_on_held_run(run, chat, "Go on")
            .unwrap()
    );
    crate::host::finish_chat_shutdown(&agent.chat.host).unwrap();

    let (next, _, path) = fixture();
    crate::host::model::Registry::at(&path)
        .unwrap()
        .interrupt_unproven_agent_runs(now())
        .unwrap();
    let courier = Courier::start(&next).unwrap();
    let ended = run_ended(&next, run);
    assert_eq!(ended.state, RunState::Failed, "{ended:?}");
    let said = ended.result.diagnostic.unwrap();
    assert!(said.contains("could not carry it on"), "{said}");
    assert_eq!(agent.chat.prompts().len(), 2);
    drop(courier);
}

/// The account can have room again before anything moved the work: more was
/// bought, or its owner signed in to another.
#[test]
fn a_run_goes_on_where_it_was_once_no_limit_stops_it() {
    if isolated("host::agent_execution::continuation::tests::a_run_goes_on_where_it_was_once_no_limit_stops_it").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    let held = held_runs(&agent.chat.host).unwrap();
    let since = held[&agent.chat.chat.id].stopped_ms;
    let look = |at| {
        Continuations::default().settle_held(
            &agent.chat.host,
            &mut held.clone(),
            &[],
            &BTreeMap::new(),
            at,
        )
    };
    let sure = after(since, RETRY);
    assert_eq!(look(since), Some(sure), "the limit may not have been read");
    assert!(agent.is_held(run));
    assert_eq!(
        look(sure),
        Some(after(since, FOLLOW_UP_FIRST)),
        "what the person lined up goes first"
    );
    assert!(agent.is_held(run));
    let chat = agent.chat.chat.id;
    agent.chat.host.held_followups().clear_chat(chat);
    assert_eq!(look(sure), None);
    assert!(!agent.is_held(run));
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    let prompts = agent.chat.prompts();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    assert!(prompts[2].contains(chat::CARRY_ON), "{prompts:?}");
}

/// A person who reopens the conversation, as to move it, may give it other
/// settings, and has it in front of them. The run ends rather than start there
/// by itself.
#[test]
fn a_held_run_ends_once_its_conversation_has_another_process() {
    if isolated("host::agent_execution::continuation::tests::a_held_run_ends_once_its_conversation_has_another_process").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    let chat = agent.chat.chat.id;
    let mut held = held_runs(&agent.chat.host).unwrap();
    let waiting = held.get_mut(&chat).unwrap();
    // The one there now is idle and shows no limit, which is what lets a run
    // go on in the process it stopped in.
    waiting.session = TerminalId::new();
    let sure = after(waiting.stopped_ms, RETRY);
    let due = Continuations::default().settle_held(
        &agent.chat.host,
        &mut held,
        &[],
        &BTreeMap::new(),
        sure,
    );
    assert_eq!((due, held.len()), (None, 0));
    agent.assert_failed_at_the_limit(run);
}

/// Its owner is told that the run failed and may send the work again, so the
/// conversation doesn't go on with it by itself, however long it is looked at.
#[test]
fn a_run_ended_by_a_takeover_is_not_carried_on() {
    if isolated(
        "host::agent_execution::continuation::tests::a_run_ended_by_a_takeover_is_not_carried_on",
    )
    .is_some()
    {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    agent.chat.choose_mode(agent.chat.chat.id, "plan");
    agent.chat.hold(false);
    agent.assert_failed_at_the_limit(run);
    agent.chat.settled();
    agent.chat.assert_stays(2);
    // Its stop is seen anew where work in the background ends after it.
    let courier = agent.chat.continuations();
    courier.continuations().state().stops.clear();
    agent.chat.settled();
    agent.chat.assert_stays(2);
}

/// Only a conversation without a run is left with a refused message for the
/// person to send again.
#[test]
fn a_run_refused_before_it_began_moves_too() {
    if isolated(
        "host::agent_execution::continuation::tests::a_run_refused_before_it_began_moves_too",
    )
    .is_some()
    {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.submit("USAGE_LIMIT_BEFORE_TURN");
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    agent.chat.assert_moved();
    assert_eq!(agent.chat.prompts().len(), 3);
}

/// A look reads the held runs before the limits, so it can see the limit of a
/// run that was held in between. It must not take that stop for one with
/// nothing to go on with.
#[test]
fn a_refused_run_that_is_yet_to_be_held_is_waited_for() {
    if isolated("host::agent_execution::continuation::tests::a_refused_run_that_is_yet_to_be_held_is_waited_for").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    agent.chat.hold(true);
    let run = agent.submit("USAGE_LIMIT_BEFORE_TURN");
    let (host, chat) = (&agent.chat.host, agent.chat.chat.id);
    let handle = host.chat_presentation().handle(chat).unwrap();
    eventually("the run being held and its turn over", || {
        agent.is_held(run) && handle.finished_at().is_some()
    });
    let stop = Stop::new(Turn::of(host, chat).unwrap(), handle.finished_at().unwrap());
    let judged = Continuations::default().judge(host, chat, stop, None, now());
    assert!(matches!(judged, Ok(Verdict::Wait(_))));
}

#[test]
fn a_held_run_ends_when_it_is_too_old_to_start_by_itself() {
    if isolated("host::agent_execution::continuation::tests::a_held_run_ends_when_it_is_too_old_to_start_by_itself").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    let held = held_runs(&agent.chat.host).unwrap();
    let limits = BTreeMap::from([(
        agent.chat.chat.id,
        UsageLimit {
            summary: "Claude weekly limit reached".into(),
            reset: None,
            resets_at: None,
        },
    )]);
    let look = |at| {
        Continuations::default().settle_held(&agent.chat.host, &mut held.clone(), &[], &limits, at)
    };
    let last = after(held[&agent.chat.chat.id].stopped_ms, RECENT);
    assert_eq!(look(last), Some(last + 1));
    assert!(agent.is_held(run));
    assert_eq!(look(last + 1), None);
    agent.assert_failed_at_the_limit(run);
}

#[test]
fn a_run_ends_at_the_limit_where_nothing_would_decide_how_it_goes_on() {
    if isolated("host::agent_execution::continuation::tests::a_run_ends_at_the_limit_where_nothing_would_decide_how_it_goes_on").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    // Holds back the courier this daemon does have.
    agent.chat.hold(true);
    without_courier(&agent.chat.host);
    let run = agent.submit("USAGE_LIMIT");
    agent.assert_failed_at_the_limit(run);
}

#[test]
fn the_notice_names_accounts_only_as_the_reader_does() {
    let calendar = Calendar::now();
    let moved = Moved {
        to: Some("Work".into()),
        from: Some("Personal".into()),
        left: Cause::Usage,
        back_ms: None,
        archived: false,
    };
    assert_eq!(
        moved.notice(&calendar),
        "Continued on Work. Personal is out."
    );
    let archived = Moved {
        archived: true,
        back_ms: Some(now() + 48 * 3_600_000),
        ..moved.clone()
    };
    assert_eq!(
        archived.notice(&calendar),
        "Continued on Work. Personal was archived."
    );
    let back = |at| Moved {
        back_ms: Some(at),
        ..moved.clone()
    };
    let ahead = back(now() + 48 * 3_600_000).notice(&calendar);
    assert!(
        ahead.starts_with("Continued on Work. Personal is out until "),
        "{ahead}"
    );
    assert_eq!(
        back(now() - 1_000).notice(&calendar),
        "Continued on Work. Personal was out."
    );
    let unnamed = Moved {
        to: None,
        from: None,
        ..moved
    };
    assert_eq!(
        unnamed.notice(&calendar),
        "Continued on another account. The last one is out."
    );
}

#[test]
fn a_moved_conversation_is_told_only_the_settings_it_lost() {
    let had = Kept {
        model: Some("opus".into()),
        reasoning: Some("high".into()),
        permission_mode: Some("plan".into()),
    };
    assert!(had.commands(&had).is_empty());
    let shown = Kept {
        reasoning: None,
        ..had.clone()
    };
    assert!(matches!(
        had.commands(&shown).as_slice(),
        [Command::SetModel { model, reasoning: Some(reasoning) }]
            if model == "opus" && reasoning == "high"
    ));
    let shown = Kept {
        permission_mode: Some("default".into()),
        ..had.clone()
    };
    assert!(matches!(
        had.commands(&shown).as_slice(),
        [Command::SetPermissionMode { mode }] if mode == "plan"
    ));
    // What it never reported can't be asked for.
    let unknown = Kept {
        model: None,
        reasoning: None,
        permission_mode: None,
    };
    assert!(unknown.commands(&had).is_empty());
}

impl Limited {
    /// The person asks, from a window, for the conversation to go on under
    /// `account`.
    fn continue_on(
        &self,
        chat: TerminalId,
        account: &Account,
    ) -> Result<ChatContinueOnReply, String> {
        super::continue_on(&self.host, WINDOW, chat, &account.id())
    }

    /// It stays where it is, and the person is told `why`.
    fn assert_refused(&self, account: &Account, why: &str) {
        let said = self.continue_on(self.chat.id, account).unwrap_err();
        assert!(said.contains(why), "{said}");
    }

    /// What the person is told of the prompts at `sent`, which the
    /// conversation doesn't have.
    fn missing(&self, sent: &[usize]) -> Unsaved {
        let prompts = self.prompts();
        let id = |sent: &usize| {
            let frame: serde_json::Value = serde_json::from_str(&prompts[*sent]).unwrap();
            frame["uuid"].as_str().unwrap().to_owned()
        };
        Unsaved {
            known: LastMessage::Missing,
            messages: sent.iter().map(id).collect(),
        }
    }

    /// The login of its account runs out during a turn. `marker` says whether
    /// someone chose that account.
    fn signed_out(marker: &str, prompt: &str) -> Self {
        let chat = Self::held(marker, |accounts, _| {
            accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
        });
        chat.run_out_with(prompt);
        assert!(super::signed_out(
            Provider::Claude,
            &chat.handle(chat.chat.id)
        ));
        chat
    }
}

/// An account chosen for a conversation holds until the person chooses
/// another, and then that one holds.
#[test]
fn a_pinned_conversation_goes_on_once_where_the_person_says() {
    if isolated("host::agent_execution::continuation::tests::a_pinned_conversation_goes_on_once_where_the_person_says").is_some() {
        return;
    }
    let chat = Limited::held("0", |_, _| {});
    chat.run_out();
    chat.settled();
    chat.assert_stays(1);
    let (personal, work) = (&chat.accounts.default, &chat.accounts.other);
    chat.assert_refused(personal, "already on that account");

    // As a window asks it.
    let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let host = Arc::clone(&chat.host);
    std::thread::spawn(move || crate::host::client::serve_fixture_user(peer, 17, host));
    let reply = crate::control::ControlClient::from_stream(stream)
        .unwrap()
        .chat_continue_on(crate::terminal_ipc::named::ChatContinueOn {
            chat: chat.chat.id,
            account: work.id(),
        })
        .unwrap();
    assert_eq!(reply, Some(ChatContinueOnReply::Continued));
    let successor = chat.assert_moved();
    eventually("the message being read", || chat.prompts().len() == 2);
    let prompts = chat.prompts();
    assert!(
        prompts[1].contains("Continued on Work. Personal is out until ")
            && prompts[1].contains(chat::CONTINUE_ON_ACCOUNT),
        "{prompts:?}"
    );
    // A second press, from a window that still shows the original.
    chat.assert_refused(work, "isn't open any more");
    let handle = chat.handle(successor);
    eventually("the work ending", || handle.is_idle());

    chat.accounts.keep(work, UsageStatus::Limited, 1.0);
    chat.accounts.keep(personal, UsageStatus::Ok, 0.0);
    chat.show(successor);
    chat.prompt(successor, "USAGE_LIMIT");
    eventually("the second account running out", || ran_out(&handle));
    chat.settled();
    assert_eq!(chat.assert_moved(), successor, "it doesn't move by itself");
    assert_eq!(chat.prompts().len(), 3);
}

/// Nothing closes where the account the person picked has no room either.
#[test]
fn a_conversation_stays_where_the_account_picked_for_it_is_out_too() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_stays_where_the_account_picked_for_it_is_out_too").is_some() {
        return;
    }
    let chat = Limited::held("0", |accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    chat.run_out();
    chat.settled();
    chat.assert_refused(&chat.accounts.other, "no usage left");
    chat.assert_stays(1);
}

/// A usage limit leaves a subagent at work, whose work the move would end.
#[test]
fn the_persons_move_waits_for_a_subagent_that_still_works() {
    if isolated("host::agent_execution::continuation::tests::the_persons_move_waits_for_a_subagent_that_still_works").is_some() {
        return;
    }
    let chat = Limited::held("0", |_, _| {});
    chat.run_out_with("USAGE_LIMIT LIMIT_BEHIND_SUBAGENT");
    let handle = chat.handle(chat.chat.id);
    eventually("the subagent working", || {
        !handle.background_subagents().is_empty()
    });
    chat.assert_refused(&chat.accounts.other, "A subagent is still working here");
    chat.assert_stays(1);
    std::fs::write(chat.root.join("subagent-release"), "").unwrap();
    eventually("the subagent ending", || {
        handle.background_subagents().is_empty() && handle.is_idle()
    });
    assert_eq!(
        chat.continue_on(chat.chat.id, &chat.accounts.other),
        Ok(ChatContinueOnReply::Continued)
    );
    chat.assert_moved();
}

/// The person can still think better of it, and pressing twice moves it once.
#[test]
fn an_interrupt_during_the_persons_move_asks_nothing_of_the_conversation() {
    if isolated("host::agent_execution::continuation::tests::an_interrupt_during_the_persons_move_asks_nothing_of_the_conversation").is_some() {
        return;
    }
    let chat = Limited::held("0", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("hold-initialize"), "").unwrap();
    });
    chat.run_out();
    chat.settled();
    let original = chat.handle(chat.chat.id);
    let end = std::thread::scope(|scope| {
        let moved = scope.spawn(|| chat.continue_on(chat.chat.id, &chat.accounts.other));
        eventually("the original ending", || original.is_completed());
        assert!(
            chat.continue_on(chat.chat.id, &chat.accounts.other)
                .is_err()
        );
        interrupted(&chat.host, chat.chat.id);
        std::fs::write(chat.root.join("initialize-release"), "").unwrap();
        moved.join().unwrap()
    });
    assert_eq!(end, Ok(ChatContinueOnReply::Withdrawn { moved: true }));
    chat.assert_moved();
    assert_eq!(chat.prompts().len(), 1);
}

#[test]
fn the_persons_move_cancels_nothing_their_provider_scheduled() {
    if isolated("host::agent_execution::continuation::tests::the_persons_move_cancels_nothing_their_provider_scheduled").is_some() {
        return;
    }
    let chat = Limited::held("0", |_, _| {});
    chat.run_out_with("USAGE_LIMIT LIMIT_BEFORE_WAKEUP");
    chat.settled();
    chat.assert_refused(&chat.accounts.other, "has something scheduled");
    chat.assert_stays(1);
}

/// Trying again can't help where the account they picked has other messages in
/// the conversation, so they aren't told to.
#[test]
fn the_person_is_told_that_the_chat_differs_on_the_account_they_chose() {
    if isolated("host::agent_execution::continuation::tests::the_person_is_told_that_the_chat_differs_on_the_account_they_chose").is_some() {
        return;
    }
    let chat = Limited::held("0", |_, _| {});
    chat.run_out();
    chat.settled();
    let copy = chat.history(&chat.accounts.other);
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::write(&copy, "another conversation\n").unwrap();
    assert_eq!(
        chat.continue_on(chat.chat.id, &chat.accounts.other),
        Err(HISTORY_DIFFERS.into())
    );
    chat.assert_stays(1);
    assert_eq!(chat.starts(&chat.accounts.other), 0);
    assert_eq!(
        std::fs::read_to_string(copy).unwrap(),
        "another conversation\n"
    );
    assert!(chat.wait().is_some(), "it still waits for its own account");
}

/// The account they picked can't open the conversation.
#[test]
fn the_persons_move_that_fails_leaves_the_conversation_where_it_was() {
    if isolated("host::agent_execution::continuation::tests::the_persons_move_that_fails_leaves_the_conversation_where_it_was").is_some() {
        return;
    }
    let chat = Limited::held("0", |accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("refuse-start"), "").unwrap();
    });
    chat.run_out();
    chat.settled();
    chat.assert_refused(&chat.accounts.other, "didn't move to that account");
    let home = chat.accounts.default.resolved_home().unwrap();
    let running = chat.running();
    assert_eq!(running.len(), 1, "{running:?}");
    assert_eq!(running[0].1, home.to_str().unwrap());
    assert_eq!(chat.prompts().len(), 1);
}

/// No conversation leaves an account whose login ran out by itself, also one
/// that nobody chose an account for.
#[test]
fn a_signed_out_conversation_goes_on_only_where_the_person_says() {
    if isolated("host::agent_execution::continuation::tests::a_signed_out_conversation_goes_on_only_where_the_person_says").is_some() {
        return;
    }
    let chat = Limited::signed_out("1", "SIGNED_OUT");
    chat.settled();
    chat.assert_stays(1);
    assert_eq!(chat.plan(None), None, "it waits for no usage");

    chat.keep_history(&[]);
    assert_eq!(
        chat.continue_on(chat.chat.id, &chat.accounts.other),
        Ok(ChatContinueOnReply::Continued)
    );
    let successor = chat.assert_moved();
    eventually("the message being read", || chat.prompts().len() == 2);
    let prompts = chat.prompts();
    assert!(
        prompts[1].contains("Continued on Work. Personal is signed out.")
            && prompts[1].contains(chat::CONTINUE_SIGNED_OUT),
        "{prompts:?}"
    );
    assert_eq!(
        account_selection::reach(&chat.host, &chat.session(successor)),
        Ok(Reach::Anywhere),
        "it still goes where there is room"
    );
}

#[test]
fn a_signed_out_conversation_keeps_the_account_picked_for_it() {
    if isolated("host::agent_execution::continuation::tests::a_signed_out_conversation_keeps_the_account_picked_for_it").is_some() {
        return;
    }
    let chat = Limited::signed_out("0", "SIGNED_OUT");
    chat.keep_history(&[]);
    assert_eq!(
        chat.continue_on(chat.chat.id, &chat.accounts.other),
        Ok(ChatContinueOnReply::Continued)
    );
    let successor = chat.assert_moved();
    assert_ne!(
        account_selection::reach(&chat.host, &chat.session(successor)),
        Ok(Reach::Anywhere)
    );
}

/// Asked to go on, the agent would find nothing to go on with.
#[test]
fn a_message_that_was_never_saved_is_left_for_the_person_to_send() {
    if isolated("host::agent_execution::continuation::tests::a_message_that_was_never_saved_is_left_for_the_person_to_send").is_some() {
        return;
    }
    let chat = Limited::signed_out("0", "SIGNED_OUT");
    assert_eq!(
        chat.continue_on(chat.chat.id, &chat.accounts.other),
        Ok(ChatContinueOnReply::Moved(chat.missing(&[0])))
    );
    let successor = chat.assert_moved();
    let handle = chat.handle(successor);
    eventually("the next process being ready", || handle.is_ready());
    assert_eq!(chat.prompts().len(), 1);
}

/// A window can still show the button when the person has signed in.
#[test]
fn a_conversation_signed_in_again_stays_where_it_is() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_signed_in_again_stays_where_it_is").is_some() {
        return;
    }
    let chat = Limited::signed_out("0", "SIGNED_OUT");
    chat.keep_history(&[]);
    let handle = chat.handle(chat.chat.id);
    std::fs::write(chat.root.join("signed-in"), "").unwrap();
    chat.command(
        chat.chat.id,
        Command::ResumeAfterLogin {
            failure: handle.failure().unwrap(),
            expected: None,
        },
    );
    eventually("the login being accepted", || handle.failure().is_none());
    chat.assert_refused(&chat.accounts.other, "works again");
    chat.assert_stays(1);
}

/// It can't work on either, though it is still listed as working.
#[test]
fn a_subagent_that_shared_the_login_does_not_keep_the_conversation() {
    if isolated("host::agent_execution::continuation::tests::a_subagent_that_shared_the_login_does_not_keep_the_conversation").is_some() {
        return;
    }
    let chat = Limited::signed_out("0", "SIGNED_OUT_BEHIND_SUBAGENT");
    chat.keep_history(&[]);
    assert!(!chat.handle(chat.chat.id).background_subagents().is_empty());
    assert_eq!(
        chat.continue_on(chat.chat.id, &chat.accounts.other),
        Ok(ChatContinueOnReply::Continued)
    );
    chat.assert_moved();
    eventually("the message being read", || chat.prompts().len() == 2);
    let stopped = std::fs::read_to_string(chat.root.join("stopped-tasks")).unwrap();
    assert_eq!(stopped.lines().count(), 1);
}

impl Limited {
    /// What the person hears of their choice where they do `meanwhile` while
    /// it waits for another conversation to move.
    fn chosen_behind_another(
        &self,
        meanwhile: impl FnOnce(),
    ) -> Result<ChatContinueOnReply, String> {
        let courier = self.continuations();
        let continuations = courier.continuations();
        continuations.state().moving = Some(moving_to(TerminalId::new()));
        std::thread::scope(|scope| {
            let chosen = scope.spawn(|| self.continue_on(self.chat.id, &self.accounts.other));
            eventually("the choice being noted", || {
                continuations.state().pressed.contains_key(&self.chat.id)
            });
            meanwhile();
            continuations.state().moving = None;
            chosen.join().unwrap()
        })
    }
}

/// What they stopped before they chose an account doesn't hold it back, and
/// what they stop after does, though its move has yet to begin.
#[test]
fn a_stop_after_the_persons_choice_holds_while_it_waits_for_its_turn() {
    if isolated("host::agent_execution::continuation::tests::a_stop_after_the_persons_choice_holds_while_it_waits_for_its_turn").is_some() {
        return;
    }
    let chat = Limited::held("0", |_, _| {});
    chat.run_out();
    chat.settled();
    let interrupted = chat.chosen_behind_another(|| interrupted(&chat.host, chat.chat.id));
    assert_eq!(
        interrupted,
        Ok(ChatContinueOnReply::Withdrawn { moved: false })
    );
    chat.assert_stays(1);
    let stopped = chat.chosen_behind_another(|| {
        chat.plan(Some(LimitWaitChange::Stop));
    });
    assert_eq!(stopped, Ok(ChatContinueOnReply::Withdrawn { moved: false }));
    chat.assert_stays(1);

    assert_eq!(
        chat.continue_on(chat.chat.id, &chat.accounts.other),
        Ok(ChatContinueOnReply::Continued)
    );
    chat.assert_moved();
    eventually("the message being read", || chat.prompts().len() == 2);
}

/// The next process doesn't have the message, whatever else they did.
#[test]
fn an_interrupt_during_the_move_still_gives_an_unsaved_message_back() {
    if isolated("host::agent_execution::continuation::tests::an_interrupt_during_the_move_still_gives_an_unsaved_message_back").is_some() {
        return;
    }
    let chat = Limited::signed_out("0", "SIGNED_OUT");
    let home = chat.accounts.other.resolved_home().unwrap();
    std::fs::write(home.join("hold-initialize"), "").unwrap();
    let original = chat.handle(chat.chat.id);
    let end = std::thread::scope(|scope| {
        let moved = scope.spawn(|| chat.continue_on(chat.chat.id, &chat.accounts.other));
        eventually("the original ending", || original.is_completed());
        interrupted(&chat.host, chat.chat.id);
        std::fs::write(chat.root.join("initialize-release"), "").unwrap();
        moved.join().unwrap()
    });
    assert_eq!(end, Ok(ChatContinueOnReply::Moved(chat.missing(&[0]))));
    chat.assert_moved();
    assert_eq!(chat.prompts().len(), 1);
}

/// The process that showed it ended, and the one opened instead doesn't have it.
#[test]
fn a_move_that_fails_gives_an_unsaved_message_back() {
    if isolated("host::agent_execution::continuation::tests::a_move_that_fails_gives_an_unsaved_message_back").is_some() {
        return;
    }
    let chat = Limited::signed_out("0", "SIGNED_OUT");
    let home = chat.accounts.other.resolved_home().unwrap();
    std::fs::write(home.join("refuse-start"), "").unwrap();
    assert_eq!(
        chat.continue_on(chat.chat.id, &chat.accounts.other),
        Ok(ChatContinueOnReply::Stayed {
            unsaved: chat.missing(&[0]),
            why: Some(COULD_NOT_MOVE.into()),
        })
    );
    let home = chat.accounts.default.resolved_home().unwrap();
    let running = chat.running();
    assert_eq!(running.len(), 1, "{running:?}");
    assert_eq!(running[0].1, home.to_str().unwrap());
}

/// No usage left is only one of the reasons.
#[test]
fn the_person_is_told_what_the_account_they_chose_lacks() {
    if isolated("host::agent_execution::continuation::tests::the_person_is_told_what_the_account_they_chose_lacks").is_some() {
        return;
    }
    let chat = Limited::held("0", |accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::NeedsLogin, 0.0);
    });
    chat.run_out();
    chat.settled();
    let other = &chat.accounts.other;
    chat.assert_refused(other, "signed in again");
    chat.accounts.keep(other, UsageStatus::Unavailable, 0.0);
    chat.assert_refused(other, "can't tell whether that account");
    chat.accounts.keep(other, UsageStatus::Limited, 1.0);
    chat.assert_refused(other, "no usage left now");
    chat.assert_stays(1);
}

/// Its owner still follows the run where the account chosen has no room.
#[test]
fn a_refused_choice_does_not_take_an_agent_over() {
    if isolated(
        "host::agent_execution::continuation::tests::a_refused_choice_does_not_take_an_agent_over",
    )
    .is_some()
    {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    let run = agent.stopped_and_undecided();
    let other = &agent.chat.accounts.other;
    agent.chat.assert_refused(other, "no usage left now");
    assert!(!agent.registry(|registry| registry.agent_is_interactive(agent.agent).unwrap()));
    assert!(agent.is_held(run));
}

/// No process of a paused conversation can tell that the person signed in
/// outside cagents, though a reading of the account can.
#[test]
fn a_paused_conversation_whose_account_was_signed_in_elsewhere_stays() {
    if isolated("host::agent_execution::continuation::tests::a_paused_conversation_whose_account_was_signed_in_elsewhere_stays").is_some() {
        return;
    }
    let chat = Limited::signed_out("0", "SIGNED_OUT");
    chat.keep_history(&[]);
    pause(&chat.handle(chat.chat.id));
    let default = &chat.accounts.default;
    chat.accounts
        .reported(default, UsageStatus::Ok, 0.1, 0.0, now() + 1);
    chat.assert_refused(&chat.accounts.other, "works again");
    assert_eq!(chat.prompts().len(), 1);
}

/// Nothing waits for usage any more by then, so only their choice can be
/// taken back.
#[test]
fn a_choice_called_off_while_it_moves_asks_nothing() {
    if isolated("host::agent_execution::continuation::tests::a_choice_called_off_while_it_moves_asks_nothing").is_some() {
        return;
    }
    let chat = Limited::signed_out("0", "SIGNED_OUT");
    chat.keep_history(&[]);
    let home = chat.accounts.other.resolved_home().unwrap();
    std::fs::write(home.join("hold-initialize"), "").unwrap();
    let original = chat.handle(chat.chat.id);
    let end = std::thread::scope(|scope| {
        let moved = scope.spawn(|| chat.continue_on(chat.chat.id, &chat.accounts.other));
        eventually("the original ending", || original.is_completed());
        assert_eq!(chat.plan(Some(LimitWaitChange::Stop)), None);
        std::fs::write(chat.root.join("initialize-release"), "").unwrap();
        moved.join().unwrap()
    });
    assert_eq!(end, Ok(ChatContinueOnReply::Withdrawn { moved: true }));
    chat.assert_moved();
    assert_eq!(chat.prompts().len(), 1);
}

/// Each was refused, and the next process has neither.
#[test]
fn every_message_refused_since_the_last_answer_comes_back() {
    if isolated("host::agent_execution::continuation::tests::every_message_refused_since_the_last_answer_comes_back").is_some() {
        return;
    }
    let chat = Limited::signed_out("0", "SIGNED_OUT");
    let handle = chat.handle(chat.chat.id);
    let turn = handle.turn_generation();
    chat.prompt(chat.chat.id, "SIGNED_OUT again");
    eventually("the second refusal", || {
        handle.turn_generation() > turn
            && !handle.turn_accepted()
            && handle.finished_at().is_some()
            && super::signed_out(Provider::Claude, &handle)
    });
    assert_eq!(
        chat.continue_on(chat.chat.id, &chat.accounts.other),
        Ok(ChatContinueOnReply::Moved(chat.missing(&[0, 1])))
    );
}

/// The account had room, and the move failed only once the agent was theirs.
#[test]
fn a_move_that_fails_says_that_the_agent_is_the_persons_now() {
    if isolated("host::agent_execution::continuation::tests::a_move_that_fails_says_that_the_agent_is_the_persons_now").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("refuse-start"), "").unwrap();
    });
    agent.stopped_and_undecided();
    let other = &agent.chat.accounts.other;
    agent.chat.assert_refused(other, TAKEN_OVER);
    assert!(agent.registry(|registry| registry.agent_is_interactive(agent.agent).unwrap()));
}

/// A choice the provider never answered counts unless it allows more.
#[test]
fn a_chat_whose_provider_ended_goes_on_in_the_narrower_of_shown_and_chosen() {
    let keeps = |shown: Option<&str>, chosen: Option<&str>| {
        mode_to_keep(
            Provider::Codex,
            shown.map(str::to_owned),
            chosen.map(str::to_owned),
        )
    };
    let (narrow, wide) = (Some("readOnly"), Some("yolo"));
    assert_eq!(keeps(wide, None).as_deref(), wide);
    assert_eq!(keeps(wide, narrow).as_deref(), narrow);
    assert_eq!(keeps(narrow, wide).as_deref(), narrow);
    assert_eq!(keeps(None, narrow), None);
    // It asks before more, but may write.
    assert_eq!(keeps(Some("untrusted/workspace-write"), narrow), None);
    assert_eq!(keeps(Some("unheard/of"), narrow), None);
}
