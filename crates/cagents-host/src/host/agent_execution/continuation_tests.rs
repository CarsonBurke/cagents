//! What a limited conversation does next, and what stops it.
use super::{
    super::{
        account_selection::tests::Accounts,
        mailbox::Courier,
        process,
        tests::{
            acp_mode, ask_by_name, fixture, fixture_after_a_reboot, fixture_served,
            fixture_with_codex_listener, install_console, isolated, isolated_retained,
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
            transcript_flush::{self, tests::flushed_lengths},
        },
        client::process_request,
        delivery::DeliveryQueue,
        model::AutomationWait,
    },
    model::{AgentId, LaunchRecipe},
    terminal_ipc::{
        ChatCloseOutcome, ClientRequest,
        named::{
            BranchAsk, BranchPlace, ChatBranchBefore, ChatBranchBeforeReply, LimitWaitChange,
            LimitWaitState, LimitWaits,
        },
    },
    test_timing::eventually,
    update::in_flight::ResumePoint,
};
use std::{
    io::Write as _,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

thread_local! {
    /// Runs once an agent's mode was read and before it is saved.
    pub(super) static BEFORE_AGENT_MODE_IS_SAVED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Runs once the mode a process shows was read, before that counts.
    pub(super) static BEFORE_A_SHOWN_MODE_COUNTS: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Runs once the record of a conversation was read and names a narrower mode,
    /// before that counts.
    pub(super) static BEFORE_A_NARROWER_MODE_COUNTS: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Whether whoever gives a process its settings waits before it looks whether
/// they were taken. Moves run on other threads than their test.
static SETTINGS_ARE_HELD: AtomicBool = AtomicBool::new(false);

pub(super) fn while_settings_are_held() {
    while SETTINGS_ARE_HELD.load(Ordering::Acquire) {
        std::thread::sleep(POLL);
    }
}

/// Holds that wait open until it is dropped, also where the test fails.
struct HeldSettings;

impl HeldSettings {
    fn hold() -> Self {
        SETTINGS_ARE_HELD.store(true, Ordering::Release);
        Self
    }
}

impl Drop for HeldSettings {
    fn drop(&mut self) {
        SETTINGS_ARE_HELD.store(false, Ordering::Release);
    }
}

const WINDOW: u64 = 1;
/// The connection of a window that was closed and is open again.
const REOPENED: u64 = 2;
/// A command that ran, and its result, as Claude keeps them.
const TOOL_RAN: &str = concat!(
    r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"make release"}}]}}"#,
    "\n",
    r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"released"}]}}"#,
    "\n",
);

/// Has Codex ask before it leaves the workspace.
#[cfg(target_os = "linux")]
const CODEX_ASKS: [&str; 4] = [
    "--ask-for-approval",
    "on-request",
    "--sandbox",
    "workspace-write",
];
#[cfg(target_os = "linux")]
const CODEX_ASKS_CONFIG: &str =
    r#"{"approvalPolicy":"on-request","sandbox":{"type":"workspaceWrite"}}"#;
#[cfg(target_os = "linux")]
const CODEX_FULL_ACCESS_CONFIG: &str =
    r#"{"approvalPolicy":"never","sandbox":{"type":"dangerFullAccess"}}"#;

/// Codex on `account` answers each message, and opens a conversation in
/// `permissions` where nothing else is asked of it.
#[cfg(target_os = "linux")]
fn codex_answers(account: &Account, permissions: &str) {
    let home = account.resolved_home().unwrap();
    for (file, contents) in [
        ("fixture-rollouts", ""),
        (
            "fixture-turn.json",
            r#"{"name":"Limited Codex","items":[],"answer":"Done."}"#,
        ),
        ("fixture-permissions.json", permissions),
    ] {
        std::fs::write(home.join(file), contents).unwrap();
    }
}

/// Why a conversation that is to be in Plan takes no message yet.
fn not_in_plan() -> String {
    "Not sent. This chat's permission mode should be Plan, and isn't yet. Choose a permission mode, then send again."
        .into()
}

/// Looks at the permission mode of every open conversation, as the courier
/// does.
fn follow_modes(host: &SharedHost) {
    for open in open_chats(host) {
        follow_mode_of(host, &open);
    }
}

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
    /// Where a Codex server listens, for as long as one can.
    sockets: Option<tempfile::TempDir>,
    /// Keeps the modes somebody picked, where the daemon does.
    picks: Option<unfinished::Writer>,
    daemon: Option<Daemon>,
}

/// What a daemon has while it runs, which must outlast the conversations it
/// runs in helpers: its lease, and through what their runs learn how a turn
/// ended.
struct Daemon {
    _notifications: crate::host::notifications::Broker,
    _lease: crate::daemon::HostLease,
}

impl Daemon {
    /// That of `host`, where a test runs conversations [as
    /// installed](isolated_retained).
    fn of(host: &SharedHost) -> Option<Self> {
        std::env::var_os("CAGENTS_RETAINED_ACTOR_FIXTURE")?;
        let proof = host.lock().unwrap().proof().clone();
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        let notifications = crate::host::notifications::Broker::start(
            host,
            crate::notifications::Application::Cagents,
        )
        .unwrap();
        host.services()
            .set_notifications(Some(notifications.handle()));
        Some(Self {
            _notifications: notifications,
            _lease: lease,
        })
    }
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

/// A Codex server under `home` that runs out on `USAGE_LIMIT`, answers any
/// other prompt, and has no goal. It keeps each prompt as [`Limited::prompts`]
/// reads it.
fn serve_codex(root: &Path, home: PathBuf) {
    // Usage is read with another command of the program, which fails here.
    let program = root.join("bin/codex");
    let script = r#"#!/bin/sh
set -eu
case " $* " in *" --listen "*) ;; *) exit 1 ;; esac
printf '%s\n' "$@" > "$HOME/../codex-arguments.partial"
mv "$HOME/../codex-arguments.partial" "$HOME/../codex-arguments"
exec /bin/sleep 100
"#;
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let root = root.to_owned();
    std::thread::spawn(move || {
        let socket = loop {
            let arguments = std::fs::read_to_string(root.join("codex-arguments"));
            if let Some(socket) = arguments
                .unwrap_or_default()
                .lines()
                .find_map(|argument| argument.strip_prefix("unix://"))
            {
                break PathBuf::from(socket);
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let listener = crate::descriptor::bind(&socket).unwrap();
        while let Ok((stream, _)) = crate::descriptor::accept(&listener) {
            let (root, home) = (root.clone(), home.clone());
            std::thread::spawn(move || {
                // Some only look whether anything listens.
                if let Ok(mut client) = tungstenite::accept(stream) {
                    while let Ok(message) = client.read() {
                        for reply in
                            codex_replies(&root, &home, message.to_text().unwrap_or_default())
                        {
                            let reply = tungstenite::Message::Text(reply.to_string().into());
                            if client.send(reply).is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
}

/// What that server sends for `request`.
fn codex_replies(root: &Path, home: &Path, request: &str) -> Vec<serde_json::Value> {
    use serde_json::json;
    const THREAD: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let Ok(request) = serde_json::from_str::<serde_json::Value>(request) else {
        return Vec::new();
    };
    let (Some(id), Some(method)) = (request.get("id"), request["method"].as_str()) else {
        return Vec::new();
    };
    let result = match method {
        "initialize" => {
            json!({"userAgent": "codex/0.166.0", "codexHome": home})
        }
        "thread/start" => json!({
            "thread": {"id": THREAD, "canAcceptDirectInput": true, "status": {"type": "idle"}},
            "model": "fixture-model",
        }),
        "thread/read" => json!({"thread": {"id": THREAD, "turns": []}}),
        "config/read" => json!({"config": {}}),
        "model/list" | "skills/list" => json!({"data": []}),
        "thread/queue/list"
        | "thread/backgroundTerminals/list"
        | "thread/list"
        | "thread/turns/list" => json!({"data": [], "nextCursor": null}),
        "thread/goal/get" => json!({"goal": null}),
        "thread/goal/clear" => json!({"cleared": true}),
        "thread/goal/set" => json!({"goal": {
            "objective": request["params"]["objective"], "status": "active",
        }}),
        "turn/start" => {
            let input = request["params"]["input"].to_string();
            let mut frames = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(root.join("user-frames"))
                .unwrap();
            writeln!(frames, "{input}").unwrap();
            let turn = uuid::Uuid::new_v4().to_string();
            let ended = if input.contains("USAGE_LIMIT") {
                json!({"id": turn, "status": "failed", "items": [], "error": {
                    "message": "You've hit your usage limit",
                    "codexErrorInfo": "usageLimitExceeded",
                }})
            } else {
                json!({"id": turn, "status": "completed", "items": [
                    {"id": "answer", "type": "agentMessage", "text": "Done."},
                ]})
            };
            return vec![
                json!({"id": id, "result": {"turn": {"id": turn}}}),
                json!({"method": "turn/completed", "params": {"threadId": THREAD, "turn": ended}}),
            ];
        }
        _ => return vec![json!({"id": id, "error": {"code": -32601, "message": "not here"}})],
    };
    vec![json!({"id": id, "result": result})]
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
        Self::installation_of(Provider::Claude)
    }

    fn installation_of(provider: Provider) -> (SharedHost, Submit, PathBuf, Accounts) {
        let (host, request, path) = fixture();
        let root = path.parent().unwrap().to_owned();
        std::fs::write(root.join("capture-user-frames"), "").unwrap();
        let accounts = Self::open_for(&host, provider);
        (host, request, root, accounts)
    }

    /// Registers those accounts of `provider`, and a window.
    fn open_for(host: &SharedHost, provider: Provider) -> Accounts {
        let accounts = Accounts::of(provider);
        accounts.edit(|registry| {
            registry.set_label(&accounts.default, Some("Personal".into()));
            registry.set_label(&accounts.other, Some("Work".into()));
        });
        accounts.keep(&accounts.default, UsageStatus::Limited, 1.0);
        accounts.keep(&accounts.other, UsageStatus::Ok, 0.1);
        host.lock().unwrap().register_client(WINDOW);
        accounts
    }

    fn held(marker: &str, prepare: impl FnOnce(&Accounts, &Path)) -> Self {
        Self::launched(&[], marker, prepare)
    }

    fn launched(arguments: &[&str], marker: &str, prepare: impl FnOnce(&Accounts, &Path)) -> Self {
        let (host, _, root, accounts) = Self::installation();
        prepare(&accounts, &root);
        let mut recipe = LaunchRecipe {
            program: root.join("bin/claude").to_str().unwrap().into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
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
        let session = chat::Session {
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
        };
        Self::started(host, root, accounts, session)
    }

    /// A Codex conversation opened to ask, on an account that has room, as the
    /// other one has. It moves by itself.
    #[cfg(target_os = "linux")]
    fn codex() -> Self {
        Self::codex_launched(&CODEX_ASKS, CODEX_ASKS_CONFIG)
    }

    /// As [`Self::codex`], launched with `arguments`, where the configuration
    /// of the account it starts on has it open in `permissions`. The other's
    /// has it ask.
    #[cfg(target_os = "linux")]
    fn codex_launched(arguments: &[&str], permissions: &str) -> Self {
        let (host, _, root, accounts) = Self::installation_of(Provider::Codex);
        super::super::tests::install_codex(&root);
        accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
        codex_answers(&accounts.default, permissions);
        codex_answers(&accounts.other, CODEX_ASKS_CONFIG);
        let mut session = chat::fresh_session(
            Provider::Codex,
            TerminalId::new(),
            root.join("project").canonicalize().unwrap(),
            &accounts.default,
        )
        .unwrap();
        let recipe = &mut session.launch.recipe;
        let arguments = arguments.iter().map(|&argument| argument.to_owned());
        recipe.arguments.extend(arguments);
        recipe
            .environment
            .insert(AUTOMATIC_MARKER.into(), "1".into());
        accounts.default.bind_launch(recipe).unwrap();
        Self::started(host, root, accounts, session)
    }

    /// The window starts `session`.
    fn started(
        host: SharedHost,
        root: PathBuf,
        accounts: Accounts,
        session: chat::Session,
    ) -> Self {
        // A retained helper takes requests only from the daemon that owns the
        // runtime directory.
        let daemon = Daemon::of(&host);
        let started = process_request(
            &host,
            WINDOW,
            ClientRequest::ChatStart {
                session,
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
            sockets: None,
            picks: None,
            daemon,
        }
    }

    /// As [`Self::waiting`], in Codex.
    fn waiting_in_codex() -> Self {
        let (sockets, host, _, path) = fixture_with_codex_listener();
        let root = path.parent().unwrap().to_owned();
        let accounts = Self::open_for(&host, Provider::Codex);
        let deliveries = runtime::Deliveries::in_memory().unwrap();
        host.services()
            .set_chat_deliveries(Some(std::sync::Arc::new(deliveries)));
        serve_codex(&root, accounts.default.resolved_home().unwrap());
        let mut session = chat::fresh_session(
            Provider::Codex,
            TerminalId::new(),
            root.join("project").canonicalize().unwrap(),
            &accounts.default,
        )
        .unwrap();
        session
            .launch
            .recipe
            .environment
            .insert(AUTOMATIC_MARKER.into(), "0".into());
        let mut chat = Self::started(host, root, accounts, session);
        chat.sockets = Some(sockets);
        let handle = chat.handle(chat.chat.id);
        eventually("Codex becoming ready", || handle.is_ready());
        chat.prompt(chat.chat.id, "USAGE_LIMIT");
        eventually("the account running out", || ran_out(&handle));
        chat.settled();
        assert_eq!(chat.plan(None), Some(LimitWaitState::Waiting));
        chat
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

    /// A window shows `chat`, as one the daemon opened again.
    fn attach(&self, chat: TerminalId) {
        let session = self.session(chat);
        process_request(&self.host, WINDOW, ClientRequest::ChatAttach { session }).unwrap();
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
                let home = ["CLAUDE_CONFIG_DIR", "CODEX_HOME"]
                    .into_iter()
                    .find_map(|name| recipe.environment.get(name));
                (*id, home.unwrap().clone())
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
            let (held, unattached) = held_runs(&self.host).unwrap();
            if held
                .values()
                .chain(&unattached)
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

    /// Another window shows the conversation. Returns when each limit it is
    /// told of ends.
    fn another_window(&self) -> std::sync::mpsc::Receiver<Option<i64>> {
        let subscriber = 9_001;
        let queue = {
            let mut state = self.host.lock().unwrap();
            let queue = state.register_client(subscriber);
            let record = state.chats.get_mut(&self.chat.id).unwrap();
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
        heard
    }

    /// Its first turn has ended well, on an account with room.
    fn worked() -> Self {
        Self::worked_as(&[])
    }

    fn worked_as(arguments: &[&str]) -> Self {
        let chat = Self::launched(arguments, "0", |accounts, _| {
            accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
        });
        let handle = chat.handle(chat.chat.id);
        eventually("the provider becoming ready", || handle.is_ready());
        let history = chat.history(&chat.accounts.default);
        std::fs::create_dir_all(history.parent().unwrap()).unwrap();
        std::fs::write(history, TOOL_RAN).unwrap();
        chat.prompt(chat.chat.id, "Hello");
        eventually("the turn ending", || {
            chat.prompts().len() == 1 && handle.finished_at().is_some() && handle.is_idle()
        });
        chat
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
            sockets: None,
            picks: None,
            daemon: None,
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

    /// Nobody ever set up the login of the CLI's own home, for which the
    /// fixture makes an empty one. Fails rather than remove anything in it.
    fn without_own_login(accounts: &Accounts) {
        let own = Account::system(accounts.default.provider);
        std::fs::remove_dir(own.resolved_home().unwrap()).unwrap();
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
        courier.continuations().state().moving = Some(moving_to(TerminalId::new()));
        // Let any pass that checked `moving` before it was set finish first,
        // so its `at_the_stop` cannot record a turn after `unseen` clears it.
        self.scan();
        let mut state = courier.continuations().state();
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

    /// `command` comes instead of the stopped turn.
    fn assert_ended_by(&self, command: &str) {
        let command = command.into();
        self.command(self.chat.id, Command::Slash { command });
        eventually("the wait ending", || {
            self.scan();
            self.wait().is_none()
        });
        self.account_is_back();
        self.assert_rests();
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
        let rows: String = std::iter::once(first)
            .chain(later)
            .map(|(uuid, text)| saved_message(&path, &uuid, text))
            .collect();
        std::fs::write(path, rows).unwrap();
    }

    fn other_has_room(&self) {
        self.accounts
            .keep(&self.accounts.other, UsageStatus::Ok, 0.0);
    }

    /// The other account has a copy of the history with `more` after it.
    /// Returns all of that.
    fn copy_history_with(&self, more: &str) -> String {
        let own = std::fs::read_to_string(self.history(&self.accounts.default)).unwrap();
        let there = self.history(&self.accounts.other);
        std::fs::create_dir_all(there.parent().unwrap()).unwrap();
        let copied = own + more;
        std::fs::write(there, &copied).unwrap();
        copied
    }

    /// A message as Claude saves it in the conversation's history.
    fn message(&self, text: &str) -> String {
        let path = self.history(&self.accounts.default);
        saved_message(&path, &uuid::Uuid::new_v4().to_string(), text)
    }

    /// Claude's history has an older message where the stopped one was.
    fn lose_stopped_message(&self) {
        let stopped = self.wait().unwrap().point.unwrap();
        let path = self.history(&self.accounts.default);
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains(stopped.turn()));
        let older = uuid::Uuid::new_v4().to_string();
        std::fs::write(&path, saved.replace(stopped.turn(), &older)).unwrap();
    }

    /// The daemon keeps the modes somebody picks from now on, as an installed
    /// one does.
    fn keep_picks(&mut self) {
        let record = self.root.join("chats.sqlite3");
        let (chats, writer) = unfinished::Handle::at(&record).unwrap();
        self.host.services().set_unfinished(Some(chats));
        self.picks = Some(writer);
    }

    /// The daemon ends, and the next one starts after the computer has.
    fn reboot(&mut self) {
        self.reboot_into("a-later-boot");
    }

    /// Codex's helper runs only in the boot the kernel names. So there the next
    /// daemon has that one, and [`Self::opened_from_before`] opens what an
    /// earlier boot left.
    fn reboot_into(&mut self, boot: &str) {
        self.reboot_after(boot, || ());
    }

    /// As [`Self::reboot_into`], where `between` runs before the next daemon.
    fn reboot_after(&mut self, boot: &str, between: impl FnOnce()) {
        self.courier = None;
        crate::host::finish_chat_shutdown(&self.host).unwrap();
        self.daemon = None;
        between();
        let (next, _, path) = match self.chat.launch.provider {
            Provider::Codex => fixture(),
            // So does Claude's, where a test runs it with one.
            _ if std::env::var_os("CAGENTS_RETAINED_ACTOR_FIXTURE").is_some() => fixture(),
            _ => fixture_served("execution-fixture", boot.into()),
        };
        crate::host::model::Registry::at(&path)
            .unwrap()
            .interrupt_unproven_agent_runs(now())
            .unwrap();
        next.lock().unwrap().register_client(WINDOW);
        self.daemon = Daemon::of(&next);
        self.host = next;
        if self.picks.take().is_some() {
            self.keep_picks();
        }
        self.courier = Some(Courier::start(&self.host).unwrap());
    }

    /// The daemon opens `session` again, which an earlier boot ran.
    #[cfg(target_os = "linux")]
    fn opened_from_before(&self, session: &chat::Session) -> TerminalId {
        let mut session = session.clone();
        session.proof.as_mut().unwrap().boot_id = "an-earlier-boot".into();
        let opened = resume::reopen(&self.host, &session, resume::Basis::Boot).unwrap();
        opened.session.id
    }

    /// The daemon is killed, and the next one starts in the same boot. Returns
    /// the killed one's state, whose provider goes on.
    fn killed(&mut self) -> SharedHost {
        self.courier = None;
        let (next, _, path) = fixture();
        crate::host::model::Registry::at(&path)
            .unwrap()
            .interrupt_unproven_agent_runs(now())
            .unwrap();
        next.lock().unwrap().register_client(WINDOW);
        let killed = std::mem::replace(&mut self.host, next);
        self.courier = Some(Courier::start(&self.host).unwrap());
        killed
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

    /// Whether a limit stops the conversation, as both its standing and a
    /// listing say, and what the listing says of it.
    fn listed_limit(&self) -> Option<UsageLimit> {
        let id = self.running_chat();
        let standing = super::super::standings(&self.host)
            .into_iter()
            .find_map(|(chat, standing)| (chat == id).then_some(standing))
            .expect("it is hosted");
        let listing = super::super::directory::sessions(
            &self.host,
            &Authority::default(),
            crate::agent_execution::directory::Scope::All,
        );
        let member = listing
            .unwrap()
            .sessions
            .into_iter()
            .find(|member| member.session.id == id)
            .expect("it is listed");
        assert_eq!(
            member.limit.is_some(),
            standing == Standing::Limited,
            "{standing:?}"
        );
        member.limit
    }

    fn running_chat(&self) -> TerminalId {
        let running = self.running();
        let [(chat, _)] = running.as_slice() else {
            panic!("one process runs the conversation: {running:?}");
        };
        *chat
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
        // A look at what it waits for counts as moving until it ends.
        eventually("the look ending", || {
            !self.continuations().continuations().moving()
        });
        let home = self.accounts.default.resolved_home().unwrap();
        assert_eq!(
            self.running(),
            [(self.chat.id, home.to_str().unwrap().to_owned())]
        );
        // One asked to go on where it is notes the prompt within its turn.
        let handle = self.handle(self.chat.id);
        eventually("its turn ending", || !handle.turn_accepted());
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

    /// It moves, and is asked to go on from what the other account `had`.
    fn assert_goes_on_with_the_copy(&self, had: &str) {
        eventually("the conversation being asked to go on", || {
            self.scan();
            self.prompts().len() == 2
        });
        self.assert_moved();
        let there = std::fs::read_to_string(self.history(&self.accounts.other)).unwrap();
        assert!(there.starts_with(had), "{there}");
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

    /// The window closes, with whatever it holds, and what it sent last has
    /// long arrived.
    fn close_window(&self) {
        self.host.lock().unwrap().unregister_client(WINDOW);
        std::thread::sleep(Duration::from_millis(1100));
    }

    /// It is open again and shows the conversation in `chat`.
    fn open_window(&self, chat: TerminalId) {
        self.host.lock().unwrap().register_client(REOPENED);
        self.show_in(REOPENED, chat);
    }

    /// What the person lines up there, or lets go.
    fn reopened_window_holds(&self, chat_id: TerminalId, held: bool) {
        let request = ClientRequest::ChatHoldsFollowups { chat_id, held };
        process_request(&self.host, REOPENED, request).unwrap();
    }

    /// What the person sends there.
    fn reopened_window_sends(&self, chat_id: TerminalId, text: &str) {
        let command = Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        };
        let request = ClientRequest::ChatCommand { chat_id, command };
        process_request(&self.host, REOPENED, request).unwrap();
    }

    fn assert_wait_ends(&self) {
        eventually("the wait ending", || {
            self.scan();
            self.wait().is_none()
        });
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
        self.show_in(WINDOW, successor);
    }

    fn show_in(&self, window: u64, successor: TerminalId) {
        eventually("the pane showing the conversation", || {
            let session = self.session(successor);
            match process_request(&self.host, window, ClientRequest::ChatAttach { session }) {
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
    let heard = chat.another_window();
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
    Limited::without_own_login(&chat.accounts);
    let has_room = || {
        let accounts = AccountSelection::current(&chat.host).unwrap();
        others_have_room(
            &chat.host,
            &accounts,
            BTreeSet::new(),
            &chat.chat,
            &chat.accounts.default.id(),
            (None, None),
            |other| history_stays(&chat.chat, other, false).is_some(),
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

/// Nothing writes to the history of a removed account any more. So one the other
/// account went on with, or that Codex compressed, keeps nothing from it.
#[test]
fn a_removed_accounts_history_goes_where_one_in_use_would_stay() {
    if isolated("host::agent_execution::continuation::tests::a_removed_accounts_history_goes_where_one_in_use_would_stay").is_some() {
        return;
    }
    let (chat, rollout) = Limited::stopped_codex();
    let (source, Accounts { default, other, .. }) = (&chat.chat, &chat.accounts);
    let own = std::fs::read(&rollout).unwrap();
    let home = |account: &Account| account.resolved_home().unwrap();
    let there = home(other).join(rollout.strip_prefix(home(default)).unwrap());
    std::fs::create_dir_all(there.parent().unwrap()).unwrap();
    for (kept, goes) in [
        ([&own[..], b"{}\n"].concat(), true),
        (b"another conversation\n".to_vec(), false),
    ] {
        std::fs::write(&there, kept).unwrap();
        assert!(history_refused(source, other, false));
        assert!(!can_stage(source, other, false));
        assert_eq!(history_refused(source, other, true), !goes);
        assert_eq!(can_stage(source, other, true), goes);
    }
    std::fs::remove_file(there).unwrap();

    let compressed = zstd::stream::encode_all(&own[..], 3).unwrap();
    std::fs::write(rollout.with_extension("jsonl.zst"), compressed).unwrap();
    std::fs::remove_file(rollout).unwrap();
    assert!(history_stays(source, other, false).is_some());
    assert_eq!(history_stays(source, other, true), None);
    assert!(can_stage(source, other, true));
}

/// Only the move itself compares what both accounts have of a conversation.
/// Where that differs, it isn't tried again.
#[test]
fn a_conversation_that_differs_on_the_other_account_waits_for_its_own() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_that_differs_on_the_other_account_waits_for_its_own").is_some() {
        return;
    }
    let chat = Limited::held("1", |accounts, _| Limited::without_own_login(accounts));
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

/// A later daemon seeing the same or an earlier stop must not overwrite
/// `WaitPhase::Asking` back to `WaitPhase::Waiting` even when `point` does not
/// match or is absent.
#[test]
fn follow_stop_preserves_asking_phase() {
    if isolated("host::agent_execution::continuation::tests::follow_stop_preserves_asking_phase")
        .is_some()
    {
        return;
    }
    let mut chat = Limited::waiting();
    chat.courier = None;
    chat.change_wait(|wait| {
        wait.phase = WaitPhase::Asking;
        wait.point = None;
    });
    let before = chat.wait().unwrap();
    assert_eq!(before.phase, WaitPhase::Asking);
    let turn = Turn::of(&chat.host, chat.chat.id).unwrap();
    let fresh = Continuations::default();
    let earlier = before.stopped_ms.saturating_sub(1);
    fresh
        .follow_stop(
            &chat.host,
            chat.chat.id,
            Stop::new(turn, earlier),
            None,
            now(),
        )
        .unwrap();
    let after = chat.wait().unwrap();
    assert_eq!(after.phase, WaitPhase::Asking);
    assert_eq!(after.stopped_ms, before.stopped_ms);

    // A genuinely newer stop still replaces the wait as Waiting.
    let later = before.stopped_ms + 1;
    fresh
        .follow_stop(
            &chat.host,
            chat.chat.id,
            Stop::new(turn, later),
            None,
            now(),
        )
        .unwrap();
    let replaced = chat.wait().unwrap();
    assert_eq!(replaced.phase, WaitPhase::Waiting);
    assert_eq!(replaced.stopped_ms, later);
}

#[test]
fn ask_outcome_treats_already_taken_as_asked_without_reverting() {
    let chat = TerminalId::new();
    let lineage = Lineage(chat);
    assert_eq!(
        limit_wait_prompt_name(lineage, 12_345),
        format!("limit-wait:{lineage}:12345")
    );

    let mut reverted = false;
    let taken = ask_outcome(
        chat,
        Err(runtime::Rejection::Refused(runtime::ALREADY_TAKEN.into())),
        || {
            reverted = true;
            Ok(())
        },
    );
    assert_eq!(taken, Ok(Some(After::Asked)));
    assert!(!reverted);

    let refused = ask_outcome(
        chat,
        Err(runtime::Rejection::Refused("busy".into())),
        || {
            reverted = true;
            Ok(())
        },
    );
    assert_eq!(refused, Err("busy".into()));
    assert!(reverted);

    reverted = false;
    let unsure = ask_outcome(
        chat,
        Err(runtime::Rejection::Unacknowledged("timed out".into())),
        || {
            reverted = true;
            Ok(())
        },
    );
    assert_eq!(unsure, Ok(Some(After::Unsure)));
    assert!(!reverted);

    let sent = ask_outcome(chat, Ok(()), || {
        reverted = true;
        Ok(())
    });
    assert_eq!(sent, Ok(None));
    assert!(!reverted);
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

/// Asking Codex for its goal, or a `/goal` it refuses, begins nothing that
/// comes instead of the stopped turn.
#[test]
fn a_question_leaves_the_wait_as_it_was() {
    if isolated("host::agent_execution::continuation::tests::a_question_leaves_the_wait_as_it_was")
        .is_some()
    {
        return;
    }
    let chat = Limited::waiting_in_codex();
    let chat_id = chat.chat.id;
    let slash = |command: &str| Command::Slash {
        command: command.into(),
    };
    chat.command(chat_id, slash("/goal"));
    chat.prompt(chat_id, "/GOAL ");
    // As the composer sends it.
    process_request(
        &chat.host,
        WINDOW,
        ClientRequest::ChatDeliver {
            chat_id,
            command: slash("/goal"),
            delivery: uuid::Uuid::new_v4(),
        },
    )
    .unwrap();
    chat.assert_rests();
    assert_eq!(chat.plan(None), Some(LimitWaitState::Waiting));

    // What it refuses is the last thing that went wrong there, which says
    // nothing about usage.
    let edit = ClientRequest::ChatCommand {
        chat_id,
        command: slash("/goal edit"),
    };
    assert!(process_request(&chat.host, WINDOW, edit).is_err());
    let handle = chat.handle(chat_id);
    eventually("the refusal being shown", || !ran_out(&handle));
    chat.assert_rests();
    assert_eq!(chat.plan(None), Some(LimitWaitState::Waiting));

    chat.account_is_back();
    chat.assert_goes_on_where_it_is();
}

/// The person stopped it, and asking for the goal takes nothing of that back.
#[test]
fn a_question_leaves_a_stop_as_it_was() {
    if isolated("host::agent_execution::continuation::tests::a_question_leaves_a_stop_as_it_was")
        .is_some()
    {
        return;
    }
    let chat = Limited::waiting_in_codex();
    let id = chat.chat.id;
    let (chats, _writer) = unfinished::Handle::at(&chat.root.join("chats.sqlite3")).unwrap();
    chat.host.services().set_unfinished(Some(chats));
    let halted = || {
        with_registry(&chat.host, |registry| {
            unfinished::is_halted(&chat.host, registry, id)
        })
    };
    chat.plan(Some(LimitWaitChange::Stop));
    assert_eq!(halted(), Ok(Some(true)));
    chat.command(
        id,
        Command::Slash {
            command: "/goal".into(),
        },
    );
    chat.prompt(id, "/goal");
    assert_eq!(halted(), Ok(Some(true)));
    assert_eq!(chat.plan(None), Some(LimitWaitState::Ended));
    chat.account_is_back();
    chat.assert_rests();

    // Telling it something does.
    chat.prompt(id, "/goal clear");
    assert_eq!(halted(), Ok(Some(false)));
}

/// Only a command that directs the agent takes it over from its owner.
#[test]
fn a_question_leaves_an_agent_to_its_owner() {
    if isolated(
        "host::agent_execution::continuation::tests::a_question_leaves_an_agent_to_its_owner",
    )
    .is_some()
    {
        return;
    }
    let (sockets, host, mut request, path) = fixture_with_codex_listener();
    let root = path.parent().unwrap().to_owned();
    let accounts = Limited::open_for(&host, Provider::Codex);
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    serve_codex(&root, accounts.default.resolved_home().unwrap());
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Codex;
    spec.account = Some(accounts.default.id());
    let courier = Some(Courier::start(&host).unwrap());
    let run = submitted(&host, request);
    assert_eq!(run_ended(&host, run.id).state, RunState::Succeeded);
    let id = session(&host, run.agent);
    let shown = {
        let mut state = host.lock().unwrap();
        let record = state.chats.get_mut(&id).unwrap();
        record.stream().subscribers.insert(WINDOW, false);
        record.current_session()
    };
    let chat = Limited {
        host,
        root,
        accounts,
        chat: shown,
        conversation: OnceLock::new(),
        courier,
        sockets: Some(sockets),
        picks: None,
        daemon: None,
    };
    let taken = || {
        with_registry(&chat.host, |registry| {
            registry.agent_is_interactive(run.agent)
        })
    };
    chat.prompt(id, "/goal");
    assert_eq!(taken(), Ok(false));
    chat.prompt(id, "/goal clear");
    assert_eq!(taken(), Ok(true));
}

/// A message takes a move back that the daemon began. A question doesn't, so
/// it is told to come again instead.
#[test]
fn a_question_during_a_move_is_refused_and_leaves_the_move() {
    if isolated("host::agent_execution::continuation::tests::a_question_during_a_move_is_refused_and_leaves_the_move").is_some() {
        return;
    }
    let chat = Limited::waiting_in_codex();
    let id = chat.chat.id;
    let courier = chat.continuations();
    courier.continuations().state().moving = Some(Moving {
        source: id,
        turn: Turn::of(&chat.host, id),
        successor: None,
        ..moving_to(id)
    });
    chat.host
        .lock()
        .unwrap()
        .account_moves
        .insert(id, TerminalId::new());
    let refused = process_request(
        &chat.host,
        WINDOW,
        ClientRequest::ChatCommand {
            chat_id: id,
            command: Command::Slash {
                command: "/goal".into(),
            },
        },
    )
    .map(drop)
    .unwrap_err();
    assert_eq!(refused.message, super::super::CHANGING_ACCOUNTS);
    let moving = courier.continuations().state().moving.take().unwrap();
    assert!(!moving.wrote);
    chat.host.lock().unwrap().account_moves.remove(&id);
    assert_eq!(chat.plan(None), Some(LimitWaitState::Waiting));
}

#[test]
fn clearing_the_goal_ends_the_wait() {
    if isolated("host::agent_execution::continuation::tests::clearing_the_goal_ends_the_wait")
        .is_some()
    {
        return;
    }
    Limited::waiting_in_codex().assert_ended_by("/goal clear");
}

#[test]
fn a_new_goal_ends_the_wait() {
    if isolated("host::agent_execution::continuation::tests::a_new_goal_ends_the_wait").is_some() {
        return;
    }
    Limited::waiting_in_codex().assert_ended_by("/goal Fix the build");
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

/// The process it has since the reboot reports no limit, and the saved wait
/// says when it goes on.
#[test]
fn a_conversation_opened_after_a_reboot_is_limited_until_it_goes_on() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_opened_after_a_reboot_is_limited_until_it_goes_on").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    chat.open_again();
    let until = now() / 1000 * 1000 + 7_200_000;
    chat.change_wait(|wait| wait.waits_for.as_mut().unwrap().until_ms = Some(until));
    let limit = chat.listed_limit().expect("it waits for usage");
    assert_eq!(limit.summary, "Claude usage limit reached");
    assert_eq!(limit.resets_at, Some(until as i64 / 1000));
    chat.account_is_back();
    chat.assert_goes_on_where_it_is();
    assert_eq!(chat.listed_limit(), None);
}

/// The person's own turn ends that before the daemon looks at the wait again.
#[test]
fn a_conversation_the_person_went_on_with_is_limited_no_more() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_the_person_went_on_with_is_limited_no_more").is_some() {
        return;
    }
    let mut chat = Limited::waiting_over_a_reboot(&[]);
    chat.open_again();
    chat.show(chat.chat.id);
    assert!(chat.listed_limit().is_some());
    // Nothing looks at the wait from here on.
    chat.courier = None;
    chat.prompt(chat.chat.id, "something else");
    let handle = chat.handle(chat.chat.id);
    eventually("the turn ending", || handle.finished_at().is_some());
    assert!(chat.wait().is_some());
    assert_eq!(chat.listed_limit(), None);
}

/// Nor is one that nothing starts by itself any more.
#[test]
fn a_conversation_that_stays_stopped_after_a_reboot_is_not_limited() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_that_stays_stopped_after_a_reboot_is_not_limited").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    chat.open_again();
    chat.plan(Some(LimitWaitChange::Stop));
    assert_eq!(chat.listed_limit(), None);
    chat.plan(Some(LimitWaitChange::Again));
    assert!(chat.listed_limit().is_some());
    chat.assert_rests();
    chat.reset_passed(Duration::from_secs(25 * 60 * 60));
    assert_eq!(chat.plan(None), Some(LimitWaitState::Overdue));
    assert_eq!(chat.listed_limit(), None);
}

/// It only waits for its turn, under an account that has usage.
#[test]
fn a_conversation_that_moved_and_waits_for_a_follow_up_is_not_limited() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_that_moved_and_waits_for_a_follow_up_is_not_limited").is_some() {
        return;
    }
    let (chat, _) = Limited::moved_with_a_follow_up();
    assert_eq!(chat.listed_limit(), None);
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
    let chat = paused_wait_on_a_removed_account();
    let starts = chat.starts(&chat.accounts.default);
    chat.other_has_room();
    chat.look_now();
    eventually("the conversation being asked to go on", || {
        chat.scan();
        chat.prompts().len() == 2
    });
    chat.assert_moved();
    assert!(chat.prompts()[1].contains("Continued on Work. Personal was archived."));
    assert_eq!(chat.starts(&chat.accounts.default), starts);
}

/// A row of the Claude history at `path` for the message `uuid`.
fn saved_message(path: &Path, uuid: &str, text: &str) -> String {
    let row = serde_json::json!({
        "type": "user", "sessionId": path.file_stem().unwrap().to_str(), "uuid": uuid,
        "parentUuid": null, "timestamp": "2026-11-01T00:00:00.000Z",
        "message": {"role": "user", "content": text},
    });
    format!("{row}\n")
}

/// A wait whose conversation is paused and whose account was removed. It has
/// nowhere to go until the other has room.
fn paused_wait_on_a_removed_account() -> Limited {
    let chat = Limited::held("1", |accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    chat.run_out();
    chat.settled();
    let chat = chat.over_a_reboot(&[]);
    chat.pause_reopened();
    chat.remove_account();
    chat
}

/// The account's chats were copied when it was removed.
#[test]
fn a_wait_on_a_removed_account_goes_on_from_an_unchanged_copy() {
    if isolated("host::agent_execution::continuation::tests::a_wait_on_a_removed_account_goes_on_from_an_unchanged_copy").is_some() {
        return;
    }
    let chat = paused_wait_on_a_removed_account();
    chat.copy_history_with("");
    chat.other_has_room();
    chat.look_now();
    eventually("the conversation being asked to go on", || {
        chat.scan();
        chat.prompts().len() == 2
    });
    chat.assert_moved();
}

/// Someone opened the copy from the saved chats and went on there. That is a
/// conversation of its own, so nothing ended this wait.
#[test]
fn a_wait_on_a_removed_account_asks_nothing_where_someone_went_on_with_the_copy() {
    if isolated("host::agent_execution::continuation::tests::a_wait_on_a_removed_account_asks_nothing_where_someone_went_on_with_the_copy").is_some() {
        return;
    }
    let chat = paused_wait_on_a_removed_account();
    let later = chat.copy_history_with(&chat.message("Went on over here"));
    chat.other_has_room();
    chat.assert_rests();
    eventually("the wait ending", || {
        chat.scan();
        chat.wait().is_none()
    });
    assert_eq!(chat.starts(&chat.accounts.other), 0);
    let there = std::fs::read_to_string(chat.history(&chat.accounts.other)).unwrap();
    assert_eq!(there, later);
}

/// The copy has more, which may not be a message: that is the person's to tell.
#[test]
fn a_wait_on_a_removed_account_goes_on_only_when_told_where_the_copy_has_anything_more() {
    if isolated("host::agent_execution::continuation::tests::a_wait_on_a_removed_account_goes_on_only_when_told_where_the_copy_has_anything_more").is_some() {
        return;
    }
    let chat = paused_wait_on_a_removed_account();
    let later = chat.copy_history_with("{}\n");
    chat.other_has_room();
    chat.assert_rests();
    assert_eq!(chat.starts(&chat.accounts.other), 0);
    let there = std::fs::read_to_string(chat.history(&chat.accounts.other)).unwrap();
    assert_eq!(there, later);
    chat.plan(Some(LimitWaitChange::Start));
    chat.assert_goes_on_with_the_copy(&later);
}

/// The person's own word to go on counts where someone went on, too.
#[test]
fn a_wait_on_a_removed_account_goes_on_with_a_longer_copy_when_told() {
    if isolated("host::agent_execution::continuation::tests::a_wait_on_a_removed_account_goes_on_with_a_longer_copy_when_told").is_some() {
        return;
    }
    let chat = paused_wait_on_a_removed_account();
    let later = chat.copy_history_with(&chat.message("Went on over here"));
    chat.assert_rests();
    chat.started_while_accounts_are_read(|| chat.other_has_room());
    chat.assert_goes_on_with_the_copy(&later);
}

/// It was finding out by itself, which by itself ends the wait.
#[test]
fn start_counts_while_the_daemon_finds_that_someone_went_on_with_the_copy() {
    if isolated("host::agent_execution::continuation::tests::start_counts_while_the_daemon_finds_that_someone_went_on_with_the_copy").is_some() {
        return;
    }
    let chat = paused_wait_on_a_removed_account();
    let later = chat.copy_history_with(&chat.message("Went on over here"));
    chat.assert_rests();
    let reservations = Arc::clone(chat.host.account_reservations());
    let routing = account_selection::Routing::lock(&reservations);
    let unused = Arc::strong_count(&reservations);
    chat.other_has_room();
    chat.continuations().continuations().look_now();
    chat.continuations().wake();
    eventually("an account being looked for", || {
        Arc::strong_count(&reservations) > unused
    });
    chat.plan(Some(LimitWaitChange::Start));
    drop(routing);
    chat.assert_goes_on_with_the_copy(&later);
}

/// A paused agent whose account was removed.
fn paused_on_a_removed_account() -> (Limited, Begin, AgentId) {
    let (chat, id, agent) = idle_on_an_account();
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
    (chat, begin, agent)
}

/// A chat at rest whose account can be removed.
fn idle_on_an_account() -> (Limited, TerminalId, AgentId) {
    let (host, request, root, accounts) = Limited::installation();
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    let daemon = Daemon::of(&host);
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
        sockets: None,
        picks: None,
        daemon,
    };
    let history = chat.history(&chat.accounts.default);
    std::fs::create_dir_all(history.parent().unwrap()).unwrap();
    std::fs::write(history, "{}\n").unwrap();
    (chat, id, run.agent)
}

#[test]
fn an_antigravity_chat_is_only_said_to_go_on_in_a_mode_that_is_certain() {
    let [asks, edits] = ["default", "acceptEdits"];
    for (saved, left, launched, goes_on_in) in [
        (Some(asks), None, Some(edits), Some(asks)),
        // Nothing tells whether the person chose that.
        (Some(edits), None, Some(asks), None),
        (Some(edits), Some(edits), Some(asks), Some(edits)),
        (Some(edits), Some(asks), Some(asks), None),
        (None, Some(edits), Some(asks), Some(edits)),
        (None, None, Some(asks), Some(asks)),
        (None, None, None, None),
    ] {
        let [saved, left, launched] = [saved, left, launched].map(|mode| mode.map(str::to_owned));
        let case = format!("{saved:?} {left:?} {launched:?}");
        let told = antigravity_goes_on_in(saved, left, launched);
        assert_eq!(told.as_deref(), goes_on_in, "{case}");
    }
}

/// A helper can be killed once its conversation went to a mode that allows less,
/// before the daemon keeps that of its agent. The conversation's own record
/// tells, and counts then.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_mode_that_a_killed_helper_saved_counts_before_the_one_kept() {
    if isolated_retained() {
        return;
    }
    chat::protocol::save_facts_in_this_test();
    let (host, mut request, path) = fixture();
    let _daemon = Daemon::of(&host);
    let root = path.parent().unwrap();
    acp_mode::install_fixture_scripts(root);
    acp_mode::install_fixture_provider(root, "agy", "agy");
    let account = crate::agent::antigravity::settings_path(None, &root.join("home"));
    std::fs::create_dir_all(account.parent().unwrap()).unwrap();
    std::fs::write(&account, r#"{"toolPermission":"strict"}"#).unwrap();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Antigravity;
    spec.permission_mode = Some("acceptEdits".into());
    let run = submitted(&host, request);
    assert_eq!(run_ended(&host, run.id).state, RunState::Succeeded);
    let id = session(&host, run.agent);
    let handle = host.chat_presentation().handle(id).unwrap();
    let is_in = |mode: &str| handle.permission_mode().as_deref() == Some(mode);
    eventually("its mode", || is_in("acceptEdits"));
    // As the courier does whenever a turn has ended.
    keep_agent_mode(&host, id, &handle);
    let kept = || with_registry(&host, |registry| registry.agent_chosen_mode(run.agent)).unwrap();
    assert_eq!(kept().as_deref(), Some("acceptEdits"));

    // What it goes to by itself, nobody tells the daemon to keep.
    let mode = "default".into();
    handle.command(Command::SetPermissionMode { mode }).unwrap();
    eventually("the mode it goes to", || is_in("default"));
    let helper = handle.actor_identity().unwrap().record;
    let read = host.lock().unwrap().chats[&id].current_session();
    // SAFETY: the PID names this chat's own helper, which still runs until this
    // signal ends it.
    assert_eq!(unsafe { libc::kill(helper.holder.pid, libc::SIGKILL) }, 0);
    eventually("the end of the helper and its provider", || {
        !helper.holder.is_current() && !helper.root.is_current()
    });
    eventually("the loss being noticed", || handle.lost_helper());
    // A last look at one that was lost tells nothing of its mode.
    last_look(&host, id);
    assert_eq!(kept().as_deref(), Some("acceptEdits"));
    // Nothing proves how it ended, so a window that only reads the chat
    // meanwhile isn't told the one that was kept.
    assert_eq!(goes_on_with(&host, &read).mode, None);
    drop(handle);
    assert!(!crate::host::chat::retained_actor::settle_lost_helpers(
        &host
    ));

    let next = submitted(&host, follow_up(run.agent, "Continue as before"));
    assert_eq!(run_ended(&host, next.id).state, RunState::Succeeded);
    let id = session(&host, run.agent);
    let handle = host.chat_presentation().handle(id).unwrap();
    assert_eq!(handle.permission_mode().as_deref(), Some("default"));
    assert_eq!(kept().as_deref(), Some("default"));
    let place = place(&host, id).unwrap();
    assert_eq!(
        goes_on_with_less(&host, &place, &handle),
        Some(chat::failure::mode_used_last(
            Provider::Antigravity,
            Some("default"),
            "acceptEdits"
        ))
    );
    crate::host::finish_chat_shutdown(&host).unwrap();
}

/// A process with a helper of its own leaves that when it is paused, which
/// doesn't count as the conversation still running.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_paused_agent_whose_account_was_removed_opens_under_another() {
    if isolated_retained() {
        return;
    }
    let (chat, begin, agent) = paused_on_a_removed_account();
    let courier = chat.continuations();
    let source = &begin.wait.session;
    let replacement = replacement(&chat, source);
    let successor = replacement.id;
    let attempt = attempt(&chat, &courier, &begin);
    let opened = attempt.open_elsewhere(source, replacement).unwrap();
    assert_eq!(opened.map(|session| session.id), Some(successor));
    assert_eq!(session(&chat.host, agent), successor);
    assert_eq!(chat.assert_moved(), successor);
    let Accounts { default, other, .. } = &chat.accounts;
    assert_eq!((chat.starts(default), chat.starts(other)), (1, 1));
}

/// Its pane stays, and its next message opens it under another account.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn an_idle_chat_does_not_keep_its_account_from_being_removed() {
    if isolated_retained() {
        return;
    }
    let (chat, id, _) = idle_on_an_account();
    let handle = chat.handle(id);
    eventually("the removal being let through", || {
        crate::host::AccountReservation::for_operation(
            &chat.host,
            &crate::account::remote::Operation::Archive {
                id: chat.accounts.default.id(),
                move_to: None,
            },
        )
        .is_ok()
    });
    assert!(handle.provider_parked());
    assert!(chat.host.lock().unwrap().chats.contains_key(&id));
}

/// Asked for by the person's next message, which the daemon answers as it
/// does its own attempt: with the conversation, not an empty one.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_chat_whose_account_was_removed_takes_its_history_along() {
    if isolated_retained() {
        return;
    }
    let (chat, begin, _) = paused_on_a_removed_account();
    continue_as_the_person(&chat, &begin);
}

/// Its history was copied when the account was removed, and someone went on
/// with it there before they opened it here again.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_chat_whose_account_was_removed_goes_on_from_what_the_other_account_has() {
    if isolated_retained() {
        return;
    }
    let (chat, begin, _) = paused_on_a_removed_account();
    let own = std::fs::read_to_string(chat.history(&chat.accounts.default)).unwrap();
    let there = chat.history(&chat.accounts.other);
    std::fs::create_dir_all(there.parent().unwrap()).unwrap();
    let went_on = format!("{own}{{\"type\":\"later\"}}\n");
    std::fs::write(&there, &went_on).unwrap();
    // One of its subagents went on there too, and another was left out.
    let subagent = |account, name: &str| {
        let directory = chat.history(account).with_extension("").join("subagents");
        std::fs::create_dir_all(&directory).unwrap();
        directory.join(name)
    };
    let (default, other) = (&chat.accounts.default, &chat.accounts.other);
    for name in ["agent-a1.jsonl", "agent-b2.jsonl"] {
        std::fs::write(subagent(default, name), "asked\n").unwrap();
    }
    std::fs::write(subagent(other, "agent-a1.jsonl"), "asked\nlater\n").unwrap();
    continue_as_the_person(&chat, &begin);
    let kept = std::fs::read_to_string(there).unwrap();
    assert!(kept.starts_with(&went_on), "{kept}");
    let moved = |name| std::fs::read_to_string(subagent(other, name)).unwrap();
    assert_eq!(moved("agent-a1.jsonl"), "asked\nlater\n");
    assert_eq!(moved("agent-b2.jsonl"), "asked\n");
}

fn continue_as_the_person(chat: &Limited, begin: &Begin) {
    let source = begin.wait.session.clone();
    let replacement = replacement(chat, &source);
    let successor = replacement.id;
    let answer = crate::host::chat::recover_account(
        &chat.host,
        1,
        source,
        replacement,
        None,
        Default::default(),
    )
    .unwrap();
    let ServerResponse::ChatAttached { session, .. } = answer else {
        panic!("the conversation wasn't attached")
    };
    assert_eq!(session.id, successor);
    assert_eq!(chat.assert_moved(), successor);
}

/// The account found for a conversation whose own was removed can begin to bill
/// each use after that. Nothing opens it there until it doesn't any more.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_conversation_is_not_opened_under_an_account_that_has_begun_to_bill() {
    if isolated_retained() {
        return;
    }
    let (chat, mut begin, agent) = paused_on_a_removed_account();
    // Whether what stopped it was carried on isn't what this is about.
    begin.pressed = true;
    begin.saved = false;
    let courier = chat.continuations();
    let source = &begin.wait.session;
    let replacement = replacement(&chat, source);
    let successor = replacement.id;
    let other = &chat.accounts.other;
    let mut attempt = attempt(&chat, &courier, &begin);
    let mut open = || {
        attempt
            .recover_removed(source, replacement.clone(), other, &Kept::default())
            .map(|session| session.id)
            .map_err(|outcome| outcome.after)
    };
    chat.accounts.bills_each_use(other, now());
    assert_eq!(open(), Err(After::Look));
    assert_eq!(session(&chat.host, agent), source.id);
    assert_eq!(chat.starts(other), 0);
    // Nothing else kept it.
    chat.accounts
        .reported(other, UsageStatus::Ok, 0.1, 0.0, now() + 1);
    assert_eq!(open(), Ok(successor));
    assert_eq!(chat.assert_moved(), successor);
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
    chat.lose_stopped_message();
    chat.account_is_back();
    chat.assert_rests();
    assert_eq!(chat.plan(None), Some(LimitWaitState::Unsure));
    chat.plan(Some(LimitWaitChange::Start));
    chat.assert_goes_on_where_it_is();
}

/// The person opens that conversation before its account is back. Its windows
/// learn that it no longer goes on by itself.
#[test]
fn a_window_is_told_when_the_person_has_to_decide() {
    if isolated("host::agent_execution::continuation::tests::a_window_is_told_when_the_person_has_to_decide").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    chat.lose_stopped_message();
    let session = chat.wait().unwrap().session;
    // Its history tells nothing until its provider is ready.
    std::fs::write(chat.root.join("hold-initialize"), "").unwrap();
    std::thread::scope(|scope| {
        let opened =
            scope.spawn(|| resume::reopen(&chat.host, &session, resume::Basis::Prompt).map(drop));
        eventually("the conversation being opened", || {
            let state = chat.host.lock().unwrap();
            state.chats.contains_key(&chat.chat.id)
        });
        chat.scan();
        let heard = chat.another_window();
        // One that has just begun to show it is told once in any case.
        eventually("the window knowing of no limit", || {
            chat.scan();
            heard.try_recv().is_ok()
        });
        assert_eq!(chat.plan(None), Some(LimitWaitState::Waiting));
        chat.arrive();
        opened.join().unwrap().unwrap();
        eventually("the window being told again", || {
            chat.scan();
            heard.try_recv().is_ok()
        });
    });
    assert_eq!(chat.plan(None), Some(LimitWaitState::Unsure));
    assert_eq!(chat.prompts().len(), 1);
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
    assert_eq!(send().map(drop).map_err(String::from), Err(not_in_plan()));
    std::fs::remove_file(refusal).unwrap();
    send().map_err(String::from).unwrap().finish(false);
    assert_eq!(handle.permission_mode().as_deref(), Some("plan"));
    let conversation = moved.launch.session_id.unwrap();
    let modes = chat.host.services().owed_modes();
    assert_eq!(modes.get(&conversation), None);
    let kept = with_registry(&chat.host, |registry| registry.owed_modes()).unwrap();
    assert_eq!(
        kept.get(&conversation).map(String::as_str),
        Some("plan"),
        "the process after this one starts as launched too"
    );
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

/// A window that closed still has the message, and sends it once it is open
/// again. Whatever it holds then comes instead of the old turn.
#[test]
fn a_message_lined_up_in_a_closed_window_goes_ahead_once_it_is_open_again() {
    if isolated("host::agent_execution::continuation::tests::a_message_lined_up_in_a_closed_window_goes_ahead_once_it_is_open_again").is_some() {
        return;
    }
    let chat = Limited::waiting_behind_a_follow_up();
    let id = chat.chat.id;
    chat.close_window();
    chat.account_is_back();
    chat.assert_rests();
    chat.open_window(id);
    chat.reopened_window_holds(id, true);
    chat.assert_wait_ends();
    chat.assert_stays(1);
    chat.reopened_window_holds(id, false);
    chat.reopened_window_sends(id, "the lined up message");
    let handle = chat.handle(id);
    eventually("its turn ending", || {
        chat.prompts().len() == 2 && handle.is_idle()
    });
    chat.assert_stays(2);
    assert!(chat.prompts()[1].contains("the lined up message"));
}

/// What a window held as it closed can be an ordinary draft once it is open
/// again. Sent by hand, it leaves nothing behind that a later message, written
/// at the next limit, could be taken for.
#[test]
fn a_message_written_after_coming_back_goes_ahead_at_the_next_limit() {
    if isolated("host::agent_execution::continuation::tests::a_message_written_after_coming_back_goes_ahead_at_the_next_limit").is_some() {
        return;
    }
    let chat = Limited::waiting_behind_a_follow_up();
    let id = chat.chat.id;
    let handle = chat.handle(id);
    chat.close_window();
    chat.open_window(id);
    chat.reopened_window_sends(id, "the draft");
    assert_eq!(chat.host.held_followups().lined_up(id), LinedUp::No);
    chat.assert_wait_ends();
    eventually("the draft's turn ending", || {
        chat.prompts().len() == 2 && handle.is_idle()
    });
    chat.scan();

    chat.reopened_window_sends(id, "USAGE_LIMIT");
    eventually("the account running out again", || {
        chat.prompts().len() == 3 && ran_out(&handle)
    });
    eventually("the conversation waiting again", || {
        chat.scan();
        chat.wait().is_some_and(|wait| wait.waits_for.is_some())
    });
    chat.reopened_window_holds(id, true);
    chat.assert_wait_ends();
    chat.account_is_back();
    chat.assert_stays(3);
}

/// The time a window has to come back starts with the usage, also where the
/// process shows no limit that would tell.
#[test]
fn a_window_has_its_time_only_once_usage_is_back() {
    if isolated(
        "host::agent_execution::continuation::tests::a_window_has_its_time_only_once_usage_is_back",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    chat.open_again();
    let id = chat.chat.id;
    // As one held it before the limit.
    chat.host.held_followups().set_held(id, WINDOW, true);
    chat.close_window();
    let gives_way = || {
        let courier = chat.continuations();
        courier.continuations().giving_way(Lineage(id), now())
    };
    chat.assert_rests();
    assert_eq!(gives_way(), None, "usage isn't back");
    chat.account_is_back();
    chat.assert_rests();
    assert!(gives_way().is_some());
    chat.continuations()
        .continuations()
        .gave_way_for(FOLLOW_UP_FIRST);
    chat.look_now();
    chat.assert_goes_on_where_it_is();
}

/// A window can send nothing without a network, so that takes none of the time
/// it has.
#[test]
fn a_window_has_its_time_again_once_the_network_is_back() {
    if isolated(
        "host::agent_execution::continuation::tests::a_window_has_its_time_again_once_the_network_is_back",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::waiting_behind_a_follow_up();
    let offline = |offline| network::OFFLINE.store(offline, std::sync::atomic::Ordering::Relaxed);
    let its_time_passes = || {
        chat.continuations()
            .continuations()
            .gave_way_for(FOLLOW_UP_FIRST);
    };
    chat.account_is_back();
    chat.assert_rests();
    offline(true);
    its_time_passes();
    chat.assert_rests();

    offline(false);
    chat.assert_rests();
    its_time_passes();
    chat.look_now();
    chat.assert_goes_on_where_it_is();
}

/// Where no window comes back, the old turn is finished all the same.
#[test]
fn a_message_in_a_window_that_stays_closed_holds_the_old_task_back_only_so_long() {
    if isolated("host::agent_execution::continuation::tests::a_message_in_a_window_that_stays_closed_holds_the_old_task_back_only_so_long").is_some() {
        return;
    }
    let chat = Limited::waiting_behind_a_follow_up();
    chat.close_window();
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

/// The same under another account, where the conversation has a new process.
#[test]
fn a_message_in_a_closed_window_goes_first_across_a_move() {
    if isolated("host::agent_execution::continuation::tests::a_message_in_a_closed_window_goes_first_across_a_move").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.keep_here(true);
    chat.window_holds(true);
    chat.run_out();
    chat.close_window();
    chat.keep_here(false);
    let successor = chat.assert_moved();
    chat.assert_rests();
    chat.open_window(successor);
    chat.reopened_window_holds(successor, true);
    chat.assert_wait_ends();
    assert_eq!(chat.prompts().len(), 1);
    chat.reopened_window_holds(successor, false);
    chat.reopened_window_sends(successor, "the lined up message");
    let handle = chat.handle(successor);
    eventually("its turn ending", || {
        chat.prompts().len() == 2 && handle.is_idle()
    });
    for _ in 0..3 {
        chat.scan();
    }
    let prompts = chat.prompts();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert!(prompts[1].contains("the lined up message"), "{prompts:?}");
}

/// Start, pressed after the window closed, doesn't wait for it.
#[test]
fn start_goes_ahead_of_what_a_closed_window_has() {
    if isolated(
        "host::agent_execution::continuation::tests::start_goes_ahead_of_what_a_closed_window_has",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::waiting_behind_a_follow_up();
    chat.close_window();
    chat.account_is_back();
    chat.assert_rests();
    chat.plan(Some(LimitWaitChange::Start));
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
    let (held, unattached) = held_runs(&agent.chat.host).unwrap();
    let stopped = held[&chat].stopped_ms;
    let look = |at| {
        let (mut held, limits) = (held.clone(), BTreeMap::new());
        Continuations::default().settle_held(
            &agent.chat.host,
            &mut held,
            &unattached,
            &[],
            &limits,
            at,
        )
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
    let first = |summary: Option<&str>| {
        let limit = summary.map(|summary| UsageLimit {
            summary: summary.into(),
            reset: None,
            resets_at: None,
        });
        courier
            .continuations()
            .window_first(&chat.host, Lineage(id), id, limit.as_ref(), now())
    };
    assert_eq!(first(Some("Claude weekly limit reached")), None);
    assert!(first(Some("Claude Opus limit reached")).is_some());
    assert!(first(None).is_some());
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

/// A conversation whose account ran out, as a move of it begins.
fn about_to_move() -> (Limited, Begin) {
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
        wait,
        live: Some((id, turn, original)),
        original: true,
        limit: None,
        pressed: false,
        reread: false,
        not_before: 0,
        pick: None,
        saved: true,
    };
    (chat, begin)
}

/// The next attempt to carry on what `begin` says.
fn attempt<'a>(chat: &'a Limited, courier: &'a mailbox::Handle, begin: &'a Begin) -> Attempt<'a> {
    Attempt {
        host: &chat.host,
        continuations: courier.continuations(),
        chat: begin.wait.session.id,
        turn: begin.live.as_ref().map(|(_, turn, _)| *turn),
        wait: begin.wait.clone(),
        begin,
        first: None,
        reopened: None,
        mode: None,
    }
}

/// The other account, found for a conversation that `leaves` the default one.
fn onto_other(chat: &Limited, leaves: Leaves) -> Choice {
    let reservations = Arc::clone(chat.host.account_reservations());
    Choice {
        account: chat.accounts.other.clone(),
        left: chat.accounts.default.id(),
        moved: Box::new(Moved {
            to: None,
            from: None,
            left: Cause::Usage,
            back_ms: None,
            archived: false,
        }),
        score: None,
        reservation: account_selection::Routing::lock(&reservations).reserve(
            &chat.accounts.other,
            false,
            now(),
            None,
        ),
        leaves,
    }
}

/// The next process of `source`, under the other account.
fn replacement(chat: &Limited, source: &chat::Session) -> chat::Session {
    let mut replacement = source.account_successor();
    chat.accounts
        .other
        .bind_launch(&mut replacement.launch.recipe)
        .unwrap();
    replacement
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
    let (chat, begin) = about_to_move();
    let (id, _, original) = begin.live.clone().unwrap();
    let courier = chat.continuations();
    let source = chat.session(id);
    let snapshot = original.snapshot(None).unwrap();
    let mut attempt = attempt(&chat, &courier, &begin);
    let replacement = replacement(&chat, &source);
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
    let choice = onto_other(&chat, Leaves::Listed);
    let kept = Kept::of(&snapshot);
    let outcome = attempt
        .recover(&source, &original, replacement, &choice, &kept, &kept)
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

/// The entry kept for a duplicate can begin to bill each use after it was
/// found. The conversation goes there only once it doesn't any more.
#[test]
fn a_move_to_the_kept_entry_ends_where_that_has_begun_to_bill() {
    if isolated("host::agent_execution::continuation::tests::a_move_to_the_kept_entry_ends_where_that_has_begun_to_bill").is_some() {
        return;
    }
    let (chat, begin) = about_to_move();
    let (id, _, original) = begin.live.clone().unwrap();
    let courier = chat.continuations();
    let source = chat.session(id);
    let kept = Kept::of(&original.snapshot(None).unwrap());
    let mut attempt = attempt(&chat, &courier, &begin);
    let choice = onto_other(&chat, Leaves::Duplicate);
    let staged = std::rc::Rc::new(std::cell::Cell::new(false));
    let staging = std::rc::Rc::clone(&staged);
    let host = Arc::clone(&chat.host);
    REACHED.set(Some(Box::new(move |step| {
        assert_eq!(step, Reached::Staging, "it goes no further");
        staging.set(true);
        // This takes it back.
        assert!(wrote(&host, id));
    })));
    let mut go = || {
        let replacement = replacement(&chat, &source);
        attempt
            .recover(&source, &original, replacement, &choice, &kept, &kept)
            .expect_err("it stays")
            .after
    };
    let other = &chat.accounts.other;
    chat.accounts.bills_each_use(other, now());
    assert_eq!(go(), After::Look);
    assert!(!staged.get(), "it began to move");
    // Nothing else kept it.
    chat.accounts
        .reported(other, UsageStatus::Ok, 0.1, 0.0, now() + 1);
    assert_eq!(go(), After::Over);
    assert!(staged.get());
    REACHED.set(None);
    let home = chat.accounts.default.resolved_home().unwrap();
    assert_eq!(chat.running(), [(id, home.to_str().unwrap().to_owned())]);
    assert_eq!(chat.starts(other), 0);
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

/// Nobody chooses a mode that only comes along, so it goes no further than a
/// project allows that was turned off meanwhile.
#[test]
fn a_mode_comes_along_as_far_as_a_project_that_is_off_allows() {
    if isolated(
        "host::agent_execution::continuation::tests::a_mode_comes_along_as_far_as_a_project_that_is_off_allows",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::new();
    chat.choose_mode(chat.chat.id, "acceptEdits");
    chat.turn_off_project_in_plan_mode();
    chat.run_out();
    let successor = chat.assert_moved();
    eventually("the conversation being asked to go on", || {
        chat.prompts().len() == 2
    });
    let mode = chat.handle(successor).permission_mode();
    assert_eq!(mode.as_deref(), Some("plan"));
    let modes = chat.modes_given();
    let again = modes.iter().skip(1).any(|mode| mode == "acceptEdits");
    assert!(!again, "{modes:?}");
}

/// Another attempt gives it no more, whether it was asked nothing where it
/// went or was opened again where it was.
#[test]
fn a_refused_prompt_after_a_move_asks_again_in_no_more_than_the_project_allows() {
    if isolated("host::agent_execution::continuation::tests::a_refused_prompt_after_a_move_asks_again_in_no_more_than_the_project_allows").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.choose_mode(chat.chat.id, "acceptEdits");
    chat.turn_off_project_in_plan_mode();
    let database = rusqlite::Connection::open(chat.root.join("registry.sqlite3")).unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER full BEFORE UPDATE ON chat_limit_waits
             WHEN json_extract(NEW.record, '$.phase') = 'Asking'
             BEGIN SELECT RAISE(ABORT, 'disk full'); END",
        )
        .unwrap();
    chat.run_out();
    chat.failed_once();
    assert!(chat.wait().unwrap().unsaid.is_some(), "it moved");
    assert_eq!(chat.prompts().len(), 1);
    database.execute_batch("DROP TRIGGER full").unwrap();
    chat.look_now();
    chat.assert_asked_in_plan_mode();
    assert_eq!(chat.starts(&chat.accounts.other), 1);
}

#[test]
fn a_move_made_again_gives_no_more_than_the_project_allows() {
    if isolated("host::agent_execution::continuation::tests::a_move_made_again_gives_no_more_than_the_project_allows").is_some() {
        return;
    }
    let (chat, refusal) = Limited::reopened_in_a_project_that_is_off();
    std::fs::remove_file(refusal).unwrap();
    chat.look_now();
    chat.assert_asked_in_plan_mode();
}

/// So it is once a wait has made the failed attempt forgotten.
#[test]
fn a_conversation_that_waited_after_a_failed_move_gets_no_more_than_the_project_allows() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_that_waited_after_a_failed_move_gets_no_more_than_the_project_allows").is_some() {
        return;
    }
    let (chat, refusal) = Limited::reopened_in_a_project_that_is_off();
    let Accounts { other, .. } = &chat.accounts;
    chat.accounts.keep(other, UsageStatus::Limited, 1.0);
    chat.look_now();
    chat.settled();
    chat.failed_times(0);
    std::fs::remove_file(refusal).unwrap();
    chat.accounts.keep(other, UsageStatus::Ok, 0.0);
    chat.look_now();
    chat.assert_asked_in_plan_mode();
}

/// That is so where the person moves the conversation themselves, too.
#[test]
fn a_mode_the_person_takes_along_stays_within_a_project_that_is_off() {
    if isolated("host::agent_execution::continuation::tests::a_mode_the_person_takes_along_stays_within_a_project_that_is_off").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.choose_mode(chat.chat.id, "acceptEdits");
    chat.turn_off_project_in_plan_mode();
    chat.hold(true);
    chat.run_out();
    let successor = chat.switch().unwrap();
    let mode = chat.handle(successor).permission_mode();
    assert_eq!(mode.as_deref(), Some("plan"));
    let modes = chat.modes_given();
    let again = modes.iter().skip(1).any(|mode| mode == "acceptEdits");
    assert!(!again, "{modes:?}");
}

/// One somebody picked for the conversation comes along whole, whoever moves it.
#[test]
fn a_picked_mode_comes_along_in_a_project_that_is_off() {
    if isolated("host::agent_execution::continuation::tests::a_picked_mode_comes_along_in_a_project_that_is_off").is_some() {
        return;
    }
    let mut chat = Limited::new();
    chat.keep_picks();
    chat.choose_mode(chat.chat.id, "acceptEdits");
    chat.turn_off_project_in_plan_mode();
    chat.run_out();
    let successor = chat.assert_moved();
    eventually("the conversation being asked to go on", || {
        chat.prompts().len() == 2
    });
    let mode = chat.handle(successor).permission_mode();
    assert_eq!(mode.as_deref(), Some("acceptEdits"));
}

#[test]
fn a_picked_mode_comes_along_when_a_failed_move_is_made_again() {
    if isolated("host::agent_execution::continuation::tests::a_picked_mode_comes_along_when_a_failed_move_is_made_again").is_some() {
        return;
    }
    let mut refusal = PathBuf::new();
    let mut chat = Limited::held("1", |accounts, _| {
        refusal = accounts.other.resolved_home().unwrap().join("refuse-start");
        std::fs::write(&refusal, "").unwrap();
    });
    chat.keep_picks();
    chat.choose_mode(chat.chat.id, "acceptEdits");
    chat.turn_off_project_in_plan_mode();
    chat.run_out();
    chat.failed_once();
    std::fs::remove_file(refusal).unwrap();
    chat.look_now();
    eventually("the conversation being asked to go on", || {
        chat.scan();
        chat.prompts().len() == 2
    });
    let successor = chat.assert_moved();
    let mode = chat.handle(successor).permission_mode();
    assert_eq!(mode.as_deref(), Some("acceptEdits"));
}

#[test]
fn a_picked_mode_the_person_takes_along_stands_in_a_project_that_is_off() {
    if isolated("host::agent_execution::continuation::tests::a_picked_mode_the_person_takes_along_stands_in_a_project_that_is_off").is_some() {
        return;
    }
    let mut chat = Limited::new();
    chat.keep_picks();
    chat.choose_mode(chat.chat.id, "acceptEdits");
    chat.turn_off_project_in_plan_mode();
    chat.hold(true);
    chat.run_out();
    let successor = chat.switch().unwrap();
    let mode = chat.handle(successor).permission_mode();
    assert_eq!(mode.as_deref(), Some("acceptEdits"));
}

/// One they chose for when the conversation goes on is their word for it.
#[test]
fn a_mode_chosen_for_later_is_taken_along_in_a_project_that_is_off() {
    if isolated("host::agent_execution::continuation::tests::a_mode_chosen_for_later_is_taken_along_in_a_project_that_is_off").is_some() {
        return;
    }
    let mut chat = Limited::waiting_for_either(false);
    // The switch can end the wait before it is asked what they chose.
    chat.keep_picks();
    chat.turn_off_project_in_plan_mode();
    chat.choose_mode(chat.chat.id, "acceptEdits");
    // It allows more, so it counts only once the process was seen to have it.
    eventually("the choice counting", || chat.wait().unwrap().mode_chosen);
    let successor = chat.switch().unwrap();
    // It can still be owed as the window is answered.
    let handle = chat.handle(successor);
    eventually("the successor having the chosen mode", || {
        handle.permission_mode().as_deref() == Some("acceptEdits")
    });
}

/// One chosen before the conversation stopped was not for later, also where its
/// process has it only after that.
#[test]
fn a_mode_that_arrives_after_the_stop_is_not_one_chosen_for_later() {
    if isolated("host::agent_execution::continuation::tests::a_mode_that_arrives_after_the_stop_is_not_one_chosen_for_later").is_some() {
        return;
    }
    let chat = Limited::waiting_for_either(false);
    let id = chat.chat.id;
    let handle = chat.handle(id);
    let mode = handle.permission_mode().unwrap();
    let chosen = |later| {
        eventually("the mode counting", || {
            waits::mode_arrived(&chat.host, id, &handle, &mode, later)
        });
        let wait = chat.wait().unwrap();
        assert_eq!(wait.kept.permission_mode.as_deref(), Some(&*mode));
        wait.mode_chosen
    };
    assert!(!chosen(false));
    assert!(chosen(true));
    // The later choice stays one.
    assert!(chosen(false));
}

/// What is kept from an earlier process is only given back, so the next one gets
/// no more of it than the project allows by then.
#[test]
fn a_mode_kept_for_the_next_process_stays_within_a_project_that_is_off() {
    if isolated("host::agent_execution::continuation::tests::a_mode_kept_for_the_next_process_stays_within_a_project_that_is_off").is_some() {
        return;
    }
    let chat = Limited::new();
    chat.turn_off_project_in_plan_mode();
    assert_eq!(
        chat.kept_once_opened("acceptEdits").as_deref(),
        Some("plan")
    );
}

/// A process can act by itself before it is given a mode, so it doesn't open in
/// more than it is to have.
#[test]
fn a_process_opens_in_no_more_than_the_mode_it_is_to_have() {
    if isolated("host::agent_execution::continuation::tests::a_process_opens_in_no_more_than_the_mode_it_is_to_have").is_some() {
        return;
    }
    let chat = Limited::new();
    let session = chat.session(chat.chat.id);
    let opens_in = |chosen: Option<&str>, had: &str| {
        let chosen = chosen.map(str::to_owned);
        mode_to_open_in(&chat.host, &session, &session.launch, chosen, had.into())
    };
    let full = "bypassPermissions";
    assert_eq!(opens_in(None, full), full);
    assert_eq!(opens_in(Some(full), full), full);
    assert_eq!(opens_in(Some("manual"), full), "manual");
    // A wider one is only given to it.
    assert_eq!(opens_in(Some(full), "manual"), "manual");

    chat.turn_off_project_in_plan_mode();
    assert_eq!(opens_in(None, full), "plan");
    assert_eq!(opens_in(Some(full), full), "plan");
    // A move has settled what the conversation takes along.
    let modes = chat.host.services().owed_modes();
    let _held = modes
        .hold(&conversation_of(&session), CONFIRM)
        .expect("nobody else has the mode");
    assert_eq!(opens_in(Some(full), full), full);
    assert_eq!(opens_in(None, full), "plan");
}

/// One somebody picked isn't lost by opening the conversation there, so it has
/// that once the project is on again too.
#[test]
fn a_picked_mode_stays_kept_once_opened_in_a_project_that_is_off() {
    if isolated("host::agent_execution::continuation::tests::a_picked_mode_stays_kept_once_opened_in_a_project_that_is_off").is_some() {
        return;
    }
    let mut chat = Limited::new();
    chat.keep_picks();
    chat.choose_mode(chat.chat.id, "acceptEdits");
    chat.turn_off_project_in_plan_mode();
    let kept = chat.kept_once_opened("acceptEdits");
    assert_eq!(kept.as_deref(), Some("acceptEdits"));
}

/// But the person's word for when the conversation goes on counts there.
#[test]
fn a_mode_kept_since_it_was_chosen_for_later_holds_in_a_project_that_is_off() {
    if isolated("host::agent_execution::continuation::tests::a_mode_kept_since_it_was_chosen_for_later_holds_in_a_project_that_is_off").is_some() {
        return;
    }
    let chat = Limited::waiting_for_either(false);
    chat.turn_off_project_in_plan_mode();
    chat.choose_mode(chat.chat.id, "acceptEdits");
    // It allows more, so it counts only once the process was seen to have it.
    eventually("the choice counting", || chat.wait().unwrap().mode_chosen);
    let kept = chat.kept_once_opened("acceptEdits");
    assert_eq!(kept.as_deref(), Some("acceptEdits"));
}

/// What was still owed as the computer restarted is only given back too.
#[test]
fn a_mode_owed_over_a_reboot_stays_within_a_project_that_is_off() {
    if isolated("host::agent_execution::continuation::tests::a_mode_owed_over_a_reboot_stays_within_a_project_that_is_off").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    let session = chat.wait().unwrap().session;
    let conversation = session.launch.session_id.unwrap();
    owed_modes::owe(&chat.host, &conversation, Some("acceptEdits")).unwrap();
    chat.change_wait(|wait| wait.kept.permission_mode = Some("acceptEdits".into()));
    chat.turn_off_project_in_plan_mode();
    chat.account_is_back();
    chat.assert_goes_on_where_it_is();
    let handle = chat.handle(chat.running()[0].0);
    assert_eq!(handle.permission_mode().as_deref(), Some("plan"));
    let given = chat.modes_given();
    assert!(!given.iter().any(|mode| mode == "acceptEdits"), "{given:?}");
}

/// So is the one it waited with, where the person opened the conversation again
/// before it goes on.
#[test]
fn a_mode_from_before_a_reboot_is_not_given_to_a_chat_opened_in_a_project_that_is_off() {
    if isolated("host::agent_execution::continuation::tests::a_mode_from_before_a_reboot_is_not_given_to_a_chat_opened_in_a_project_that_is_off").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    let session = chat.wait().unwrap().session;
    let conversation = session.launch.session_id.unwrap();
    chat.change_wait(|wait| wait.kept.permission_mode = Some("acceptEdits".into()));
    chat.turn_off_project_in_plan_mode();
    chat.open_again();
    let kept = chat.host.services().owed_modes().kept(&conversation);
    assert_eq!(kept, None, "only the wait has it");
    chat.account_is_back();
    chat.assert_goes_on_where_it_is();
    let handle = chat.handle(chat.running()[0].0);
    assert_eq!(handle.permission_mode().as_deref(), Some("plan"));
    let given = chat.modes_given();
    assert!(!given.iter().any(|mode| mode == "acceptEdits"), "{given:?}");
}

/// Where no mode stands for what it was given outside cagents, the one kept is
/// the most it may have, and stays that. Nobody chose it, so a process that
/// opens in less isn't asked for it.
#[test]
fn the_most_a_waiting_chat_may_have_is_not_given_to_it_after_a_reboot() {
    if isolated("host::agent_execution::continuation::tests::the_most_a_waiting_chat_may_have_is_not_given_to_it_after_a_reboot").is_some() {
        return;
    }
    let chat = Limited::launched(&["--permission-mode", "plan"], "0", |_, _| {});
    chat.run_out();
    chat.settled();
    let chat = chat.over_a_reboot(&[]);
    let session = chat.wait().unwrap().session;
    let conversation = session.launch.session_id.unwrap();
    let modes = chat.host.services().owed_modes();
    let offer = owed_modes::Offer {
        instead: None,
        mode: "acceptEdits".into(),
    };
    let held = modes.hold(&conversation, Duration::ZERO).unwrap();
    held.offer(offer);
    drop(held);
    owed_modes::save(&chat.host).unwrap();
    chat.change_wait(|wait| wait.kept.permission_mode = None);
    chat.account_is_back();
    chat.assert_goes_on_where_it_is();
    assert_eq!(chat.modes_given(), [""; 0]);
    let handle = chat.handle(chat.running()[0].0);
    assert_eq!(handle.permission_mode().as_deref(), Some("plan"));
    assert_eq!(modes.most(&conversation).as_deref(), Some("acceptEdits"));
}

/// Only the mode the person chose for later is exempt from what a project that
/// is off allows, and not one that is owed instead of it.
#[test]
fn another_mode_than_the_one_chosen_for_later_stays_within_a_project_that_is_off() {
    if isolated("host::agent_execution::continuation::tests::another_mode_than_the_one_chosen_for_later_stays_within_a_project_that_is_off").is_some() {
        return;
    }
    let chat = Limited::waiting_over_a_reboot(&[]);
    let session = chat.wait().unwrap().session;
    let conversation = session.launch.session_id.unwrap();
    owed_modes::owe(&chat.host, &conversation, Some("acceptEdits")).unwrap();
    chat.change_wait(|wait| {
        wait.kept.permission_mode = Some("plan".into());
        wait.mode_chosen = true;
    });
    chat.turn_off_project_in_plan_mode();
    chat.account_is_back();
    chat.assert_goes_on_where_it_is();
    let handle = chat.handle(chat.running()[0].0);
    assert_eq!(handle.permission_mode().as_deref(), Some("plan"));
    let given = chat.modes_given();
    assert!(!given.iter().any(|mode| mode == "acceptEdits"), "{given:?}");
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

/// A mode its provider refused leaves the one the conversation had, unless it
/// allows less. That one counts until the person chooses another.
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
    let choose = |mode| choosing_mode(&chat.host, chat.chat.id, mode);
    let choosing = choose("plan").unwrap();
    assert_eq!(kept(), (Some("plan".into()), true));
    assert_eq!(
        choose("acceptEdits").err().as_deref(),
        Some(SETTINGS_ON_THE_WAY),
        "one choice is made at a time"
    );
    choosing.refused(&chat.host);
    assert_eq!(kept(), (Some("plan".into()), true));
    let choosing = choose("acceptEdits").unwrap();
    assert_eq!(kept(), (Some("plan".into()), true), "it doesn't show yet");
    choosing.refused(&chat.host);
    assert_eq!(kept(), (Some("plan".into()), true));
    // Its process was never told this one.
    choose("dontAsk").unwrap().undone(&chat.host);
    assert_eq!(kept(), (Some("plan".into()), true));
}

/// Nor does it count as picked, and the one picked before it does again.
#[test]
fn a_refused_mode_was_not_picked() {
    if isolated("host::agent_execution::continuation::tests::a_refused_mode_was_not_picked")
        .is_some()
    {
        return;
    }
    let mut chat = Limited::waiting();
    chat.keep_picks();
    let choose = |mode| choosing_mode(&chat.host, chat.chat.id, mode).unwrap();
    let picked = |mode| is_picked(&chat.host, &chat.chat, mode);
    drop(choose("acceptEdits"));
    let refused = choose("auto");
    assert!(picked("auto") && !picked("acceptEdits"));
    refused.refused(&chat.host);
    assert!(!picked("auto") && picked("acceptEdits"));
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
    let mut chat = Limited::waiting();
    // It would give the process the mode it is owed.
    chat.courier = None;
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
    // The courier gives an owed mode to a process at rest at any time, so
    // the older one is held back until the choice.
    let modes = chat.host.services().owed_modes();
    let held = modes.hold(&conversation, Duration::ZERO).unwrap();
    owed_modes::owe(&chat.host, &conversation, Some("acceptEdits")).unwrap();
    let owed = || {
        with_registry(&chat.host, |registry| registry.owed_modes())
            .unwrap()
            .remove(&conversation)
    };
    chat.started_while_accounts_are_read(|| {
        drop(held);
        drop(choosing_mode(&chat.host, chat.chat.id, "plan").unwrap());
        assert_eq!(owed().as_deref(), Some("plan"));
    });
    chat.assert_goes_on_where_it_is();
    assert_eq!(chat.modes_given(), ["plan"]);
    assert_eq!(chat.host.services().owed_modes().get(&conversation), None);
    assert_eq!(owed().as_deref(), Some("plan"), "for the next process");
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
        chat.prompts().len() == 2 && handle.finished_at().is_some() && handle.is_idle()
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
    // The account that refused the moves has room, and runs it now.
    let prompts = chat.prompts();
    assert!(
        prompts[2].contains("Continued on Work. Personal is out until "),
        "{prompts:?}"
    );
    chat.assert_moved();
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
    assert_eq!(send().map(drop).map_err(String::from), Err(not_in_plan()));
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
    assert_eq!(send().map(drop).map_err(String::from), Err(not_in_plan()));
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

    /// What the next process of the chat is to have where `mode` was kept.
    fn kept_once_opened(&self, mode: &str) -> Option<String> {
        let conversation = self.named(self.chat.id);
        owed_modes::owe(&self.host, &conversation, Some(mode)).unwrap();
        opens(&self.host, &self.session(self.chat.id), None);
        self.host.services().owed_modes().kept(&conversation)
    }

    /// The person turns the project off, whose own settings ask for plan mode.
    fn turn_off_project_in_plan_mode(&self) {
        let project = &self.chat.launch.recipe.working_directory;
        std::fs::create_dir_all(project.join(".claude")).unwrap();
        std::fs::write(
            project.join(".claude/settings.json"),
            r#"{"permissions": {"defaultMode": "plan"}}"#,
        )
        .unwrap();
        self.turn_off_project();
    }

    fn turn_off_project(&self) {
        let project = &self.chat.launch.recipe.working_directory;
        let mut settings = crate::settings::AppSettings::default();
        let name = project.to_str().unwrap().to_owned();
        settings.project_trust.insert(name, false);
        let path = crate::instance::settings_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        crate::settings::save(&path, &settings).unwrap();
    }

    /// The conversation had a mode that its project, off since, doesn't allow.
    /// Its move failed, and it is open again where it was. The other account
    /// runs nothing while the file returned is there.
    fn reopened_in_a_project_that_is_off() -> (Self, PathBuf) {
        let mut refusal = PathBuf::new();
        let chat = Self::held("1", |accounts, _| {
            refusal = accounts.other.resolved_home().unwrap().join("refuse-start");
            std::fs::write(&refusal, "").unwrap();
        });
        chat.choose_mode(chat.chat.id, "acceptEdits");
        chat.turn_off_project_in_plan_mode();
        chat.run_out();
        chat.failed_once();
        assert_eq!(chat.running().len(), 1);
        assert_eq!(chat.prompts().len(), 1);
        (chat, refusal)
    }

    /// It is asked to go on under the other account, and since it ran out was
    /// given nothing but the mode its project leaves it.
    fn assert_asked_in_plan_mode(&self) {
        eventually("the conversation being asked to go on", || {
            self.scan();
            self.prompts().len() == 2
        });
        let successor = self.assert_moved();
        let mode = self.handle(successor).permission_mode();
        assert_eq!(mode.as_deref(), Some("plan"));
        let modes = self.modes_given();
        let again = modes.iter().skip(1).any(|mode| mode == "acceptEdits");
        assert!(!again, "{modes:?}");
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

/// What a later version marked is neither said to go on here nor started, and
/// that holds where only the agent of the waiting conversation is marked.
#[test]
fn a_wait_marked_for_a_newer_version_is_left_to_it() {
    if isolated("host::agent_execution::continuation::tests::a_wait_marked_for_a_newer_version_is_left_to_it").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    agent.waiting_run();
    let chat = &agent.chat;
    let waiting = chat.wait().unwrap();
    registry(&chat.host)
        .unwrap()
        .lock()
        .unwrap()
        .hold_for_newer(&agent.agent.to_string());
    let request = |change| LimitWaits {
        chats: vec![waiting.session.id],
        change,
    };
    // Nothing here has it go on, which a window would otherwise see to itself.
    let shown = plan(&chat.host, &request(None)).unwrap().waits;
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].state, LimitWaitState::Ended);
    let refused = plan(&chat.host, &request(Some(LimitWaitChange::Start))).unwrap_err();
    assert!(refused.message.contains("newer version"), "{refused:?}");
    // One of no run goes by the agent too.
    chat.change_wait(|wait| wait.run = None);
    chat.reset_passed(RECHECK);
    let prompts = chat.prompts().len();
    // Its usage is back, so only the mark keeps it.
    chat.account_is_back();
    for _ in 0..3 {
        chat.look_now();
        chat.scan();
    }
    eventually("the look ending", || {
        !chat.continuations().continuations().moving()
    });
    assert_eq!(chat.prompts().len(), prompts);
    assert!(chat.wait().is_some());
}

/// A command's run that goes on under another account says so, and what that
/// one doesn't list, which the account it was accepted on did.
#[test]
fn a_commands_run_says_which_account_it_went_on_under() {
    if isolated("host::agent_execution::continuation::tests::a_commands_run_says_which_account_it_went_on_under").is_some() {
        return;
    }
    let limited = LimitedAgent::new(|accounts, request| {
        accounts.lists_opus_at(&accounts.default, &["low", "medium", "high"]);
        accounts.lists_opus_at(&accounts.other, &["low", "medium"]);
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.model = Some("opus".into());
        spec.reasoning_effort = Some("high".into());
    });
    let (host, accounts) = (&limited.chat.host, &limited.chat.accounts);
    let request = follow_up(limited.agent, "USAGE_LIMIT");
    let run = super::super::tests::run_command(
        host,
        request,
        &accounts.default,
        (crate::commands::RoutingReason::SelectedAccount, None),
        None,
    );
    let recorded = || super::super::tests::command_run(host, run.id);
    eventually("the run going on under the other account", || {
        limited.chat.scan();
        recorded().routing.unwrap().account == accounts.other.id()
    });
    let went_on = recorded();
    let routing = went_on.routing.unwrap();
    assert!(
        matches!(
            routing.reason,
            crate::commands::RoutingReason::Capacity { .. }
        ),
        "{routing:?}"
    );
    assert_eq!(routing.refused, []);
    assert_eq!(
        went_on.unlisted.as_deref(),
        Some(
            "Claude Code doesn't list high effort for opus, so the agent may run at another. It lists: low, medium."
        )
    );
}

/// Where accounts aren't chosen automatically, a command's run goes on under
/// the default one without comparing usage. So its record no longer gives the
/// usage of the account it left.
#[test]
fn a_commands_run_that_goes_on_under_the_default_account_says_so() {
    use crate::commands::{RoutingReason, ScoredWindow};
    if isolated("host::agent_execution::continuation::tests::a_commands_run_that_goes_on_under_the_default_account_says_so").is_some() {
        return;
    }
    let limited = LimitedAgent::new(|_, _| {});
    let (host, accounts) = (&limited.chat.host, &limited.chat.accounts);
    accounts.edit(|registry| registry.set_default(&accounts.other));
    let by_capacity = RoutingReason::Capacity {
        remaining_basis_points: 4_000,
        committed_basis_points: 0,
        risk_basis_points: 0,
        risk_window: ScoredWindow::Weekly,
        safe: true,
        reset_ms: None,
    };
    let request = follow_up(limited.agent, "USAGE_LIMIT");
    let run = super::super::tests::run_command(
        host,
        request,
        &accounts.default,
        (by_capacity, Some(ScoredWindow::Weekly)),
        None,
    );
    let routing = || {
        super::super::tests::command_run(host, run.id)
            .routing
            .unwrap()
    };
    eventually("the run going on under the default account", || {
        limited.chat.scan();
        routing().account == accounts.other.id()
    });
    let went_on = routing();
    assert_eq!(went_on.reason, RoutingReason::SelectedAccount);
    assert_eq!(went_on.window, None);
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
        let daemon = Daemon::of(&host);
        let courier = Some(Courier::start(&host).unwrap());
        let run = submitted(&host, request);
        let ended = run_ended(&host, run.id);
        assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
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
            sockets: None,
            picks: None,
            daemon,
        };
        let history = chat.history(&chat.accounts.default);
        std::fs::create_dir_all(history.parent().unwrap()).unwrap();
        std::fs::write(history, "{}\n").unwrap();
        Self { chat, agent }
    }

    /// Starts a run, which takes a prompt no run had before: the prompt is its
    /// key too, and one asked again is answered with the run it already became.
    fn submit(&self, prompt: &str) -> RunId {
        let request = follow_up(self.agent, prompt);
        let accepted =
            super::super::submit(&self.chat.host, &Authority::default(), request).unwrap();
        assert!(accepted.created, "a run was asked {prompt:?} before");
        accepted.run.id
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
        self.waiting_run_of("USAGE_LIMIT")
    }

    fn waiting_run_of(&self, prompt: &str) -> RunId {
        let run = self.submit(prompt);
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
                billed: None,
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

/// What takes the process of an agent at work.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Goes {
    /// The computer is shut down.
    ShutDown,
    /// The computer goes down without that.
    Power,
    /// An update or a crash, and the computer goes down before the run is
    /// asked to go on.
    ProcessThenPower,
}

/// How an agent at work on a prompt loses its process.
struct Loses {
    /// Whose words the prompt is, by the key it was sent with.
    key: String,
    to: Goes,
    /// What Claude's file has of the prompt afterwards, given its row.
    saved: fn(String) -> String,
    /// Whether Claude has a file of the conversation at all afterwards.
    keeps_conversation: bool,
    /// Whether the file that came with the prompt is still there.
    keeps_file: bool,
}

impl LimitedAgent {
    /// The run, and the prompt its conversation gets once cagents serves again.
    fn asked_after(&mut self, loses: Loses) -> (RunId, String) {
        let accounts = &self.chat.accounts;
        accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
        let run = with_registry(&self.chat.host, |registry| {
            let request = Submit {
                idempotency_key: loses.key,
                ..follow_up(self.agent, "HOLD_UNTIL_INTERRUPT")
            };
            registry
                .submit_agent(&crate::agent_execution::Origin::User, &request, now())
                .map_err(|error| error.to_string())
        })
        .unwrap()
        .run
        .id;
        let file = self.chat.root.join("attached-notes.txt");
        std::fs::write(&file, "THE_ATTACHED_WORDS").unwrap();
        let attached = serde_json::to_string(&[chat::Attachment::file(&file)]).unwrap();
        rusqlite::Connection::open(self.chat.root.join("registry.sqlite3"))
            .unwrap()
            .execute(
                "UPDATE agent_runs SET request = json_set(request, '$.attachments', json(?2))
                 WHERE id = ?1",
                [run.to_string(), attached],
            )
            .unwrap();
        self.chat.scan();
        let open = self.chat.root.join("turn-open");
        eventually("the turn beginning", || open.exists());
        eventually("the turn being recorded", || {
            self.registry(|registry| registry.agent_run(run).unwrap().state) == RunState::Running
        });
        self.chat.keep_history(&[]);
        let path = self.chat.history(&self.chat.accounts.default);
        let asked: serde_json::Value = serde_json::from_str(&self.chat.prompts()[1]).unwrap();
        let row = serde_json::json!({
            "type": "user", "sessionId": path.file_stem().unwrap().to_str().unwrap(),
            "uuid": asked["uuid"], "parentUuid": null,
            "timestamp": "2026-11-01T00:00:01.000Z",
            "message": {"role": "user", "content": "HOLD_UNTIL_INTERRUPT"},
        });
        let kept = std::fs::read_to_string(&path).unwrap() + &(loses.saved)(format!("{row}\n"));
        std::fs::write(&path, kept).unwrap();
        if !loses.keeps_conversation {
            std::fs::remove_file(path).unwrap();
        }
        // What names the conversation once its process is gone.
        self.chat.save_pane(self.chat.session(self.chat.chat.id));
        self.chat.courier = None;
        match loses.to {
            Goes::ShutDown => cut_off_at_exit(&self.chat.host),
            Goes::Power => {
                with_registry(&self.chat.host, |registry| registry.lose_power(now())).unwrap();
            }
            // Long before this computer started.
            Goes::ProcessThenPower => with_registry(&self.chat.host, |registry| {
                registry.interrupt_unproven_agent_runs(5)
            })
            .unwrap(),
        }
        std::fs::remove_file(open).unwrap();
        if !loses.keeps_file {
            std::fs::remove_file(file).unwrap();
        }
        self.chat.reboot();
        eventually("it being asked to go on", || self.chat.prompts().len() == 3);
        let prompt = self.chat.prompts().pop().unwrap();
        (run, prompt)
    }

    /// What the reader sees of what was asked last, once it is shown.
    fn shows_asked(&self) -> chat::ItemContent {
        let handle = self.chat.handle(session(&self.chat.host, self.agent));
        let mut last = None;
        eventually("what was asked being shown", || {
            let snapshot = handle.snapshot(None).unwrap();
            let asked = snapshot.items.iter().filter(|item| {
                item.role == chat::Role::User
                    && matches!(
                        item.content,
                        chat::ItemContent::Text { .. } | chat::ItemContent::Delivery { .. }
                    )
            });
            // Those the file has are there first.
            last = asked.skip(1).last().map(|item| item.content.clone());
            last.is_some()
        });
        last.unwrap()
    }

    /// The run goes on in the turn it was asked in, until it is stopped.
    fn stops(&self, run: RunId) {
        eventually("its turn beginning", || {
            self.registry(|registry| registry.agent_run(run).unwrap().state) == RunState::Running
        });
        self.interrupt();
        assert_eq!(run_ended(&self.chat.host, run).state, RunState::Cancelled);
        assert_eq!(self.chat.prompts().len(), 3, "it is asked once");
    }
}

/// What the power cut left of Claude's file has no word of the prompt, or only
/// a part of one that nobody can read. The agent gets it as it was, with the
/// files it came with, and is told that it may be done already. The reader sees
/// their prompt, and nothing they didn't write.
fn goes_again(name: &str, to: Goes, saved: fn(String) -> String, keeps_file: bool) {
    if isolated(name).is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let (run, prompt) = agent.asked_after(Loses {
        key: "follow-up".into(),
        to,
        saved,
        keeps_conversation: true,
        keeps_file,
    });
    let frame: serde_json::Value = serde_json::from_str(&prompt).unwrap();
    let text = frame["message"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("HOLD_UNTIL_INTERRUPT\n\n"), "{text}");
    assert!(text.contains(chat::CONTINUE_AFTER_CUT), "{text}");
    assert!(text.contains("stands above once more"), "{text}");
    let attached = prompt.contains("THE_ATTACHED_WORDS") || prompt.contains("attached-notes.txt");
    assert_eq!(attached, keeps_file, "{prompt}");
    let shown = agent.shows_asked();
    assert!(
        matches!(&shown, chat::ItemContent::Text { text, .. } if text == "HOLD_UNTIL_INTERRUPT"),
        "{shown:?}"
    );
    agent.stops(run);
}

#[test]
fn a_prompt_lost_with_the_power_goes_to_its_agent_again() {
    goes_again(
        "host::agent_execution::continuation::tests::a_prompt_lost_with_the_power_goes_to_its_agent_again",
        Goes::Power,
        |_| String::new(),
        true,
    );
}

#[test]
fn a_prompt_lost_with_the_power_during_an_update_goes_to_its_agent_again() {
    goes_again(
        "host::agent_execution::continuation::tests::a_prompt_lost_with_the_power_during_an_update_goes_to_its_agent_again",
        Goes::ProcessThenPower,
        |_| String::new(),
        true,
    );
}

#[test]
fn a_prompt_goes_again_without_a_file_that_is_lost_too() {
    goes_again(
        "host::agent_execution::continuation::tests::a_prompt_goes_again_without_a_file_that_is_lost_too",
        Goes::Power,
        |_| String::new(),
        false,
    );
}

#[test]
fn a_prompt_half_written_when_the_power_went_goes_to_its_agent_again() {
    goes_again(
        "host::agent_execution::continuation::tests::a_prompt_half_written_when_the_power_went_goes_to_its_agent_again",
        Goes::Power,
        |row| row[..row.len() - 20].to_owned(),
        true,
    );
}

/// A young conversation can be gone altogether, as Claude Code doesn't flush
/// its file either. It begins anew under the ID it had, says what was lost, and
/// the agent gets its prompt there.
fn begins_anew(to: Goes) {
    let mut agent = LimitedAgent::new(|_, _| {});
    let (run, prompt) = agent.asked_after(Loses {
        key: "follow-up".into(),
        to,
        saved: |_| String::new(),
        keeps_conversation: false,
        keeps_file: true,
    });
    assert!(prompt.contains("HOLD_UNTIL_INTERRUPT"), "{prompt}");
    assert!(prompt.contains(chat::CONTINUE_AFTER_CUT), "{prompt}");
    let conversation = agent.chat.history(&agent.chat.accounts.default);
    let conversation = conversation.file_stem().unwrap().to_str().unwrap();
    let arguments = std::fs::read_to_string(agent.chat.root.join("claude-arguments")).unwrap();
    assert!(
        arguments.contains(&format!("--session-id={conversation}")),
        "{arguments}"
    );
    assert!(!arguments.contains("--resume"), "{arguments}");
    let handle = agent.chat.handle(session(&agent.chat.host, agent.agent));
    assert_eq!(handle.confirmed_session_id().as_deref(), Some(conversation));
    let shown = handle.snapshot(None).unwrap().items;
    assert!(
        shown.iter().any(|item| matches!(
            &item.content,
            chat::ItemContent::Delivery { summary, .. } if summary.contains("were lost")
        )),
        "{shown:?}"
    );
    agent.stops(run);
}

/// Claude Code leaves it to the kernel to write its file out, so the daemon has
/// the disk keep what a turn added.
#[test]
fn what_a_turn_wrote_is_flushed() {
    if isolated("host::agent_execution::continuation::tests::what_a_turn_wrote_is_flushed")
        .is_some()
    {
        return;
    }
    let chat = Limited::worked();
    let history = chat.history(&chat.accounts.default).canonicalize().unwrap();
    let services = chat.host.services();
    services.set_transcript_flush(Some(transcript_flush::start().unwrap()));
    chat.prompt(chat.chat.id, "Hello again");
    eventually("the second turn", || chat.prompts().len() == 2);
    let kept = std::fs::read_to_string(&history).unwrap() + TOOL_RAN;
    std::fs::write(&history, &kept).unwrap();
    let length = u64::try_from(kept.len()).unwrap();
    eventually("what the turn added being flushed", || {
        flushed_lengths(&history).last() == Some(&length)
    });
}

/// What an agent said last is as well, though a subagent of it works on. Whoever
/// reads it may write nothing back for hours.
#[test]
fn what_an_agent_said_last_is_flushed() {
    if isolated("host::agent_execution::continuation::tests::what_an_agent_said_last_is_flushed")
        .is_some()
    {
        return;
    }
    let chat = Limited::worked();
    let id = chat.chat.id;
    let history = chat.history(&chat.accounts.default).canonicalize().unwrap();
    let handle = chat.handle(id);
    chat.prompt(id, "COURIER_BACKGROUND");
    let subagents = || handle.background_stops().subagents;
    eventually("the turn starting a subagent", || {
        !subagents().is_empty() && handle.turn_state().running
    });
    // It is told nothing of the prompt, so what it flushes is for the turn's end.
    let services = chat.host.services();
    services.set_transcript_flush(Some(transcript_flush::start().unwrap()));
    std::fs::write(chat.root.join("courier-release"), "").unwrap();
    eventually("the conversation being flushed", || {
        !flushed_lengths(&history).is_empty()
    });
    assert_eq!(subagents(), ["courier-child"]);
}

/// The daemon that heard of the last answer may have gone before it flushed it.
#[test]
fn a_chat_that_outlived_a_daemon_is_flushed_by_the_next() {
    if isolated("host::agent_execution::continuation::tests::a_chat_that_outlived_a_daemon_is_flushed_by_the_next").is_some() {
        return;
    }
    let chat = Limited::worked();
    let history = chat.history(&chat.accounts.default).canonicalize().unwrap();
    let services = chat.host.services();
    services.set_transcript_flush(Some(transcript_flush::start().unwrap()));
    chat.host.lock().unwrap().chat_reattached(chat.chat.id);
    eventually("the conversation being flushed", || {
        !flushed_lengths(&history).is_empty()
    });
}

#[test]
fn a_conversation_lost_with_the_power_begins_anew_with_its_prompt() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_lost_with_the_power_begins_anew_with_its_prompt").is_some() {
        return;
    }
    begins_anew(Goes::Power);
}

#[test]
fn a_conversation_lost_with_the_power_during_an_update_begins_anew_with_its_prompt() {
    if isolated("host::agent_execution::continuation::tests::a_conversation_lost_with_the_power_during_an_update_begins_anew_with_its_prompt").is_some() {
        return;
    }
    begins_anew(Goes::ProcessThenPower);
}

/// As installed, where whoever opens it waits for its name before the prompt.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_conversation_lost_with_the_power_begins_anew_in_a_helper_of_its_own() {
    if isolated_retained() {
        return;
    }
    begins_anew(Goes::Power);
}

/// It stays the message of whoever sent it.
#[test]
fn an_agents_prompt_lost_with_the_power_goes_again_under_its_name() {
    if isolated("host::agent_execution::continuation::tests::an_agents_prompt_lost_with_the_power_goes_again_under_its_name").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let sender = TerminalId::new();
    let (run, prompt) = agent.asked_after(Loses {
        key: crate::agent_execution::owner_run_key(sender, "next"),
        to: Goes::Power,
        saved: |_| String::new(),
        keeps_conversation: true,
        keeps_file: true,
    });
    assert!(prompt.contains("[cagents task from session "), "{prompt}");
    assert!(prompt.contains(chat::GIVEN_AGAIN), "{prompt}");
    let shown = agent.shows_asked();
    assert!(
        matches!(&shown, chat::ItemContent::Delivery { sender: from, body, .. }
            if sender.to_string().starts_with(from.as_str()) && body == "HOLD_UNTIL_INTERRUPT"),
        "{shown:?}"
    );
    agent.stops(run);
}

/// A conversation that has the prompt is only asked to go on. So is one whose
/// process was ended, whatever its file seems to have: that had time to write
/// it.
fn goes_on_alone(name: &str, to: Goes, saved: fn(String) -> String) {
    if isolated(name).is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let (run, prompt) = agent.asked_after(Loses {
        key: "follow-up".into(),
        to,
        saved,
        keeps_conversation: true,
        keeps_file: true,
    });
    assert!(prompt.contains(chat::CONTINUE_AFTER_CUT), "{prompt}");
    assert!(!prompt.contains("HOLD_UNTIL_INTERRUPT"), "{prompt}");
    assert!(!prompt.contains("stands above once more"), "{prompt}");
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    assert_eq!(agent.chat.prompts().len(), 3, "it is asked once");
}

#[test]
fn a_prompt_that_outlived_the_power_cut_is_not_sent_again() {
    goes_on_alone(
        "host::agent_execution::continuation::tests::a_prompt_that_outlived_the_power_cut_is_not_sent_again",
        Goes::Power,
        |row| row,
    );
}

#[test]
fn a_prompt_that_outlived_a_power_cut_during_an_update_is_not_sent_again() {
    goes_on_alone(
        "host::agent_execution::continuation::tests::a_prompt_that_outlived_a_power_cut_during_an_update_is_not_sent_again",
        Goes::ProcessThenPower,
        |row| row,
    );
}

#[test]
fn a_prompt_is_not_sent_again_where_only_its_process_ended() {
    goes_on_alone(
        "host::agent_execution::continuation::tests::a_prompt_is_not_sent_again_where_only_its_process_ended",
        Goes::ShutDown,
        |_| String::new(),
    );
}

#[cfg(target_os = "linux")]
impl LimitedAgent {
    /// A Codex agent whose first run ended well, in Workspace write where
    /// Codex opens it again in full access. A pane shows it.
    fn codex() -> Self {
        let (host, mut request, root, accounts) = Limited::installation_of(Provider::Codex);
        super::super::tests::install_codex(&root);
        accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
        codex_answers(&accounts.default, CODEX_FULL_ACCESS_CONFIG);
        let home = accounts.default.resolved_home().unwrap();
        std::fs::write(home.join("fixture-turn-audit.json"), "[]").unwrap();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.provider = Provider::Codex;
        let courier = Some(Courier::start(&host).unwrap());
        let run = submitted(&host, request);
        let ended = run_ended(&host, run.id);
        assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
        let agent = run.agent;
        let id = session(&host, agent);
        let chat = host.lock().unwrap().chats[&id].current_session();
        let chat = Limited {
            host,
            root,
            accounts,
            chat,
            conversation: OnceLock::new(),
            courier,
            sockets: None,
            picks: None,
            daemon: None,
        };
        chat.choose_mode_unadmitted("workspaceWrite");
        let mut opens: serde_json::Value = serde_json::from_str(CODEX_FULL_ACCESS_CONFIG).unwrap();
        opens["forgetsPermissions"] = true.into();
        std::fs::write(home.join("fixture-permissions.json"), opens.to_string()).unwrap();
        let agent = Self { chat, agent };
        agent.name_conversation();
        agent.chat.save_pane(agent.chat.chat.clone());
        agent
    }

    /// The computer restarts. The next daemon has the boot the kernel names, so
    /// all that was saved is left by an earlier one.
    fn reboot_codex(&mut self) {
        let path = self.chat.root.join("registry.sqlite3");
        let boot = self.chat.host.proof().boot_id.to_string();
        self.chat.reboot_after("the-kernels", || {
            let database = rusqlite::Connection::open(path).unwrap();
            let columns = "SELECT m.name, c.name FROM sqlite_schema m, pragma_table_info(m.name) c
                 WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite_%'";
            let columns: Vec<(String, String)> = database
                .prepare(columns)
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            for (table, column) in columns {
                let changes = format!(
                    "UPDATE \"{table}\" SET \"{column}\" = replace(\"{column}\", ?1, 'an-earlier-boot')
                     WHERE typeof(\"{column}\") = 'text' AND instr(\"{column}\", ?1)"
                );
                database.execute(&changes, [&boot]).unwrap();
            }
        });
    }

    /// How many turns Codex was asked for.
    fn codex_turns(&self) -> usize {
        let home = self.chat.accounts.default.resolved_home().unwrap();
        let asked = std::fs::read_to_string(home.join("fixture-turn-audit.json")).unwrap();
        let asked: Vec<serde_json::Value> = serde_json::from_str(&asked).unwrap();
        asked.len()
    }

    /// How often Codex finished a turn that `text` began.
    fn codex_was_told(&self, text: &str) -> usize {
        let home = self.chat.accounts.default.resolved_home().unwrap();
        let conversation = self.chat.chat.launch.session_id.as_deref().unwrap();
        let kept = file_named(&home.join("sessions"), &format!("-{conversation}.jsonl"));
        let kept = std::fs::read_to_string(kept).unwrap();
        kept.matches(text).count()
    }

    /// It has the chat it had, in the mode it had, and its pane shows that.
    fn assert_goes_on_in_its_chat(&self) {
        let id = self.chat.chat.id;
        self.chat.settles_in_its_mode(id);
        assert_eq!(self.chat.mode(id).as_deref(), Some("workspaceWrite"));
        let (bound, shown) = self.registry(|registry| {
            (
                registry.agent(self.agent).unwrap().session,
                registry.chat_pane_descriptor(id).unwrap(),
            )
        });
        let shown = shown.expect("the pane is kept");
        assert_eq!(shown.proof.as_ref(), Some(self.chat.host.proof()));
        assert_eq!(shown.launch.session_id, self.chat.chat.launch.session_id);
        assert_eq!(bound, Some(HostedSession::Chat(shown)));
    }
}

/// Nothing records that a Codex agent's process stopped with the computer. A
/// message or `cagents resume` opens its chat again, also where a pane shows
/// it. A turn that was cut off goes on once, and what waited behind it follows.
#[cfg(target_os = "linux")]
#[test]
fn a_codex_agent_goes_on_after_a_reboot() {
    if isolated("host::agent_execution::continuation::tests::a_codex_agent_goes_on_after_a_reboot")
        .is_some()
    {
        return;
    }
    let mut agent = LimitedAgent::codex();
    agent.reboot_codex();
    let run = agent.submit("Carry on");
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    agent.assert_goes_on_in_its_chat();
    assert_eq!(agent.codex_was_told("Carry on"), 1);
    assert_eq!(agent.codex_turns(), 2);

    let home = agent.chat.accounts.default.resolved_home().unwrap();
    let answers = std::fs::read_to_string(home.join("fixture-turn.json")).unwrap();
    let mut works: serde_json::Value = serde_json::from_str(&answers).unwrap();
    works["running"] = serde_json::json!({"items": [], "seconds": 3600});
    std::fs::write(home.join("fixture-turn.json"), works.to_string()).unwrap();
    let cut = agent.submit("Build it");
    let state = |run| agent.registry(|registry| registry.agent_run(run).unwrap().state);
    eventually("the turn beginning", || {
        state(cut) == RunState::Running && agent.codex_turns() == 3
    });
    let waits = agent.submit("Then test it");
    assert_eq!(state(waits), RunState::Accepted);
    std::fs::write(home.join("fixture-turn.json"), answers).unwrap();
    // The next look must not find it before the daemon is gone.
    agent.chat.courier = None;
    cut_off_at_exit(&agent.chat.host);
    agent.reboot_codex();
    for run in [cut, waits] {
        let ended = run_ended(&agent.chat.host, run);
        assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    }
    agent.assert_goes_on_in_its_chat();
    assert_eq!(agent.codex_was_told(chat::CONTINUE_AFTER_CUT), 1);
    assert_eq!(agent.codex_was_told("Then test it"), 1);
    assert_eq!(agent.codex_turns(), 5, "no turn is asked for twice");

    let mut session = agent.chat.session(agent.chat.chat.id);
    session.proof.as_mut().unwrap().boot_id = "an-earlier-boot".into();
    agent.reboot_codex();
    let person = crate::agent_execution::Origin::User;
    let opened =
        resume::reopen(&agent.chat.host, &session, resume::Basis::Explicit(&person)).unwrap();
    assert_eq!(opened.session.id, session.id);
    agent.assert_goes_on_in_its_chat();
    assert_eq!(agent.codex_turns(), 5, "resuming asks for nothing");
}

/// The person stops a run that was cut off before it goes on, whoever started
/// its agent. It stays stopped with the next courier, and its owner learns what
/// it had done.
#[test]
fn a_run_cut_off_that_the_person_stops_does_not_go_on() {
    if isolated("host::agent_execution::continuation::tests::a_run_cut_off_that_the_person_stops_does_not_go_on").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let accounts = &agent.chat.accounts;
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    let run = agent.at_work();
    agent.name_conversation();
    agent.chat.courier = None;
    cut_off_at_exit(&agent.chat.host);
    crate::host::finish_chat_shutdown(&agent.chat.host).unwrap();
    let (next, _, path) = fixture_after_a_reboot();
    crate::host::model::Registry::at(&path)
        .unwrap()
        .interrupt_unproven_agent_runs(now())
        .unwrap();
    next.lock().unwrap().register_client(WINDOW);
    agent.chat.host = next;
    let host = &agent.chat.host;
    let chat = session(host, agent.agent);
    let waits = || {
        agent.registry(|registry| {
            let runs = registry.cut_off_runs_going_on().unwrap();
            runs.iter().any(|cut| cut.run == run && cut.waits)
        })
    };
    assert!(waits());

    let stop = || super::super::ownership::stop_cut_run(host, chat);
    assert_eq!(
        super::super::ownership::stop_cut_run(host, TerminalId::new()),
        Ok(false)
    );
    assert!(waits());
    assert_eq!(stop(), Ok(true));
    let ended = run_ended(host, run);
    assert_eq!(ended.state, RunState::Cancelled, "{ended:?}");
    assert_eq!(ended.result.text, "Read the code.");
    assert!(!waits());
    assert_eq!(stop(), Ok(false), "nothing waits any more");

    agent.chat.courier = Some(Courier::start(host).unwrap());
    for _ in 0..3 {
        agent.chat.scan();
    }
    assert!(agent.chat.running().is_empty());
    assert_eq!(agent.chat.prompts().len(), 2, "it is asked nothing more");
}

/// Stopped as its dispatcher waits for the provider, it is not sent.
#[test]
fn a_run_cut_off_that_the_person_stops_as_it_is_sent_does_not_go_on() {
    if isolated("host::agent_execution::continuation::tests::a_run_cut_off_that_the_person_stops_as_it_is_sent_does_not_go_on").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let run = agent.at_work();
    agent.name_conversation();
    agent.chat.courier = None;
    cut_off_at_exit(&agent.chat.host);
    let host = &agent.chat.host;
    let chat = session(host, agent.agent);
    let control = host.lock().unwrap().control_gate.clone();
    let gate = super::super::agent_gate(host, agent.agent);
    *gate.lock().unwrap() = Some(super::super::Undelivered {
        run,
        admission: Some(control.shared().retain(std::sync::Arc::clone(&control))),
    });
    assert_eq!(super::super::ownership::stop_cut_run(host, chat), Ok(true));
    *gate.lock().unwrap() = None;
    assert_eq!(run_ended(host, run).state, RunState::Cancelled);
}

/// Where somebody picked that mode, it has it in a project that is off by then.
#[test]
fn an_agent_cut_off_by_a_reboot_keeps_a_picked_mode_in_a_project_that_is_off() {
    if isolated("host::agent_execution::continuation::tests::an_agent_cut_off_by_a_reboot_keeps_a_picked_mode_in_a_project_that_is_off").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let accounts = &agent.chat.accounts;
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    agent.chat.keep_picks();
    agent.chat.choose_mode_unadmitted("acceptEdits");
    agent.chat.turn_off_project_in_plan_mode();
    let run = agent.at_work();
    agent.chat.save_pane(agent.chat.session(agent.chat.chat.id));
    keep_modes(&agent.chat.host);
    see_picked_modes(&agent.chat.host);
    // The next look must not find it before the daemon is gone.
    agent.chat.courier = None;
    cut_off_at_exit(&agent.chat.host);
    agent.chat.reboot();

    agent.assert_reports_all(run);
    let opened = agent.chat.handle(session(&agent.chat.host, agent.agent));
    assert_eq!(opened.permission_mode().as_deref(), Some("acceptEdits"));
}

/// A mode that comes only once the turn ends stays picked however long that is.
#[test]
fn a_mode_picked_during_a_long_turn_stays_picked() {
    if isolated(
        "host::agent_execution::continuation::tests::a_mode_picked_during_a_long_turn_stays_picked",
    )
    .is_some()
    {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let accounts = &agent.chat.accounts;
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    agent.chat.keep_picks();
    agent.at_work();
    // Only the looks made here count.
    agent.chat.courier = None;
    let host = &agent.chat.host;
    let session = agent.chat.session(agent.chat.chat.id);
    let handle = agent.chat.handle(session.id);
    let shown = handle.permission_mode();
    assert!(shown.is_some_and(|mode| mode != "bypassPermissions"));
    assert!(handle.turn_state().running);
    let chats = host.services().unfinished().unwrap();
    chats.pick_mode(session.id, &conversation_of(&session), "bypassPermissions");
    for _ in 0..3 {
        see_picked_modes(host);
    }
    assert!(chats.is_picked(&session, "bypassPermissions"));
    // The process that has it is another one.
    chats.mode_seen(&session, uuid::Uuid::new_v4(), "bypassPermissions");
    assert_eq!(
        chats.picked_mode(&session).as_deref(),
        Some("bypassPermissions")
    );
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
    super::super::fail_dispatch(host, &accepted, RunState::Interrupted, why.into(), None);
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

/// A Codex agent and its run under way, whose turn its provider knows by `key`.
fn codex_run(key: &str) -> (SharedHost, chat::Session, RunId) {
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
            provider_key: key.into(),
        };
        let run = accepted.run;
        registry.update_agent_run(run.id, run.revision, started, now())?;
        Ok(run.id)
    })
    .unwrap();
    (host, session, run)
}

/// Has Codex save the conversation of `session` as `rows`. Returns the file.
fn save_rollout(session: &chat::Session, rows: &[String]) -> PathBuf {
    let home = Provider::Codex.session_root(&session.launch.recipe);
    let day = home.unwrap().join("sessions/2026/11/06");
    std::fs::create_dir_all(&day).unwrap();
    let conversation = session.launch.session_id.as_ref().unwrap();
    let rollout = day.join(format!("rollout-2026-11-06T12-00-00-{conversation}.jsonl"));
    std::fs::write(&rollout, rows.concat()).unwrap();
    rollout
}

fn codex_says(text: &str) -> String {
    let said = serde_json::json!({"type": "response_item", "payload": {
        "type": "message", "id": text, "role": "assistant",
        "content": [{"type": "output_text", "text": text}],
    }});
    format!("{said}\n")
}

/// A Codex agent's run that was cut off after it said "Done.", and the file
/// its conversation is saved in, which doesn't have the turn's end yet.
fn cut_off_codex_run() -> (SharedHost, chat::Session, RunId, PathBuf) {
    let (host, session, run) = codex_run("codex:run");
    cut_off_at_exit(&host);
    let asked = codex_event(serde_json::json!({"type": "item_completed", "item": {
        "type": "UserMessage", "id": "item", "client_id": "run", "content": [],
    }}));
    let started = codex_event(serde_json::json!({"type": "task_started"}));
    let rollout = save_rollout(&session, &[started, asked, codex_says("Done.")]);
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
    super::super::fail_dispatch(&host, &accepted, RunState::Interrupted, why.into(), None);
    let ended = with_registry(&host, |registry| registry.agent_run(run)).unwrap();
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    assert_eq!(ended.result.text, "Done.");
}

/// Version 0.2.19 told Codex nothing to know a turn by, and is killed while its
/// agent works. How Codex ends that turn without it, `ending`, ends the run,
/// not the turn before it or one that Codex began by itself since.
#[cfg(target_os = "linux")]
fn codex_run_through_an_update(ending: serde_json::Value) -> Run {
    let (host, session, run) = codex_run("codex-request:cagents-10");
    let event = |at_ms: u64, payload: serde_json::Value| {
        let at = crate::moment::timestamp_ms(at_ms).unwrap().to_string();
        let row = serde_json::json!({"timestamp": at, "type": "event_msg", "payload": payload});
        format!("{row}\n")
    };
    let started = |at_ms| event(at_ms, serde_json::json!({"type": "task_started"}));
    let finished = |at_ms, answer: &str| {
        let payload = serde_json::json!({"type": "task_complete", "last_agent_message": answer});
        event(at_ms, payload)
    };
    let asked_ms = with_registry(&host, |registry| registry.agent_run(run))
        .unwrap()
        .started_ms
        .unwrap();
    let ended_ms = asked_ms + 2;
    let saved = [
        started(asked_ms - 9_000),
        codex_says("Before."),
        finished(asked_ms - 1_000, "Before."),
        started(asked_ms + 1),
        codex_says("Done."),
    ];
    let rollout = save_rollout(&session, &saved);

    let mut noted = crate::update::Hosted::default();
    noted.ended_ms = ended_ms;
    noted.stayed.push(crate::update::StayedChat {
        chat: session.id,
        permission_mode: None,
    });
    let root = PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
    let next = replaced(&host, &root, None, &noted);
    let read = || with_registry(&next, |registry| registry.agent_run(run)).unwrap();
    assert_eq!(read().state, RunState::Accepted);

    let since = [
        event(ended_ms + 1, ending),
        started(ended_ms + 2),
        codex_says("Later."),
        finished(ended_ms + 3, "Later."),
    ];
    append(&rollout, &since.concat());
    super::super::start_queued(&next, |_| false).unwrap();
    read()
}

#[cfg(target_os = "linux")]
#[test]
fn a_codex_run_that_works_on_through_an_update_has_its_answer() {
    if isolated("host::agent_execution::continuation::tests::a_codex_run_that_works_on_through_an_update_has_its_answer").is_some() {
        return;
    }
    let ending = serde_json::json!({"type": "task_complete", "last_agent_message": "Done."});
    let ended = codex_run_through_an_update(ending);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    assert_eq!(ended.result.text, "Done.");
}

/// Somebody had asked it to stop just before the update, which only Codex knows.
#[cfg(target_os = "linux")]
#[test]
fn a_codex_run_stopped_as_an_update_began_does_not_go_on() {
    if isolated("host::agent_execution::continuation::tests::a_codex_run_stopped_as_an_update_began_does_not_go_on").is_some() {
        return;
    }
    let ending = serde_json::json!({"type": "turn_aborted", "reason": "interrupted"});
    let ended = codex_run_through_an_update(ending);
    assert_eq!(ended.state, RunState::Cancelled, "{ended:?}");
    assert_eq!(ended.result.text, "Done.");
}

/// When a cut-off Codex run's rollout cannot be read, settling returns an error
/// without marking the turn counted so the run retries and finishes with its
/// saved answer once the rollout is readable instead of repeating the turn.
#[test]
fn codex_rollout_read_error_retries_cut_turn() {
    if isolated(
        "host::agent_execution::continuation::tests::codex_rollout_read_error_retries_cut_turn",
    )
    .is_some()
    {
        return;
    }
    let (host, session, run, rollout) = cut_off_codex_run();
    append(&rollout, &codex_finished());
    let away = rollout.with_extension("away");
    std::fs::rename(&rollout, &away).unwrap();

    let registry = registry(&host).unwrap();
    let settled =
        super::super::settle_cut_turn(&host, &registry, run, &session, super::super::CutTurn::Over);
    assert!(settled.is_err(), "{settled:?}");
    let uncounted = registry.lock().unwrap().uncounted_cut_turn(run).unwrap();
    assert_eq!(uncounted.as_deref(), Some("codex:run"));

    let accepted = {
        let store = registry.lock().unwrap();
        let run = store.agent_run(run).unwrap();
        Accepted {
            agent: store.agent(run.agent).unwrap(),
            run,
            created: true,
        }
    };
    let before = now();
    let started = super::super::start(&host, &accepted).unwrap();
    assert_eq!(started, Start::Queued { behind: None });
    let execution = host.execution();
    assert!(execution.reopening_waits(accepted.agent.id, run, before));
    {
        let store = registry.lock().unwrap();
        assert!(store.agent_run_is_queued(run).unwrap());
        assert_eq!(
            store.uncounted_cut_turn(run).unwrap().as_deref(),
            Some("codex:run")
        );
        assert_eq!(store.agent_run(run).unwrap().state, RunState::Accepted);
    }

    // Once the rollout is readable again, the next retry finishes with its
    // saved answer without reopening Codex or sending a duplicate prompt.
    std::fs::rename(&away, &rollout).unwrap();
    host.execution().reopening_ended(accepted.agent.id);
    let retried = super::super::start(&host, &accepted).unwrap();
    assert_eq!(retried, Start::Sent { resumed: false });
    let ended = registry.lock().unwrap().agent_run(run).unwrap();
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    assert_eq!(ended.result.text, "Done.");
    assert_eq!(
        registry.lock().unwrap().uncounted_cut_turn(run).unwrap(),
        None
    );
}

/// Whatever a person chose about the update that was interrupted, nothing goes
/// on in a conversation whose old provider may still work in it. That needs no
/// sign of the provider, such as an environment that can be read.
#[test]
fn an_agent_cut_off_waits_for_the_person_while_its_old_provider_may_work() {
    if isolated("host::agent_execution::continuation::tests::an_agent_cut_off_waits_for_the_person_while_its_old_provider_may_work").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let accounts = &agent.chat.accounts;
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    let run = agent.at_work();
    agent.name_conversation();
    let at_work = agent.chat.killed();

    let held = run_ended(&agent.chat.host, run);
    assert_eq!(held.state, RunState::Interrupted, "{held:?}");
    let reason = held.result.diagnostic.as_deref().unwrap_or_default();
    assert!(
        reason.contains("cagents could not carry it on: "),
        "{reason}"
    );
    assert_eq!(agent.chat.prompts().len(), 2, "it is asked nothing more");

    // The next daemon leaves it to the person too.
    agent.chat.killed();
    agent.chat.scan();
    let still = agent.registry(|registry| registry.agent_run(run).unwrap());
    assert_eq!(still.state, RunState::Interrupted, "{still:?}");
    assert_eq!(still.result.diagnostic, held.result.diagnostic);
    assert_eq!(agent.chat.prompts().len(), 2, "it is asked nothing more");
    crate::host::finish_chat_shutdown(&at_work).unwrap();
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

/// A prompt for an agent whose last run ended at the limit goes on as any run
/// the limit stops.
#[test]
fn a_prompt_for_a_limited_agent_goes_on_under_an_account_with_room() {
    if isolated("host::agent_execution::continuation::tests::a_prompt_for_a_limited_agent_goes_on_under_an_account_with_room").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let stopped = agent.stopped_and_undecided();
    agent.interrupt();
    assert_eq!(
        run_ended(&agent.chat.host, stopped).state,
        RunState::Cancelled
    );
    // Its wait, where the courier had saved one, would go before the prompt.
    eventually("the stopped run's wait ending", || {
        agent.chat.scan();
        agent.chat.wait().is_none()
    });
    let chat = agent.chat.chat.id;
    let turn = Turn::of(&agent.chat.host, chat).unwrap();
    let courier = agent.chat.continuations();
    assert!(courier.continuations().has_ended(chat, &turn));
    let run = agent.submit("USAGE_LIMIT again");
    // The interrupt was of the earlier run. Codex can refuse this one before
    // its turn counts as another.
    assert!(!courier.continuations().has_ended(chat, &turn));
    agent.chat.hold(false);
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    agent.chat.assert_moved();
}

/// A turn of the person who took the agent over goes on before a prompt its
/// owner sent since, which would otherwise come instead of it.
#[test]
fn a_prompt_waits_for_a_persons_stopped_turn_to_go_on() {
    if isolated("host::agent_execution::continuation::tests::a_prompt_waits_for_a_persons_stopped_turn_to_go_on").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    agent.chat.prompt(agent.chat.chat.id, "USAGE_LIMIT");
    eventually("the person's turn waiting", || {
        agent.chat.scan();
        agent
            .chat
            .wait()
            .is_some_and(|wait| wait.run.is_none() && wait.waits_for.is_some())
    });

    let (waiting, start) = super::super::prompt(
        &agent.chat.host,
        &Authority::default(),
        follow_up(agent.agent, "then this"),
        false,
    )
    .unwrap();
    assert_eq!(start, Start::Queued { behind: None });
    agent.chat.scan();
    assert_eq!(agent.chat.prompts().len(), 2);

    agent.chat.account_is_back();
    agent.chat.scan();
    let ended = run_ended(&agent.chat.host, waiting.run.id);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    let prompts = agent.chat.prompts();
    assert_eq!(prompts.len(), 4, "{prompts:?}");
    assert!(
        prompts[2].contains(chat::CONTINUE_PAST_LIMIT),
        "{prompts:?}"
    );
    assert!(prompts[3].contains("then this"), "{prompts:?}");
}

/// The daemon doesn't carry on a run of an agent a person took over, so a
/// prompt the limit refused would be lost. It waits for the reset instead.
#[test]
fn a_prompt_nothing_would_carry_on_waits_for_the_reset() {
    if isolated("host::agent_execution::continuation::tests::a_prompt_nothing_would_carry_on_waits_for_the_reset").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    with_registry(&agent.chat.host, |registry| {
        registry.claim_agent_interaction(agent.agent, None)
    })
    .unwrap();
    let stopped = agent.submit("USAGE_LIMIT");
    assert_eq!(run_ended(&agent.chat.host, stopped).state, RunState::Failed);

    let (waiting, start) = super::super::prompt(
        &agent.chat.host,
        &Authority::default(),
        follow_up(agent.agent, "once it resets"),
        false,
    )
    .unwrap();
    assert_eq!(start, Start::Queued { behind: None });
    agent.chat.scan();
    let run = agent.registry(|registry| registry.agent_run(waiting.run.id).unwrap());
    assert_eq!(run.state, RunState::Accepted, "{run:?}");
    assert_eq!(agent.chat.prompts().len(), 2);

    agent.chat.account_is_back();
    agent.chat.scan();
    let ended = run_ended(&agent.chat.host, run.id);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    assert!(agent.chat.prompts()[2].contains("once it resets"));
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
        "only whoever may close it waits for that"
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

/// The limit refuses it there at once, and it goes on once the account is back.
#[test]
fn a_limited_agent_keeps_a_prompt_where_no_account_has_room() {
    if isolated("host::agent_execution::continuation::tests::a_limited_agent_keeps_a_prompt_where_no_account_has_room").is_some() {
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
    // Its wait, where the courier had saved one, would go before the prompt.
    eventually("the stopped run's wait ending", || {
        agent.chat.scan();
        agent.chat.wait().is_none()
    });
    let run = agent.waiting_run_of("USAGE_LIMIT once more");
    agent.chat.assert_stays(3);
    agent.chat.account_is_back();
    agent.chat.scan();
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    agent.chat.settled();
    agent.chat.assert_stays(4);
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

/// A later release can save a run in a way this one can't read, which doesn't
/// end what it waits for.
#[test]
fn a_run_that_cannot_be_read_still_waits() {
    if isolated("host::agent_execution::continuation::tests::a_run_that_cannot_be_read_still_waits")
        .is_some()
    {
        return;
    }
    let agent = LimitedAgent::new(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    let run = agent.waiting_run();
    let changed = agent.registry(|registry| {
        registry.fixture_connection().execute(
            "UPDATE agent_runs SET record = json_set(record, '$.state', 'Later') WHERE id = ?1",
            [run.to_string()],
        )
    });
    assert_eq!(changed.unwrap(), 1);
    agent.chat.look_now();
    agent.chat.scan();
    assert!(agent.is_held(run));
    assert_eq!(agent.chat.wait().and_then(|wait| wait.run), Some(run));
}

/// Nor does saving how the run goes on that way, whether or not a daemon hosts
/// its conversation. It goes on as that says once it can be read again.
#[test]
fn a_run_whose_wait_cannot_be_read_still_waits() {
    if isolated(
        "host::agent_execution::continuation::tests::a_run_whose_wait_cannot_be_read_still_waits",
    )
    .is_some()
    {
        return;
    }
    let mut agent = LimitedAgent::new(|accounts, _| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    let run = agent.waiting_run();
    let save_phase = |agent: &LimitedAgent, phase: &str| {
        let changed = agent.registry(|registry| {
            registry.fixture_connection().execute(
                "UPDATE chat_limit_waits SET record = json_set(record, '$.phase', ?1)",
                [phase],
            )
        });
        assert_eq!(changed.unwrap(), 1);
    };
    save_phase(&agent, "Later");
    agent.chat.look_now();
    agent.chat.scan();
    assert!(agent.is_held(run));
    agent.chat.reboot();
    agent.chat.scan();
    assert!(agent.is_held(run));
    assert_eq!(agent.chat.wait(), None);

    save_phase(&agent, "Waiting");
    agent
        .chat
        .accounts
        .keep(&agent.chat.accounts.other, UsageStatus::Ok, 0.0);
    eventually("the run going on", || {
        agent.chat.look_now();
        agent.chat.scan();
        !agent.is_held(run)
    });
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    let prompts = agent.chat.prompts();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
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
            billed: None,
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
            billed: None,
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
            billed: None,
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
        Limited::without_own_login(accounts);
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
        registry.give_up_held_run(run, Some(WHY), None, now())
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

/// If the daemon is killed right after a failed run commits (before
/// `continuation::reported` populates RAM) or again within `RECENT`, a freshly
/// started daemon still leaves the ended run alone and creates no limit wait.
#[test]
fn a_taken_over_run_stays_ended_when_killed_before_reported_and_within_recent() {
    if isolated("host::agent_execution::continuation::tests::a_taken_over_run_stays_ended_when_killed_before_reported_and_within_recent").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let chat = agent.chat.chat.id;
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
    // Drop the courier and clear its handle before the failure commits so
    // `continuation::reported` never populates in-memory `state.ended`.
    agent.chat.courier = None;
    agent.chat.host.services().set_mailbox(None);
    std::fs::write(agent.chat.root.join("limit-release"), "").unwrap();
    agent.assert_failed_at_the_limit(run);
    eventually("the turn running out", || ran_out(&agent.chat.handle(chat)));

    // Window A: a freshly started daemon (empty `Continuations`) still refuses
    // to carry the ended run on, even with a forward clock step.
    let turn = Turn::of(&agent.chat.host, chat).unwrap();
    let at = now();
    assert!(matches!(
        Continuations::default()
            .judge(
                &agent.chat.host,
                chat,
                Stop::new(turn, at.saturating_add(60_000)),
                None,
                at.saturating_add(60_000),
            )
            .unwrap(),
        Verdict::Leave
    ));
    agent.chat.courier = Some(Courier::start(&agent.chat.host).unwrap());
    agent.chat.settled();
    assert!(agent.chat.wait().is_none());
    agent.chat.assert_stays(2);

    // Window B (Path 1): another kill within `RECENT` still leaves it ended.
    agent.chat.courier = None;
    agent.chat.host.services().set_mailbox(None);
    agent.chat.courier = Some(Courier::start(&agent.chat.host).unwrap());
    agent.chat.settled();
    assert!(agent.chat.wait().is_none());
    agent.chat.assert_stays(2);
}

/// If a held run is given up by `settle_held` after a person takes the agent
/// over and the daemon is killed within `RECENT`, a freshly started daemon
/// still leaves that ended run alone and creates no limit wait.
#[test]
fn a_held_run_given_up_after_takeover_stays_ended_across_kill() {
    if isolated("host::agent_execution::continuation::tests::a_held_run_given_up_after_takeover_stays_ended_across_kill").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let chat = agent.chat.chat.id;
    let run = agent.stopped_and_undecided();
    eventually("the held turn running out", || {
        ran_out(&agent.chat.handle(chat))
    });
    with_registry(&agent.chat.host, |registry| {
        registry.claim_agent_interaction(agent.agent, None)
    })
    .unwrap();
    agent.chat.hold(false);
    assert_eq!(run_ended(&agent.chat.host, run).state, RunState::Failed);
    agent.chat.settled();
    assert!(agent.chat.wait().is_none());

    agent.chat.courier = None;
    agent.chat.host.services().set_mailbox(None);
    let turn = Turn::of(&agent.chat.host, chat).unwrap();
    let finished_at = agent.chat.handle(chat).finished_at().unwrap();
    assert!(agent.registry(|registry| {
        registry
            .agent_turn_ended(agent.agent, turn.instance, turn.number, finished_at, true)
            .unwrap()
    }));
    assert!(!agent.registry(|registry| {
        registry
            .agent_turn_ended(
                agent.agent,
                turn.instance,
                turn.number,
                finished_at + 1,
                true,
            )
            .unwrap()
    }));
    let at = now();
    assert!(matches!(
        Continuations::default()
            .judge(&agent.chat.host, chat, Stop::new(turn, at), None, at)
            .unwrap(),
        Verdict::Leave
    ));
    agent.chat.courier = Some(Courier::start(&agent.chat.host).unwrap());
    agent.chat.settled();
    assert!(agent.chat.wait().is_none());
    agent.chat.assert_stays(2);
}

/// A person's own console run (`interactive_run = Some(run)`) is not stamped
/// with `$.ended_turn` and still goes on after a kill.
#[test]
fn a_persons_console_run_still_goes_on_across_kill() {
    if isolated("host::agent_execution::continuation::tests::a_persons_console_run_still_goes_on_across_kill").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let chat = agent.chat.chat.id;
    let run = agent.submit("USAGE_LIMIT LIMIT_ONCE_RELEASED");
    eventually("the console run being under way", || {
        agent.chat.root.join("turn-open").exists()
            && agent.registry(|registry| registry.agent_run(run).unwrap().state)
                == RunState::Running
    });
    with_registry(&agent.chat.host, |registry| {
        registry.claim_agent_interaction(agent.agent, Some(run))
    })
    .unwrap();
    agent.chat.courier = None;
    agent.chat.host.services().set_mailbox(None);
    std::fs::write(agent.chat.root.join("limit-release"), "").unwrap();
    agent.assert_failed_at_the_limit(run);
    eventually("the console turn running out", || {
        ran_out(&agent.chat.handle(chat))
    });

    let turn = Turn::of(&agent.chat.host, chat).unwrap();
    let at = now();
    assert!(matches!(
        Continuations::default()
            .judge(&agent.chat.host, chat, Stop::new(turn, at), None, at)
            .unwrap(),
        Verdict::GoesOn
    ));
    agent.chat.courier = Some(Courier::start(&agent.chat.host).unwrap());
    eventually("the console run going on", || {
        agent.chat.scan();
        agent.chat.prompts().len() == 3
    });
    agent.chat.assert_moved();
    assert!(agent.chat.prompts()[2].contains(chat::CARRY_ON));
}

/// Even when the daemon is killed between a held run stopping and `settle_held`
/// failing it — and killed again right after `settle_held` — the person's own
/// later turn still goes on, including across a backward clock step.
#[test]
fn a_persons_own_turn_goes_on_after_a_kill_between_the_two_ends() {
    if isolated("host::agent_execution::continuation::tests::a_persons_own_turn_goes_on_after_a_kill_between_the_two_ends").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let chat = agent.chat.chat.id;
    let run = agent.stopped_and_undecided();
    eventually("the held turn running out", || {
        ran_out(&agent.chat.handle(chat))
    });
    agent.chat.scan();
    let held_turn = Turn::of(&agent.chat.host, chat).unwrap();
    let held_ended = agent
        .registry(|registry| {
            registry
                .held_agent_runs()
                .unwrap()
                .into_iter()
                .find(|held| held.run == run)
                .and_then(|held| held.ended_turn)
        })
        .expect("held run carries ended_turn");
    assert_eq!(
        (held_ended.instance, held_ended.turn),
        (held_turn.instance, held_turn.number)
    );
    let held_finished_at = held_ended
        .finished_at
        .expect("held run records finished_at once the turn finishes");

    // Kill #1 before the person's turn and before `settle_held`: wipes both
    // `state.written` and `state.ended`. Forget any `LimitWait` saved for the
    // held run so the post-kill daemon settles the held run itself.
    agent.chat.courier = None;
    agent.chat.host.services().set_mailbox(None);
    with_registry(&agent.chat.host, |registry| {
        let wait = registry.limit_waits()?.pop();
        wait.map_or(Ok(false), |wait| registry.forget_limit_wait(&wait))
    })
    .unwrap();
    agent.chat.prompt(chat, "USAGE_LIMIT again");
    eventually("the person's own turn running out", || {
        agent.chat.prompts().len() == 3
            && Turn::of(&agent.chat.host, chat).is_some_and(|turn| turn.number > held_turn.number)
            && ran_out(&agent.chat.handle(chat))
    });
    let person_turn = Turn::of(&agent.chat.host, chat).unwrap();
    assert!(person_turn.number > held_turn.number);

    // A fresh daemon settles the held run using `Left.ended_turn` (the run's
    // own turn), never the person's newer turn currently on the handle.
    let (mut held, unattached) = held_runs(&agent.chat.host).unwrap();
    Continuations::default().settle_held(
        &agent.chat.host,
        &mut held,
        &unattached,
        &[],
        &BTreeMap::new(),
        now(),
    );
    assert_eq!(run_ended(&agent.chat.host, run).state, RunState::Failed);
    let (remaining_held, remaining_unattached) = held_runs(&agent.chat.host).unwrap();
    assert!(remaining_held.is_empty() && remaining_unattached.is_empty());
    assert!(agent.chat.wait().is_none());
    assert!(agent.registry(|registry| {
        registry
            .agent_turn_ended(
                agent.agent,
                held_turn.instance,
                held_turn.number,
                held_finished_at,
                true,
            )
            .unwrap()
    }));
    assert!(!agent.registry(|registry| {
        registry
            .agent_turn_ended(
                agent.agent,
                held_turn.instance,
                held_turn.number,
                held_finished_at + 1,
                true,
            )
            .unwrap()
    }));
    assert!(!agent.registry(|registry| {
        registry
            .agent_turn_ended(
                agent.agent,
                person_turn.instance,
                person_turn.number,
                1,
                false,
            )
            .unwrap()
    }));

    // Kill #2 after `settle_held`: even with empty RAM and a huge backward
    // clock step, the person's own newer turn still goes on.
    assert!(matches!(
        Continuations::default()
            .judge(&agent.chat.host, chat, Stop::new(person_turn, 1), None, 1)
            .unwrap(),
        Verdict::GoesOn
    ));
    agent.chat.window_holds(false);
    agent.chat.courier = Some(Courier::start(&agent.chat.host).unwrap());
    eventually("the person's turn going on after kill", || {
        agent.chat.scan();
        agent.chat.prompts().len() == 4
    });
    agent.chat.assert_moved();
    let prompts = agent.chat.prompts();
    assert!(prompts[3].contains(chat::CARRY_ON), "{prompts:?}");
}

/// After a taken-over run fails with a refused-before-turn limit, `note_finished`
/// backfills `$.ended_turn.finished_at` so after a kill the original refused
/// stop at `t1` stays ended while a person's subsequent refused-before-turn
/// prompt on the same turn number at `t2 > t1` still goes on.
#[test]
fn a_persons_refused_before_turn_prompt_goes_on_across_kill_while_taken_over_run_stays_ended() {
    if isolated("host::agent_execution::continuation::tests::a_persons_refused_before_turn_prompt_goes_on_across_kill_while_taken_over_run_stays_ended").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let chat = agent.chat.chat.id;
    let run = agent.submit("USAGE_LIMIT_BEFORE_TURN LIMIT_ONCE_RELEASED");
    eventually("the refused run being under way", || {
        agent.chat.root.join("turn-open").exists()
            && agent.registry(|registry| registry.agent_run(run).unwrap().state)
                == RunState::Running
    });
    with_registry(&agent.chat.host, |registry| {
        registry.claim_agent_interaction(agent.agent, None)
    })
    .unwrap();
    std::fs::write(agent.chat.root.join("limit-release"), "").unwrap();
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Failed, "{ended:?}");
    let said = ended.result.diagnostic.unwrap();
    assert!(said.contains("usage limit"), "{said}");
    eventually("the refused turn finishing", || {
        ran_out(&agent.chat.handle(chat))
    });
    // Let `note_finished()` observe `handle.finished_at()` and backfill
    // `$.ended_turn.finished_at` on disk.
    agent.chat.settled();
    assert!(agent.chat.wait().is_none());

    // Simulate a daemon kill (empty RAM `Continuations`).
    agent.chat.courier = None;
    agent.chat.host.services().set_mailbox(None);
    let turn = Turn::of(&agent.chat.host, chat).unwrap();
    let t1 = agent.chat.handle(chat).finished_at().unwrap();
    let t2 = t1.saturating_add(1_000);
    let lineage = lineage_of(&agent.chat.host, chat).unwrap();

    assert!(agent.registry(|registry| {
        registry
            .agent_turn_ended(agent.agent, turn.instance, turn.number, t1, true)
            .unwrap()
    }));
    assert!(!agent.registry(|registry| {
        registry
            .agent_turn_ended(agent.agent, turn.instance, turn.number, t2, true)
            .unwrap()
    }));

    let fresh = Continuations::default();
    fresh
        .state()
        .asked
        .insert(lineage, Asked { at: t1, again: 1 });
    assert!(matches!(
        fresh
            .judge(&agent.chat.host, chat, Stop::new(turn, t1), None, t1)
            .unwrap(),
        Verdict::Leave
    ));
    assert!(matches!(
        fresh
            .judge(&agent.chat.host, chat, Stop::new(turn, t2), None, t2)
            .unwrap(),
        Verdict::GoesOn
    ));

    // A freshly started courier still leaves the original refused run alone.
    agent.chat.courier = Some(Courier::start(&agent.chat.host).unwrap());
    agent.chat.settled();
    assert!(agent.chat.wait().is_none());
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
    let mut agent = LimitedAgent::new(|_, _| {});
    let chat = agent.chat.chat.id;
    // Nothing is noted while somebody holds the mode. The courier can, and so
    // does the thread that follows a mode a window chose, over and over.
    agent.chat.courier = None;
    let courier = Courier::paused_for_test(&agent.chat.host).unwrap();
    let handle = agent.chat.handle(chat);
    eventually("the provider becoming ready", || handle.is_ready());
    let mode = "plan".into();
    handle.command(Command::SetPermissionMode { mode }).unwrap();
    eventually("the mode changing", || {
        handle.permission_mode().as_deref() == Some("plan")
    });
    let owed = place(&agent.chat.host, chat).unwrap().name;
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
    let (held, unattached) = held_runs(&agent.chat.host).unwrap();
    let since = held[&agent.chat.chat.id].stopped_ms;
    let look = |at| {
        Continuations::default().settle_held(
            &agent.chat.host,
            &mut held.clone(),
            &unattached,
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
    let (mut held, unattached) = held_runs(&agent.chat.host).unwrap();
    let waiting = held.get_mut(&chat).unwrap();
    // The one there now is idle and shows no limit, which is what lets a run
    // go on in the process it stopped in.
    waiting.session = Some(TerminalId::new());
    let sure = after(waiting.stopped_ms, RETRY);
    let due = Continuations::default().settle_held(
        &agent.chat.host,
        &mut held,
        &unattached,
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
    let (held, unattached) = held_runs(&agent.chat.host).unwrap();
    let limits = BTreeMap::from([(
        agent.chat.chat.id,
        UsageLimit {
            summary: "Claude weekly limit reached".into(),
            reset: None,
            resets_at: None,
        },
    )]);
    let look = |at| {
        Continuations::default().settle_held(
            &agent.chat.host,
            &mut held.clone(),
            &unattached,
            &[],
            &limits,
            at,
        )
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

/// A mode the person chose is there again each time the conversation is opened,
/// before anything is sent, also where its provider never took it.
#[test]
fn a_narrower_mode_chosen_is_there_again_each_time_a_chat_is_opened() {
    if isolated("host::agent_execution::continuation::tests::a_narrower_mode_chosen_is_there_again_each_time_a_chat_is_opened").is_some() {
        return;
    }
    let mut chat = Limited::worked();
    chat.save_pane(chat.session(chat.chat.id));
    let refusal = refuse_modes(&chat.accounts.default);
    chat.command(
        chat.chat.id,
        Command::SetPermissionMode {
            mode: "plan".into(),
        },
    );
    eventually("the provider refusing the mode", || {
        chat.root.join("setting-refused").exists()
    });
    std::fs::remove_file(refusal).unwrap();
    for boot in ["the-second-boot", "the-third-boot"] {
        let session = chat.session(chat.chat.id);
        chat.reboot_into(boot);
        let opened = resume::reopen(&chat.host, &session, resume::Basis::Prompt)
            .unwrap()
            .session
            .id;
        assert_eq!(opened, chat.chat.id, "a direct process keeps its ID");
        let handle = chat.handle(opened);
        eventually("the mode being given", || {
            handle.permission_mode().as_deref() == Some("plan")
        });
        // Mail needs no message of the person before it.
        super::super::begin_courier_work(&chat.host, opened, &handle)
            .unwrap()
            .finish(false);
    }
    assert_eq!(chat.prompts().len(), 1);
}

/// What an agent has is saved after its turn and during it. The person can
/// choose another mode in between, which counts for its next process.
#[test]
fn a_mode_chosen_while_the_one_before_is_being_saved_stays_saved() {
    if isolated("host::agent_execution::continuation::tests::a_mode_chosen_while_the_one_before_is_being_saved_stays_saved").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, request| {
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some("acceptEdits".into());
    });
    // Nothing else saves it here.
    agent.chat.courier = None;
    let id = agent.chat.chat.id;
    let agent = Arc::new(agent);
    let conversation = place(&agent.chat.host, id).unwrap().name;
    let modes = agent.chat.host.services().owed_modes();
    let keep = || keep_agent_mode(&agent.chat.host, id, &agent.chat.handle(id));
    let last = || last_looks(&agent.chat.host, &[id], POLL).unwrap();
    for save in [&keep as &dyn Fn(), &last] {
        let forgotten = |registry: &mut Registry| registry.choose_agent_mode(agent.agent, None);
        with_registry(&agent.chat.host, forgotten).unwrap();
        owed_modes::owe(&agent.chat.host, &conversation, None).unwrap();
        let saved = || agent.registry(|registry| registry.agent_chosen_mode(agent.agent).unwrap());

        // Somebody began to choose one before the conversation had its name.
        let (choosing, chosen) = std::sync::mpsc::channel();
        BEFORE_AGENT_MODE_IS_SAVED.set(Some(Box::new({
            let modes = Arc::clone(&modes);
            move || {
                let held = modes.hold(&id.to_string(), Duration::ZERO).unwrap();
                choosing.send(held).unwrap();
            }
        })));
        save();
        assert_eq!(saved(), None);
        drop(chosen.recv().unwrap());

        BEFORE_AGENT_MODE_IS_SAVED.set(Some(Box::new({
            let agent = Arc::clone(&agent);
            move || agent.chat.choose_mode_unadmitted("plan")
        })));
        save();
        assert!(BEFORE_AGENT_MODE_IS_SAVED.take().is_none());
        assert_eq!(saved().as_deref(), Some("plan"));
    }

    // Nothing looks after the last time, so that waits for who chooses none.
    let forgotten = |registry: &mut Registry| registry.choose_agent_mode(agent.agent, None);
    with_registry(&agent.chat.host, forgotten).unwrap();
    owed_modes::owe(&agent.chat.host, &conversation, None).unwrap();
    BEFORE_AGENT_MODE_IS_SAVED.set(Some(Box::new(move || {
        let held = modes.hold(&id.to_string(), Duration::ZERO).unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(POLL);
            drop(held);
        });
    })));
    last_looks(&agent.chat.host, &[id], CONFIRM).unwrap();
    let saved = agent.registry(|registry| registry.agent_chosen_mode(agent.agent).unwrap());
    assert_eq!(saved.as_deref(), Some("plan"));
}

/// A wider mode that no process ever had doesn't count for the next one.
#[test]
fn a_wider_mode_that_was_refused_does_not_outlive_its_process() {
    if isolated("host::agent_execution::continuation::tests::a_wider_mode_that_was_refused_does_not_outlive_its_process").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let accounts = &agent.chat.accounts;
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    let id = agent.chat.chat.id;
    agent.chat.choose_mode_unadmitted("plan");
    let saved = |agent: &LimitedAgent| {
        agent.registry(|registry| registry.agent_chosen_mode(agent.agent).unwrap())
    };
    assert_eq!(saved(&agent).as_deref(), Some("plan"));
    let refusal = refuse_modes(&agent.chat.accounts.default);
    let handle = agent.chat.handle(id);
    let choosing = choosing_mode(&agent.chat.host, id, "acceptEdits").unwrap();
    handle
        .try_command(Command::SetPermissionMode {
            mode: "acceptEdits".into(),
        })
        .map_err(String::from)
        .unwrap();
    drop(choosing);
    eventually("the provider refusing the mode", || {
        agent.chat.root.join("setting-refused").exists()
    });
    assert_eq!(saved(&agent).as_deref(), Some("plan"));
    std::fs::remove_file(refusal).unwrap();

    // Only the agent's own record is left of it, as an older daemon leaves it.
    let session = agent.chat.session(id);
    agent.chat.save_pane(session.clone());
    let conversation = session.launch.session_id.clone().unwrap();
    owed_modes::owe(&agent.chat.host, &conversation, None).unwrap();
    agent.chat.reboot();
    let opened = resume::reopen(&agent.chat.host, &session, resume::Basis::Prompt)
        .unwrap()
        .session
        .id;
    let handle = agent.chat.handle(opened);
    eventually("the mode being given", || {
        handle.permission_mode().as_deref() == Some("plan")
    });
    assert_eq!(agent.chat.prompts().len(), 1);
}

/// Nor is one saved before the process has it, wherever the mode is kept: a
/// daemon that ends in between leaves the next process the narrower one.
#[test]
fn a_wider_mode_is_saved_only_once_the_process_has_it() {
    if isolated("host::agent_execution::continuation::tests::a_wider_mode_is_saved_only_once_the_process_has_it").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|accounts, request| {
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
        // The conversation's own is kept only where its launch allows more.
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some("bypassPermissions".into());
    });
    agent.waiting_run();
    let chat = &agent.chat;
    let id = chat.chat.id;
    let conversation = chat.named(id);
    let saved = || {
        [
            agent.registry(|registry| registry.agent_chosen_mode(agent.agent).unwrap()),
            chat.wait().unwrap().kept.permission_mode,
            chat.mode_kept(&conversation),
        ]
    };
    let everywhere = |mode: &str| [(); 3].map(|()| Some(mode.to_owned()));
    chat.choose_mode_unadmitted("plan");
    assert_eq!(saved(), everywhere("plan"));

    let handle = chat.handle(id);
    let mode = "acceptEdits".to_owned();
    let choosing = choosing_mode(&chat.host, id, &mode).unwrap();
    assert_eq!(
        saved(),
        everywhere("plan"),
        "its process has yet to be told"
    );
    handle
        .try_command(Command::SetPermissionMode { mode: mode.clone() })
        .map_err(String::from)
        .unwrap();
    drop(choosing);
    mode_chosen(&chat.host, id, &handle, mode.clone());
    eventually("the mode counting", || saved() == everywhere(&mode));
    assert_eq!(handle.permission_mode(), Some(mode));
}

/// Codex takes a mode only for the turns that follow, and the one it is chosen
/// in can outlast any patience. A mode chosen after it ends the wait for it.
#[cfg(target_os = "linux")]
#[test]
fn a_mode_chosen_in_a_long_turn_counts_once_that_ends() {
    if isolated("host::agent_execution::continuation::tests::a_mode_chosen_in_a_long_turn_counts_once_that_ends").is_some() {
        return;
    }
    let mut chat = Limited::codex_launched(
        &["--ask-for-approval", "on-request", "--sandbox", "read-only"],
        r#"{"approvalPolicy":"on-request","sandbox":{"type":"readOnly"}}"#,
    );
    // It looks at the chat as well.
    chat.courier = None;
    let home = chat.accounts.default.resolved_home().unwrap();
    let answers = std::fs::read_to_string(home.join("fixture-turn.json")).unwrap();
    let mut works: serde_json::Value = serde_json::from_str(&answers).unwrap();
    works["running"] = serde_json::json!({"items": [], "seconds": 3600});
    std::fs::write(home.join("fixture-turn.json"), works.to_string()).unwrap();
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("the provider becoming ready", || handle.is_ready());
    chat.prompt(id, "Build it");
    eventually("the turn beginning", || {
        handle.turn_state().running && handle.permission_mode().is_some()
    });
    let conversation = chat.named(id);
    let confirmed = || chat.host.services().owed_modes().confirmed(&conversation);
    let waiting = || {
        std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(|task| Some(task.ok()?.path()))
            .filter(|task| {
                std::fs::read_to_string(task.join("comm"))
                    .is_ok_and(|name| name.trim() == "chat-mode")
            })
            .collect::<Vec<_>>()
    };
    eventually("nothing being given at the start", || waiting().is_empty());
    let choose = |mode: &str, patience| {
        let choosing = choosing_mode(&chat.host, id, mode).unwrap();
        handle
            .choose_mode(mode.into())
            .map_err(String::from)
            .unwrap();
        drop(choosing);
        eventually("the mode following the turn", || {
            handle.permission_modes() == (Some("readOnly".into()), Some(mode.into()))
        });
        mode_chosen_within(&chat.host, id, &handle, mode.into(), patience);
    };
    choose("workspaceWrite", MODE_ARRIVES);
    eventually("the choice being waited for", || waiting().len() == 1);
    let earlier = waiting();
    choose("yolo", Duration::ZERO);
    eventually("only the later choice being waited for", || {
        let waiting = waiting();
        waiting.len() == 1 && waiting != earlier
    });
    assert_eq!(confirmed(), None);
    chat.command(id, Command::Interrupt);
    eventually("the mode counting", || {
        confirmed().as_deref() == Some("yolo")
    });
    assert_eq!(handle.permission_modes(), (Some("yolo".into()), None));
    eventually("nothing being waited for", || waiting().is_empty());
}

/// The turn a mode is chosen in goes on while the provider takes it up. Nothing
/// begins another one there without it, whatever would.
#[test]
fn nothing_begins_a_turn_before_the_process_has_the_mode_chosen() {
    if isolated("host::agent_execution::continuation::tests::nothing_begins_a_turn_before_the_process_has_the_mode_chosen").is_some() {
        return;
    }
    let chat = Limited::worked();
    let id = chat.chat.id;
    let handle = chat.handle(id);
    chat.choose_mode(id, "acceptEdits");
    let _refusal = refuse_modes(&chat.accounts.default);
    chat.prompt(id, "HOLD_UNTIL_INTERRUPT");
    eventually("the turn beginning", || {
        chat.root.join("turn-open").exists() && handle.turn_state().running
    });
    let choosing = choosing_mode(&chat.host, id, "plan").unwrap();
    super::super::admit_chat_input(&chat.host, id, &handle)
        .map_err(String::from)
        .unwrap()
        .finish(false);
    // As Codex does during a turn.
    choosing.refused(&chat.host);
    let refused = |sent: Result<super::super::WorkAttempt, runtime::Rejection>| {
        sent.map(drop).map_err(String::from) == Err(not_in_plan())
    };
    assert!(refused(super::super::admit_chat_input(
        &chat.host, id, &handle
    )));
    super::super::admit_turn_input(&chat.host, id, &handle)
        .map_err(String::from)
        .unwrap()
        .finish(false);

    chat.command(id, Command::Interrupt);
    eventually("the turn ending", || handle.is_idle());
    let host = &chat.host;
    std::thread::scope(|scope| {
        for command in [
            Command::Prompt {
                text: "/goal ship it".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Steer,
            },
            Command::Slash {
                command: "/goal ship it".into(),
            },
            Command::Compact,
            Command::SendQueuedNow,
        ] {
            scope.spawn(move || {
                let asked = format!("{command:?}");
                let request = ClientRequest::ChatCommand {
                    chat_id: id,
                    command,
                };
                let error = process_request(host, WINDOW, request)
                    .map(drop)
                    .expect_err(&asked);
                assert!(
                    error.message.contains("Choose a permission mode"),
                    "{asked}: {error:?}"
                );
            });
        }
        // As the run of an agent, an automation or a schedule does.
        scope.spawn(|| {
            let submitted =
                super::super::submit_work(Some(host), id, &handle, || panic!("the run began"));
            assert_eq!(submitted.map_err(String::from), Err(not_in_plan()));
        });
    });
    assert!(super::super::begin_courier_work(host, id, &handle).is_none());
    assert_eq!(chat.prompts().len(), 2);

    // Its provider still refuses every mode, but this is the one it has.
    chat.command(
        id,
        Command::SetPermissionMode {
            mode: "acceptEdits".into(),
        },
    );
    super::super::admit_chat_input(host, id, &handle)
        .map_err(String::from)
        .unwrap()
        .finish(false);
}

/// Mail and runs wait for the mode, so one the provider refused is given again
/// until it takes it. The chat says what it waits for meanwhile.
#[test]
fn a_mode_refused_once_is_given_again_without_another_choice() {
    if isolated("host::agent_execution::continuation::tests::a_mode_refused_once_is_given_again_without_another_choice").is_some() {
        return;
    }
    let chat = Limited::worked();
    let id = chat.chat.id;
    let handle = chat.handle(id);
    let refusal = refuse_modes(&chat.accounts.default);
    let courier = chat.continuations();
    let look = || courier.continuations().keep_modes(&chat.host, now());
    // The turn it was in is an old one by the time the mode is chosen.
    look();
    chat.command(
        id,
        Command::SetPermissionMode {
            mode: "plan".into(),
        },
    );
    let soon = now() + 30_000;
    let next = look().expect("a look at the mode still to come");
    assert!(next <= soon, "{next} is after {soon}");
    let items = handle.snapshot(None).unwrap().items.len();
    let waits = "This chat's permission mode should be Plan, and isn't yet. Nothing new starts until it is. Choose a permission mode to go on.";
    let shown = || {
        let mut shown = handle.snapshot(None).unwrap();
        let approvals = chat.host.services().sandbox_approvals();
        approvals.apply_to_snapshot(id, &mut shown);
        shown
    };
    let says_so = || shown().error.is_some_and(|error| error.contains(waits));
    eventually("the chat saying which mode it waits for", says_so);
    assert_ne!(handle.permission_mode().as_deref(), Some("plan"));
    assert!(super::super::begin_courier_work(&chat.host, id, &handle).is_none());
    // However often it is told the mode, the chat says once that it refused.
    let said = shown();
    assert_eq!(said.items.len(), items);
    let error = said.error.unwrap();
    assert_eq!(error.matches("not now").count(), 1, "{error}");
    assert_eq!(error.matches(waits).count(), 1, "{error}");

    std::fs::remove_file(refusal).unwrap();
    eventually("the mode being given again", || {
        handle.permission_mode().as_deref() == Some("plan")
    });
    super::super::begin_courier_work(&chat.host, id, &handle)
        .unwrap()
        .finish(false);
    eventually("the chat no longer saying it", || !says_so());
    assert_eq!(chat.prompts().len(), 1);
}

/// Without a process, the chat has none that could take the mode.
#[test]
fn a_chat_whose_process_ended_no_longer_says_it_waits_for_a_mode() {
    if isolated("host::agent_execution::continuation::tests::a_chat_whose_process_ended_no_longer_says_it_waits_for_a_mode").is_some() {
        return;
    }
    let chat = Limited::worked();
    let id = chat.chat.id;
    let handle = chat.handle(id);
    refuse_modes(&chat.accounts.default);
    chat.command(
        id,
        Command::SetPermissionMode {
            mode: "plan".into(),
        },
    );
    let approvals = chat.host.services().sandbox_approvals();
    let courier = chat.continuations();
    let says_so = || {
        courier.continuations().keep_modes(&chat.host, now());
        approvals.modes_untaken() == [id]
    };
    eventually("the chat saying it waits for the mode", says_so);
    eventually("its process ending while idle", || {
        handle
            .try_retire_idle_provider(
                handle.resident_generation(),
                crate::daemon::owned_children::DetachedWork::Spare,
            )
            .unwrap()
    });
    eventually("the chat no longer saying it", || !says_so());
    let conversation = place(&chat.host, id).unwrap().name;
    let kept = chat.host.services().owed_modes().kept(&conversation);
    assert_eq!(kept.as_deref(), Some("plan"), "its next process gets it");
}

/// The computer restarts during a turn of a chat launched with full access, in
/// which the person had changed to Plan. Its next process starts with full
/// access again, and takes neither the request to check and continue nor
/// scheduled work until it has the mode, whoever opens the chat.
fn a_chat_cut_off_by_a_reboot_starts_nothing_before_its_mode(basis: resume::Basis<'_>) {
    let mut chat = Limited::worked_as(&["--permission-mode", "bypassPermissions"]);
    let id = chat.chat.id;
    let handle = chat.handle(id);
    assert_eq!(
        handle.permission_mode().as_deref(),
        Some("bypassPermissions")
    );
    chat.choose_mode(id, "plan");
    chat.prompt(id, "HOLD_UNTIL_INTERRUPT");
    eventually("the turn beginning", || {
        chat.root.join("turn-open").exists()
    });
    let session = chat.session(id);
    let conversation = session.launch.session_id.clone().unwrap();
    let saved = with_registry(&chat.host, |registry| registry.owed_modes()).unwrap();
    assert_eq!(
        saved.get(&conversation).map(String::as_str),
        Some("plan"),
        "saved before the computer went down"
    );
    chat.save_pane(session.clone());
    let refusal = refuse_modes(&chat.accounts.default);
    drop(handle);
    chat.reboot();

    let opened = resume::reopen(&chat.host, &session, basis)
        .unwrap()
        .session
        .id;
    let handle = chat.handle(opened);
    eventually("the provider becoming ready", || handle.is_ready());
    chat.attach(opened);
    assert_eq!(
        handle.permission_mode().as_deref(),
        Some("bypassPermissions"),
        "it starts as it was launched"
    );
    let check = || {
        let request = ClientRequest::ChatCommand {
            chat_id: opened,
            command: Command::Prompt {
                text: chat::CHECK_AND_CONTINUE.into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            },
        };
        process_request(&chat.host, WINDOW, request).map(drop)
    };
    // As the scheduler hands over what is due. This provider has no `cagents`
    // to schedule with, so it takes the work as a plain prompt.
    let scheduled = || {
        super::super::submit_work(Some(&chat.host), opened, &handle, || {
            handle.try_command(Command::Prompt {
                text: "SCHEDULED_WORK".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            })
        })
    };
    let refused = check().unwrap_err();
    assert!(refused.message.contains(&not_in_plan()), "{refused:?}");
    assert_eq!(scheduled().map_err(String::from), Err(not_in_plan()));
    assert!(super::super::begin_courier_work(&chat.host, opened, &handle).is_none());
    assert_eq!(chat.prompts().len(), 2, "{:?}", chat.prompts());

    std::fs::remove_file(refusal).unwrap();
    eventually("the request being taken", || check().is_ok());
    eventually("the request arriving", || chat.prompts().len() == 3);
    let prompts = chat.prompts();
    assert!(prompts[2].contains(chat::CHECK_AND_CONTINUE), "{prompts:?}");
    assert_eq!(handle.permission_mode().as_deref(), Some("plan"));
    eventually("that turn ending", || handle.takes_courier());
    scheduled().map_err(String::from).unwrap();
    eventually("the scheduled work arriving", || chat.prompts().len() == 4);
    assert_eq!(handle.permission_mode().as_deref(), Some("plan"));
}

#[test]
fn a_chat_the_person_opens_after_a_reboot_checks_and_continues_in_its_mode() {
    if isolated("host::agent_execution::continuation::tests::a_chat_the_person_opens_after_a_reboot_checks_and_continues_in_its_mode").is_some() {
        return;
    }
    a_chat_cut_off_by_a_reboot_starts_nothing_before_its_mode(resume::Basis::Prompt);
}

#[test]
fn a_chat_cagents_opens_after_a_reboot_runs_scheduled_work_in_its_mode() {
    if isolated("host::agent_execution::continuation::tests::a_chat_cagents_opens_after_a_reboot_runs_scheduled_work_in_its_mode").is_some() {
        return;
    }
    a_chat_cut_off_by_a_reboot_starts_nothing_before_its_mode(resume::Basis::Boot);
}

impl Limited {
    /// Its process as a daemon finds it that didn't open it, and which was
    /// told nothing of its mode by the one that did.
    fn found_after_an_update(&mut self) -> TerminalId {
        self.courier = None;
        let id = self.chat.id;
        owed_modes::owe(&self.host, &self.named(id), None).unwrap();
        self.host.lock().unwrap().chats[&id].set_start_mode(StartMode::Unknown);
        id
    }

    fn named(&self, chat: TerminalId) -> String {
        place(&self.host, chat).unwrap().name
    }

    /// The mode saved for the next process of `conversation`, whoever named it.
    fn mode_kept(&self, conversation: &str) -> Option<String> {
        let mut saved = with_registry(&self.host, |registry| registry.owed_modes()).unwrap();
        saved
            .remove(conversation)
            .or_else(|| saved.remove(&format!("{}{conversation}", owed_modes::RECORDED)))
    }

    /// The process gets `mode` without this daemon having been told of it.
    fn takes_mode_unseen(&self, mode: &str) {
        let handle = self.handle(self.chat.id);
        handle
            .command(Command::SetPermissionMode { mode: mode.into() })
            .unwrap();
        eventually("the mode changing", || {
            handle.permission_mode().as_deref() == Some(mode)
        });
    }
}

const FULL_ACCESS: [&str; 2] = ["--permission-mode", "bypassPermissions"];

/// The version before this one kept nothing of the mode, and its process goes
/// on through the update.
#[test]
fn a_mode_chosen_before_an_update_is_kept_after_it() {
    if isolated("host::agent_execution::continuation::tests::a_mode_chosen_before_an_update_is_kept_after_it").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&FULL_ACCESS);
    chat.choose_mode(chat.chat.id, "plan");
    let id = chat.found_after_an_update();
    let conversation = chat.named(id);
    chat.courier = Some(Courier::start(&chat.host).unwrap());
    eventually("the mode being kept", || {
        chat.scan();
        chat.mode_kept(&conversation).is_some()
    });
    assert_eq!(chat.mode_kept(&conversation).as_deref(), Some("plan"));
    let modes = chat.host.services().owed_modes();
    assert_eq!(modes.get(&conversation), None, "its process has it");

    // A wider one is chosen as ever, and not found again.
    chat.choose_mode(id, "bypassPermissions");
    eventually("nothing being kept", || {
        chat.scan();
        chat.mode_kept(&conversation).is_none()
    });
}

/// Where the launch names no mode, the provider's settings decide, which can
/// allow anything. A mode that acts unasked says nothing of a choice.
#[test]
fn a_mode_found_where_the_launch_names_none_is_kept_if_it_asks() {
    if isolated("host::agent_execution::continuation::tests::a_mode_found_where_the_launch_names_none_is_kept_if_it_asks").is_some() {
        return;
    }
    let mut chat = Limited::worked();
    chat.choose_mode(chat.chat.id, "acceptEdits");
    let id = chat.found_after_an_update();
    let conversation = chat.named(id);
    Continuations::default().keep_modes(&chat.host, now());
    assert_eq!(chat.mode_kept(&conversation), None);

    chat.takes_mode_unseen("plan");
    // Nothing is noted while the one chosen before is still being followed.
    eventually("the mode being kept", || {
        Continuations::default().keep_modes(&chat.host, now());
        chat.mode_kept(&conversation).is_some()
    });
    assert_eq!(chat.mode_kept(&conversation).as_deref(), Some("plan"));
}

/// Its next process starts as launched, also where mail opens that before
/// anything looked at the one that was put away.
#[test]
fn the_mode_of_a_chat_put_away_before_an_update_is_kept() {
    if isolated("host::agent_execution::continuation::tests::the_mode_of_a_chat_put_away_before_an_update_is_kept").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&FULL_ACCESS);
    chat.choose_mode(chat.chat.id, "plan");
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("its process being put away", || {
        handle
            .try_retire_idle_provider(
                handle.resident_generation(),
                crate::daemon::owned_children::DetachedWork::Spare,
            )
            .unwrap()
    });
    eventually("its process ending", || handle.provider_parked());
    chat.found_after_an_update();
    let conversation = chat.named(id);
    let modes = chat.host.services().owed_modes();
    let ended = chat.session(id);
    let next = chat::Session {
        id: TerminalId::new(),
        ..ended.clone()
    };
    goes_on_as(&chat.host, &ended, &next);
    assert_eq!(chat.mode_kept(&conversation).as_deref(), Some("plan"));
    opens(&chat.host, &next, None);
    assert_eq!(modes.get(&conversation).as_deref(), Some("plan"));

    // The courier finds it as well, for a computer that goes down first.
    chat.found_after_an_update();
    assert_eq!(chat.mode_kept(&conversation), None);
    Continuations::default().keep_modes(&chat.host, now());
    assert_eq!(chat.mode_kept(&conversation).as_deref(), Some("plan"));
}

/// Nothing narrower can be found there, so its process isn't asked again.
#[test]
fn a_chat_launched_in_the_narrowest_mode_is_not_looked_at_for_another() {
    if isolated("host::agent_execution::continuation::tests::a_chat_launched_in_the_narrowest_mode_is_not_looked_at_for_another").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&["--permission-mode", "plan"]);
    let id = chat.found_after_an_update();
    assert_eq!(Continuations::default().find_modes(&chat.host, now()), None);
    assert_eq!(chat.mode_kept(&chat.named(id)), None);
}

/// The provider takes the mode only once its turn ends, or a little later.
#[test]
fn a_mode_still_on_its_way_at_an_update_is_kept_once_it_arrives() {
    if isolated("host::agent_execution::continuation::tests::a_mode_still_on_its_way_at_an_update_is_kept_once_it_arrives").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&FULL_ACCESS);
    let id = chat.found_after_an_update();
    let conversation = chat.named(id);
    let continuations = Continuations::default();
    let begun = now();
    let next = continuations.keep_modes(&chat.host, begun);
    assert_eq!(next, Some(after(begun, MODES)));
    assert_eq!(chat.mode_kept(&conversation), None);
    chat.takes_mode_unseen("plan");
    // Not at every step in between.
    continuations.keep_modes(&chat.host, begun + 1);
    assert_eq!(chat.mode_kept(&conversation), None);
    continuations.keep_modes(&chat.host, after(begun, MODES));
    assert_eq!(chat.mode_kept(&conversation).as_deref(), Some("plan"));

    // Long after, only another turn can bring one.
    chat.takes_mode_unseen("bypassPermissions");
    chat.found_after_an_update();
    let continuations = Continuations::default();
    continuations.keep_modes(&chat.host, begun);
    let late = after(begun, MODE_ARRIVES);
    assert_eq!(continuations.keep_modes(&chat.host, late), None);
    chat.takes_mode_unseen("plan");
    continuations.keep_modes(&chat.host, after(late, MODES));
    assert_eq!(chat.mode_kept(&conversation), None);
    chat.prompt(id, "HOLD_UNTIL_INTERRUPT");
    eventually("the turn beginning", || {
        chat.root.join("turn-open").exists()
    });
    continuations.keep_modes(&chat.host, after(late, MODES));
    assert_eq!(chat.mode_kept(&conversation).as_deref(), Some("plan"));
}

/// Its process ends with this daemon, and the next one opens it again.
#[test]
fn a_mode_changed_just_before_an_update_is_kept() {
    if isolated(
        "host::agent_execution::continuation::tests::a_mode_changed_just_before_an_update_is_kept",
    )
    .is_some()
    {
        return;
    }
    let mut chat = Limited::worked_as(&FULL_ACCESS);
    chat.courier = None;
    let id = chat.chat.id;
    let conversation = chat.named(id);
    chat.choose_mode(id, "plan");
    eventually("the chosen mode being kept", || {
        last_look(&chat.host, id);
        chat.mode_kept(&conversation).as_deref() == Some("plan")
    });
    chat.takes_mode_unseen("acceptEdits");
    assert_eq!(chat.mode_kept(&conversation).as_deref(), Some("plan"));
    let gone = parting::let_go(&chat.host);
    assert!(matches!(gone, crate::supervisor::LetGo::Done(..)));
    assert_eq!(
        chat.mode_kept(&conversation).as_deref(),
        Some("acceptEdits")
    );
}

/// Its provider can start in another mode than its launch names, which nobody
/// chose.
#[test]
fn a_mode_nobody_chose_in_a_process_this_daemon_opened_is_not_kept() {
    if isolated("host::agent_execution::continuation::tests::a_mode_nobody_chose_in_a_process_this_daemon_opened_is_not_kept").is_some() {
        return;
    }
    let mut chat = Limited::launched(&FULL_ACCESS, "0", |accounts, root| {
        accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
        std::fs::write(root.join("starts-in-mode"), "plan").unwrap();
    });
    chat.courier = None;
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("the provider becoming ready in another mode", || {
        handle.is_ready() && handle.permission_mode().as_deref() == Some("plan")
    });
    let next = Continuations::default().keep_modes(&chat.host, now());
    assert_eq!(next, None);

    chat.prompt(id, "Hello");
    eventually("the turn ending", || {
        handle.finished_at().is_some() && handle.is_idle()
    });
    last_look(&chat.host, id);
    assert_eq!(chat.mode_kept(&chat.named(id)), None);
}

/// Its agent plans, and the computer goes down in the middle of the turn.
#[test]
fn a_mode_a_chat_went_to_by_itself_is_there_after_a_kill() {
    if isolated("host::agent_execution::continuation::tests::a_mode_a_chat_went_to_by_itself_is_there_after_a_kill").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&FULL_ACCESS);
    chat.courier = None;
    let id = chat.chat.id;
    let conversation = chat.named(id);
    let continuations = Continuations::default();
    let begun = now();
    assert_eq!(continuations.keep_modes(&chat.host, begun), None);
    chat.prompt(id, "HOLD_UNTIL_INTERRUPT");
    eventually("the turn beginning", || {
        chat.root.join("turn-open").exists()
    });
    let later = after(begun, MODES);
    assert_eq!(continuations.keep_modes(&chat.host, begun), Some(later));
    chat.takes_mode_unseen("plan");
    assert_eq!(chat.mode_kept(&conversation), None);
    continuations.keep_modes(&chat.host, later);
    // Whatever ends the daemon leaves that.
    assert_eq!(chat.mode_kept(&conversation).as_deref(), Some("plan"));

    let session = chat.session(id);
    chat.save_pane(session.clone());
    chat.reboot_into("the-second-boot");
    let opened = resume::reopen(&chat.host, &session, resume::Basis::Prompt).unwrap();
    assert_eq!(chat.goes_on_in(opened.session.id), "plan");
}

/// The person approves the plan, and the chat goes on as it was launched.
#[test]
fn a_mode_a_chat_went_to_by_itself_is_not_left_behind() {
    if isolated("host::agent_execution::continuation::tests::a_mode_a_chat_went_to_by_itself_is_not_left_behind").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&FULL_ACCESS);
    let id = chat.chat.id;
    let conversation = chat.named(id);
    let handle = chat.handle(id);
    // What it started in was seen before that.
    chat.scan();
    for (mode, kept) in [("plan", Some("plan")), ("bypassPermissions", None)] {
        chat.takes_mode_unseen(mode);
        let before = handle.finished_at();
        chat.prompt(id, "Hello");
        eventually("the turn ending", || {
            handle.finished_at() > before && handle.is_idle()
        });
        // The turn alone has it looked at.
        eventually("what is kept following it", || {
            chat.mode_kept(&conversation).as_deref() == kept
        });
    }

    let session = chat.session(id);
    chat.save_pane(session.clone());
    chat.reboot_into("the-second-boot");
    let opened = resume::reopen(&chat.host, &session, resume::Basis::Prompt).unwrap();
    assert_eq!(chat.goes_on_in(opened.session.id), "bypassPermissions");
}

/// The daemon ends before it hears that the agent plans. The next one finds the
/// chat's process, which has less than what was saved before that.
#[test]
fn a_chat_that_went_to_plan_just_before_a_kill_goes_on_in_it() {
    if isolated("host::agent_execution::continuation::tests::a_chat_that_went_to_plan_just_before_a_kill_goes_on_in_it").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&FULL_ACCESS);
    chat.courier = None;
    let id = chat.chat.id;
    let conversation = chat.named(id);
    let modes = chat.host.services().owed_modes();
    chat.takes_mode_unseen("plan");
    let next_daemon = || {
        owed_modes::owe(&chat.host, &conversation, Some("acceptEdits")).unwrap();
        with_registry(&chat.host, |registry| {
            modes.start_again(registry);
            Ok(())
        })
        .unwrap();
        chat.host.lock().unwrap().chats[&id].set_start_mode(StartMode::Unknown);
    };
    next_daemon();
    Continuations::default().keep_modes(&chat.host, now());
    // At once, since the same step can move the chat.
    assert_eq!(modes.get(&conversation), None);
    assert_eq!(chat.handle(id).permission_mode().as_deref(), Some("plan"));
    assert_eq!(modes.kept(&conversation).as_deref(), Some("plan"));

    // Also where the chat is closed before anything else looked.
    next_daemon();
    last_look(&chat.host, id);
    assert_eq!(chat.mode_kept(&conversation).as_deref(), Some("plan"));
}

/// What is kept can be from before the chat went on to the mode it had at the
/// update, or a choice that was still on its way to its process.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_chat_that_an_update_ended_opens_in_the_narrower_of_two_modes() {
    if isolated("host::agent_execution::continuation::tests::a_chat_that_an_update_ended_opens_in_the_narrower_of_two_modes").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&FULL_ACCESS);
    chat.courier = None;
    let id = chat.chat.id;
    let conversation = chat.named(id);
    let unnamed = id.to_string();
    for (name, kept, had) in [
        (&conversation, "acceptEdits", "plan"),
        (&unnamed, "acceptEdits", "plan"),
        (&conversation, "plan", "acceptEdits"),
        (&conversation, "plan", "bypassPermissions"),
    ] {
        owed_modes::owe(&chat.host, &conversation, None).unwrap();
        owed_modes::owe(&chat.host, name, Some(kept)).unwrap();
        let ended = crate::update::EndedMode {
            chat: id,
            provider: Provider::Claude,
            conversation: Some(conversation.clone()),
            mode: had.into(),
            as_launched: FULL_ACCESS.contains(&had),
            known_until: None,
        };
        owe_modes_had(&chat.host, &[ended]).unwrap();
        let saved = chat.mode_kept(&conversation);
        assert_eq!(saved.as_deref(), Some("plan"), "{kept} kept, {had} had");
        assert_eq!(chat.mode_kept(&unnamed), None);
    }
}

/// The first message can be `/plan`. The chat then plans before anything looked
/// at what its process started in.
#[test]
fn a_plan_begun_with_the_first_message_is_kept() {
    if isolated(
        "host::agent_execution::continuation::tests::a_plan_begun_with_the_first_message_is_kept",
    )
    .is_some()
    {
        return;
    }
    let mut chat = Limited::worked_as(&FULL_ACCESS);
    chat.courier = None;
    let id = chat.chat.id;
    chat.host.lock().unwrap().chats[&id].set_start_mode(StartMode::Unseen);
    chat.takes_mode_unseen("plan");
    last_look(&chat.host, id);
    assert_eq!(chat.mode_kept(&chat.named(id)).as_deref(), Some("plan"));
}

/// Nothing looked at the chat since its agent went to another mode by itself,
/// and what the person chooses then allows more than that. The launch allows
/// more still.
#[test]
fn a_mode_chosen_after_the_agent_changed_it_is_there_when_the_chat_is_opened_again() {
    if isolated("host::agent_execution::continuation::tests::a_mode_chosen_after_the_agent_changed_it_is_there_when_the_chat_is_opened_again").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&FULL_ACCESS);
    chat.courier = None;
    let id = chat.chat.id;
    let conversation = chat.named(id);
    chat.takes_mode_unseen("plan");
    assert_eq!(chat.mode_kept(&conversation), None);
    chat.choose_mode(id, "acceptEdits");
    eventually("the choice being kept", || {
        chat.mode_kept(&conversation).as_deref() == Some("acceptEdits")
    });

    let session = chat.session(id);
    chat.save_pane(session.clone());
    chat.reboot_into("the-second-boot");
    let opened = resume::reopen(&chat.host, &session, resume::Basis::Prompt).unwrap();
    assert_eq!(chat.goes_on_in(opened.session.id), "acceptEdits");
}

impl Limited {
    /// Ends the daemon and opens the conversation again in the next one, which
    /// has kept no mode of it. Its last message was sent in `mode`, as Claude
    /// recorded it. Returns the mode it goes on in.
    fn opened_after(&mut self, session: &chat::Session, boot: &str, mode: &str) -> String {
        self.left_in(session, boot, mode);
        let opened = resume::reopen(&self.host, session, resume::Basis::Boot).unwrap();
        self.goes_on_in(opened.session.id)
    }

    /// The mode `opened` has once it takes a message.
    fn goes_on_in(&self, opened: TerminalId) -> String {
        let handle = self.handle(opened);
        eventually("it having the mode it is to have", || {
            self.scan();
            handle.takes_courier() && !awaits_mode(&self.host, opened)
        });
        handle.permission_mode().unwrap()
    }

    /// As [`Self::opened_after`], without opening it.
    fn left_in(&mut self, session: &chat::Session, boot: &str, mode: &str) {
        let conversation = session.launch.session_id.clone().unwrap();
        self.reboot_into(boot);
        owed_modes::owe(&self.host, &conversation, None).unwrap();
        self.records(session, mode);
    }

    /// Claude has recorded that the last message was sent in `mode`.
    fn records(&self, session: &chat::Session, mode: &str) {
        let conversation = session.launch.session_id.as_ref().unwrap();
        let sent = serde_json::json!({
            "type": "user", "sessionId": conversation, "permissionMode": mode,
            "timestamp": "2026-11-01T00:00:00.000Z", "uuid": uuid::Uuid::new_v4().to_string(),
            "message": {"role": "user", "content": "Hello"},
        });
        let history = self.history(&self.accounts.default);
        std::fs::write(history, format!("{sent}\n{TOOL_RAN}")).unwrap();
    }

    /// Ends the daemon as the last version that kept no mode does.
    fn updated(&mut self, session: &chat::Session) {
        self.save_pane(session.clone());
        self.reboot();
        with_registry(&self.host, |registry| {
            registry.begin_as_earlier_mode(session.id);
            Ok(())
        })
        .unwrap();
    }

    fn is_from_before(&self, session: &chat::Session) -> bool {
        with_registry(&self.host, |registry| registry.has_earlier_mode(session.id)).unwrap()
    }
}

#[cfg(target_os = "linux")]
impl Limited {
    /// What an update notes of the chat before it kills the daemon.
    fn noted(&self, at_work: bool) -> crate::update::Hosted {
        let id = self.chat.id;
        let snapshot = self.handle(id).snapshot(None).unwrap();
        let mut hosted = crate::update::Hosted::default();
        hosted.note(
            at_work.then(|| "Limited".into()),
            &self.session(id),
            &snapshot,
        );
        hosted
    }

    /// An update kills the daemon, and the chat's provider ends with it; see
    /// [`replaced`].
    fn replaced_at_once(&mut self, noted: &crate::update::Hosted) {
        self.save_pane(self.session(self.chat.id));
        self.host = replaced(&self.host, &self.root, self.courier.take(), noted);
    }

    /// Opens the conversation of `session` again. Its last message was sent in
    /// the mode `sent`, as Claude recorded it. Returns the mode it goes on in.
    fn opened_again(&mut self, session: &chat::Session, sent: &str) -> String {
        self.records(session, sent);
        self.courier = Some(Courier::start(&self.host).unwrap());
        self.scan();
        assert!(self.running().is_empty(), "nothing opens a chat at rest");
        assert_eq!(self.prompts().len(), 1, "nothing is sent to a chat at rest");
        let told = goes_on_with(&self.host, session).mode;
        let opened = resume::reopen(&self.host, session, resume::Basis::Boot).unwrap();
        let goes_on_in = self.goes_on_in(opened.session.id);
        // Whoever only reads it may not be told, but never another one.
        assert!(
            told.as_ref().is_none_or(|told| *told == goes_on_in),
            "{told:?} instead of {goes_on_in}"
        );
        goes_on_in
    }
}

/// An update kills the daemon `host`, as version 0.2.19 was. The next one is
/// given what was `noted`. Nothing looks for work there until a courier starts.
#[cfg(target_os = "linux")]
fn replaced(
    host: &SharedHost,
    root: &Path,
    courier: Option<Courier>,
    noted: &crate::update::Hosted,
) -> SharedHost {
    use crate::host::model::Registry;
    let note = root.join("hosted.json");
    std::fs::write(&note, serde_json::to_vec(noted).unwrap()).unwrap();

    // A killed daemon writes nothing more to its store, unlike this one.
    let store = root.join("registry.sqlite3");
    let left = root.join("left.sqlite3");
    rusqlite::Connection::open(&store)
        .unwrap()
        .execute("VACUUM INTO ?1", [left.to_str().unwrap()])
        .unwrap();
    drop(courier);
    crate::host::finish_chat_shutdown(host).unwrap();
    for file in ["registry.sqlite3-wal", "registry.sqlite3-shm"] {
        let _ = std::fs::remove_file(root.join(file));
    }
    std::fs::rename(&left, &store).unwrap();
    Registry::downgrade_at(&store, 65).unwrap();

    let (next, ..) = fixture_served("execution-fixture", "a-later-boot".into());
    crate::host::update_recovery::continue_ended(&next, &note).unwrap();
    Registry::at(&store)
        .unwrap()
        .interrupt_unproven_agent_runs(now())
        .unwrap();
    next.lock().unwrap().register_client(WINDOW);
    next
}

/// The update notes the mode each chat had, also at rest.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_at_rest_that_an_update_ended_keeps_the_mode_it_had() {
    if isolated("host::agent_execution::continuation::tests::a_chat_at_rest_that_an_update_ended_keeps_the_mode_it_had").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&FULL_ACCESS);
    chat.choose_mode(chat.chat.id, "plan");
    let session = chat.session(chat.chat.id);
    let conversation = chat.named(chat.chat.id);
    chat.replaced_at_once(&chat.noted(false));

    let modes = chat.host.services().owed_modes();
    assert_eq!(modes.get(&conversation).as_deref(), Some("plan"));
    assert_eq!(chat.mode_kept(&conversation).as_deref(), Some("plan"));
    assert!(!chat.is_from_before(&session));
    assert_eq!(chat.opened_again(&session, "bypassPermissions"), "plan");
    let mail = chat.mail();
    chat.assert_given(&mail);
}

/// Also one that allows more than the launch.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_at_rest_that_an_update_ended_keeps_a_wider_mode_it_was_given() {
    if isolated("host::agent_execution::continuation::tests::a_chat_at_rest_that_an_update_ended_keeps_a_wider_mode_it_was_given").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&["--permission-mode", "plan"]);
    chat.choose_mode(chat.chat.id, "acceptEdits");
    let session = chat.session(chat.chat.id);
    let conversation = chat.named(chat.chat.id);
    chat.replaced_at_once(&chat.noted(false));

    assert_eq!(
        chat.mode_kept(&conversation).as_deref(),
        Some("acceptEdits")
    );
    assert_eq!(chat.opened_again(&session, "plan"), "acceptEdits");
    let mail = chat.mail();
    chat.assert_given(&mail);
}

/// It opens in that one by itself. An older one that its provider's record
/// names doesn't count.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_that_an_update_ended_in_the_mode_it_was_launched_in_opens_in_that() {
    if isolated("host::agent_execution::continuation::tests::a_chat_that_an_update_ended_in_the_mode_it_was_launched_in_opens_in_that").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&["--permission-mode", "acceptEdits"]);
    let session = chat.session(chat.chat.id);
    let conversation = chat.named(chat.chat.id);
    chat.replaced_at_once(&chat.noted(false));

    assert_eq!(chat.mode_kept(&conversation), None);
    assert!(!chat.is_from_before(&session));
    assert_eq!(chat.opened_again(&session, "plan"), "acceptEdits");
}

/// Its run goes on by itself once a courier looks, and has the mode before it
/// is sent anything. Without the note of its chat, as after an update that
/// stopped the run itself, that is the one saved for the agent.
#[cfg(target_os = "linux")]
fn an_agent_at_work_that_an_update_ended_goes_on_in_the_mode_it_had(
    launched: &str,
    chosen: &str,
    change: impl FnOnce(&mut crate::update::Hosted),
    owed: Option<&str>,
) {
    let mut agent = LimitedAgent::new(|_, request| {
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some(launched.into());
    });
    let accounts = &agent.chat.accounts;
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    agent.chat.choose_mode_unadmitted(chosen);
    let run = agent.at_work();
    agent.name_conversation();
    let conversation = agent.chat.named(agent.chat.chat.id);
    let mut noted = agent.chat.noted(true);
    change(&mut noted);
    agent.chat.replaced_at_once(&noted);

    let modes = agent.chat.host.services().owed_modes();
    assert_eq!(modes.get(&conversation).as_deref(), owed);
    agent.chat.courier = Some(Courier::start(&agent.chat.host).unwrap());
    let ended = run_ended(&agent.chat.host, run);
    assert_eq!(ended.state, RunState::Succeeded, "{ended:?}");
    assert_eq!(agent.chat.prompts().len(), 3);
    let opened = session(&agent.chat.host, agent.agent);
    assert_eq!(agent.chat.goes_on_in(opened), chosen);
}

#[cfg(target_os = "linux")]
#[test]
fn an_agent_at_work_that_an_update_ended_keeps_the_mode_noted_of_its_chat() {
    if isolated("host::agent_execution::continuation::tests::an_agent_at_work_that_an_update_ended_keeps_the_mode_noted_of_its_chat").is_some() {
        return;
    }
    an_agent_at_work_that_an_update_ended_goes_on_in_the_mode_it_had(
        "acceptEdits",
        "plan",
        |_| (),
        Some("plan"),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn an_agent_whose_run_goes_on_after_an_update_keeps_the_mode_saved_for_it() {
    if isolated("host::agent_execution::continuation::tests::an_agent_whose_run_goes_on_after_an_update_keeps_the_mode_saved_for_it").is_some() {
        return;
    }
    an_agent_at_work_that_an_update_ended_goes_on_in_the_mode_it_had(
        "acceptEdits",
        "plan",
        |noted| noted.modes.clear(),
        None,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn an_agent_whose_run_goes_on_after_an_update_keeps_a_wider_mode_saved_for_it() {
    if isolated("host::agent_execution::continuation::tests::an_agent_whose_run_goes_on_after_an_update_keeps_a_wider_mode_saved_for_it").is_some() {
        return;
    }
    an_agent_at_work_that_an_update_ended_goes_on_in_the_mode_it_had(
        "plan",
        "acceptEdits",
        |noted| noted.modes.clear(),
        None,
    );
}

/// Its provider's own record tells which mode a chat had under a version that
/// kept none. What an agent sends there goes at once, in that mode. The record
/// isn't asked again, whatever it says by then.
#[test]
fn a_chat_from_before_an_update_goes_on_in_the_narrower_mode_of_its_record() {
    if isolated("host::agent_execution::continuation::tests::a_chat_from_before_an_update_goes_on_in_the_narrower_mode_of_its_record").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&FULL_ACCESS);
    let session = chat.session(chat.chat.id);
    let conversation = session.launch.session_id.clone().unwrap();
    chat.updated(&session);

    let mode = chat.opened_after(&session, "after-the-update", "plan");
    assert_eq!(mode, "plan");
    assert_eq!(chat.mode_kept(&conversation).as_deref(), Some("plan"));
    assert!(!chat.is_from_before(&session));
    let mail = chat.mail();
    chat.assert_given(&mail);

    let mode = chat.opened_after(&session, "yet-another-boot", "acceptEdits");
    assert_eq!(mode, "bypassPermissions");
}

/// A record that proves nothing narrower holds nothing up.
#[test]
fn a_chat_from_before_an_update_goes_on_as_launched_where_its_record_names_nothing_less() {
    if isolated("host::agent_execution::continuation::tests::a_chat_from_before_an_update_goes_on_as_launched_where_its_record_names_nothing_less").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&["--permission-mode", "acceptEdits"]);
    let session = chat.session(chat.chat.id);
    let conversation = session.launch.session_id.clone().unwrap();
    chat.updated(&session);

    let mode = chat.opened_after(&session, "after-the-update", "bypassPermissions");
    assert_eq!(mode, "acceptEdits");
    assert_eq!(chat.mode_kept(&conversation), None);
    assert!(!chat.is_from_before(&session));
    let mail = chat.mail();
    chat.assert_given(&mail);
}

/// A launch that names no mode leaves it to the account, whose settings can
/// allow more than the record says.
#[test]
fn a_chat_from_before_an_update_goes_on_in_less_than_its_account_starts_chats_in() {
    if isolated("host::agent_execution::continuation::tests::a_chat_from_before_an_update_goes_on_in_less_than_its_account_starts_chats_in").is_some() {
        return;
    }
    let settings = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".claude/settings.json");
    let chosen = r#"{"permissions": {"defaultMode": "bypassPermissions"}}"#;
    std::fs::write(settings, chosen).unwrap();
    let mut chat = Limited::worked_as(&[]);
    let handle = chat.handle(chat.chat.id);
    assert_eq!(
        handle.permission_mode().as_deref(),
        Some("bypassPermissions")
    );
    let session = chat.session(chat.chat.id);
    chat.updated(&session);
    let mode = chat.opened_after(&session, "after-the-update", "acceptEdits");
    assert_eq!(mode, "acceptEdits");
}

/// Claude's record has a name for asking before edits that Claude doesn't take.
#[test]
fn a_chat_from_before_an_update_goes_back_to_asking_before_edits() {
    if isolated("host::agent_execution::continuation::tests::a_chat_from_before_an_update_goes_back_to_asking_before_edits").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&FULL_ACCESS);
    let session = chat.session(chat.chat.id);
    chat.updated(&session);
    let mode = chat.opened_after(&session, "after-the-update", "default");
    assert_eq!(mode, "manual");
    let mail = chat.mail();
    chat.assert_given(&mail);
}

/// Nobody is known to have chosen what only the record names. So where Claude
/// doesn't take it, nothing waits, and the chat asks nothing of the person.
#[test]
fn a_mode_only_the_record_names_holds_nothing_where_it_is_refused() {
    if isolated("host::agent_execution::continuation::tests::a_mode_only_the_record_names_holds_nothing_where_it_is_refused").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&FULL_ACCESS);
    let session = chat.session(chat.chat.id);
    let conversation = session.launch.session_id.clone().unwrap();
    chat.updated(&session);
    let _refusal = refuse_modes(&chat.accounts.default);
    let mode = chat.opened_after(&session, "after-the-update", "plan");
    assert!(chat.root.join("setting-refused").exists());
    assert_eq!(mode, "bypassPermissions");
    let mail = chat.mail();
    chat.assert_given(&mail);
    assert_eq!(chat.mode_kept(&conversation), None);
    let approvals = chat.host.services().sandbox_approvals();
    assert!(approvals.modes_untaken().is_empty());
}

/// Whoever sends the message that opens it again, it goes on in the mode it
/// had.
#[test]
fn an_agent_from_before_an_update_reopened_by_a_message_has_the_mode_of_its_record() {
    if isolated("host::agent_execution::continuation::tests::an_agent_from_before_an_update_reopened_by_a_message_has_the_mode_of_its_record").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, request| {
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some("acceptEdits".into());
    });
    let accounts = &agent.chat.accounts;
    accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    let session = agent.chat.session(agent.chat.chat.id);
    agent.chat.updated(&session);
    with_registry(&agent.chat.host, |registry| {
        registry.choose_agent_mode(agent.agent, None)
    })
    .unwrap();
    agent.chat.left_in(&session, "after-the-update", "default");
    assert!(agent.chat.running().is_empty(), "nothing has opened it");

    let message = Outgoing {
        to: To::Session(agent.agent.to_string()),
        body: "from another session".into(),
        wait_ms: None,
    };
    mailbox::hand(&agent.chat.host, &Authority::default(), message).unwrap();
    eventually("the message being given", || {
        agent.chat.scan();
        agent.chat.prompts().len() == 2
    });
    let opened = agent
        .chat
        .handle(self::session(&agent.chat.host, agent.agent));
    assert_eq!(opened.permission_mode().as_deref(), Some("manual"));
    assert!(!agent.chat.is_from_before(&session));

    // It isn't saved as the agent's own, which the next process would have to
    // take before anything goes on there.
    let host = &agent.chat.host;
    keep_agent_mode(host, self::session(host, agent.agent), &opened);
    let saved = agent.registry(|registry| registry.agent_chosen_mode(agent.agent).unwrap());
    assert_eq!(saved, None);
    let conversation = session.launch.session_id.clone().unwrap();
    assert!(host.services().owed_modes().is_recorded(&conversation));
}

/// A process can leave a mode unanswered for as long as a message can wait.
/// The message is kept back for the one the person chose, and not for one that
/// only the record names. That one is let go of at once where it is refused.
#[cfg(target_os = "linux")]
#[test]
fn a_message_is_not_given_back_because_of_a_mode_only_the_record_names() {
    if isolated("host::agent_execution::continuation::tests::a_message_is_not_given_back_because_of_a_mode_only_the_record_names").is_some() {
        return;
    }
    let mut chat = Limited::codex();
    chat.courier = None;
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("Codex taking messages", || handle.takes_courier());
    let conversation = chat.named(id);
    let home = chat.accounts.default.resolved_home().unwrap();
    let answers = |fault| std::fs::write(home.join("fixture-mode-updates"), fault).unwrap();
    let waits = |patience| {
        let until = Instant::now() + patience;
        restored(&chat.host, id, &handle, until, until, true)
    };
    let modes = chat.host.services().owed_modes();
    answers("refused");
    owed_modes::owe_recorded(&chat.host, &conversation, "readOnly").unwrap();
    let begun = Instant::now();
    assert!(waits(4 * owed_modes::UNANSWERED).is_ok());
    assert!(begun.elapsed() < owed_modes::UNANSWERED);
    assert_eq!(modes.kept(&conversation), None);
    let refused = handle.refused_permission_mode();
    assert_eq!(refused.as_deref(), Some("readOnly"));

    answers("unanswered");
    // Another one, as it has already refused the first.
    let recorded = "untrusted/read-only";
    owed_modes::owe_recorded(&chat.host, &conversation, recorded).unwrap();
    let refused = waits(2 * POLL).map_err(String::from);
    assert_eq!(refused, Err(STILL_STARTING.into()), "it had no time yet");
    assert_eq!(modes.kept(&conversation).as_deref(), Some(recorded));
    assert!(waits(owed_modes::UNANSWERED).is_ok());
    assert_eq!(modes.kept(&conversation), None);

    owed_modes::owe(&chat.host, &conversation, Some("readOnly")).unwrap();
    assert!(waits(2 * POLL).is_err());
    assert_eq!(modes.kept(&conversation).as_deref(), Some("readOnly"));
}

/// Nothing comes back for want of a mode that allows more, which an agent could
/// wait for without end. The chat says which one it has, and keeps the other for
/// its next process.
#[cfg(target_os = "linux")]
#[test]
fn a_message_goes_on_without_a_wider_mode_that_codex_does_not_take() {
    if isolated("host::agent_execution::continuation::tests::a_message_goes_on_without_a_wider_mode_that_codex_does_not_take").is_some() {
        return;
    }
    let mut chat = Limited::codex();
    chat.courier = None;
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("Codex taking messages", || handle.takes_courier());
    let conversation = chat.named(id);
    let home = chat.accounts.default.resolved_home().unwrap();
    let modes = chat.host.services().owed_modes();
    for answer in ["refused", "unanswered"] {
        std::fs::write(home.join("fixture-mode-updates"), answer).unwrap();
        owed_modes::owe(&chat.host, &conversation, Some("yolo")).unwrap();
        let until = Instant::now() + 2 * owed_modes::UNANSWERED;
        assert!(restored(&chat.host, id, &handle, until, until, false).is_ok());
        assert!(Instant::now() < until);
        assert_eq!(chat.mode(id).as_deref(), Some("workspaceWrite"));
        assert_eq!(modes.kept(&conversation).as_deref(), Some("yolo"));
        assert_eq!(modes.let_go(&conversation).as_deref(), Some("yolo"));
        let place = place(&chat.host, id).unwrap();
        assert_eq!(
            goes_on_with_less(&chat.host, &place, &handle).as_deref(),
            Some(
                "Codex didn't confirm YOLO, so this chat still has Workspace write. To clear this, choose any permission mode."
            )
        );
    }
}

/// The mode a process goes on without is still kept for the next one. What the
/// person chooses meanwhile counts instead of it, also where the process
/// doesn't take that either.
#[cfg(target_os = "linux")]
#[test]
fn a_choice_replaces_the_wider_mode_a_process_goes_on_without() {
    if isolated("host::agent_execution::continuation::tests::a_choice_replaces_the_wider_mode_a_process_goes_on_without").is_some() {
        return;
    }
    let mut chat = Limited::codex();
    chat.courier = None;
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("Codex taking messages", || handle.takes_courier());
    let conversation = chat.named(id);
    chat.choose_mode(id, "readOnly");
    let home = chat.accounts.default.resolved_home().unwrap();
    std::fs::write(home.join("fixture-mode-updates"), "refused").unwrap();
    owed_modes::owe(&chat.host, &conversation, Some("yolo")).unwrap();
    let until = Instant::now() + 2 * owed_modes::UNANSWERED;
    assert!(restored(&chat.host, id, &handle, until, until, false).is_ok());
    let modes = chat.host.services().owed_modes();
    assert_eq!(modes.let_go(&conversation).as_deref(), Some("yolo"));

    // It allows more than the process has, and less than what is kept.
    choosing_mode(&chat.host, id, "workspaceWrite")
        .unwrap()
        .refused(&chat.host);
    assert_eq!(modes.get(&conversation).as_deref(), Some("workspaceWrite"));
    let saved = with_registry(&chat.host, |registry| registry.owed_modes()).unwrap();
    let saved = saved.get(&conversation).map(String::as_str);
    assert_eq!(saved, Some("workspaceWrite"));
}

/// No provider takes a message before it is ready, so the message comes back
/// for that. The mode is still asked for once it is.
#[test]
fn a_mode_only_the_record_names_outlasts_a_process_that_starts_slowly() {
    if isolated("host::agent_execution::continuation::tests::a_mode_only_the_record_names_outlasts_a_process_that_starts_slowly").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&FULL_ACCESS);
    let session = chat.session(chat.chat.id);
    let conversation = session.launch.session_id.clone().unwrap();
    chat.left_in(&session, "another-boot", "plan");
    owed_modes::owe_recorded(&chat.host, &conversation, "plan").unwrap();
    std::fs::write(chat.root.join("hold-initialize"), "").unwrap();
    // What it returns keeps the chat reserved for as long as it is held.
    let id = resume::reopen(&chat.host, &session, resume::Basis::Boot)
        .unwrap()
        .session
        .id;
    let handle = chat.handle(id);
    assert!(!handle.is_ready());
    let starts = Instant::now() + 2 * POLL;
    let until = starts + Duration::from_secs(60);
    let refused = restored(&chat.host, id, &handle, starts, until, false);
    assert!(
        Instant::now() < until,
        "the person's Stop waits behind this"
    );
    assert_eq!(refused.map_err(String::from), Err(STILL_STARTING.into()));
    let modes = chat.host.services().owed_modes();
    assert_eq!(modes.kept(&conversation).as_deref(), Some("plan"));

    chat.arrive();
    eventually("the process being ready", || handle.is_ready());
    chat.show(id);
    chat.prompt(id, "Go on");
    assert_eq!(handle.permission_mode().as_deref(), Some("plan"));
}

impl Limited {
    /// What a window hears that asks for a new chat from `chat`, for `ask`.
    fn copied(&self, chat: TerminalId, ask: BranchAsk) -> chat::BranchedBefore {
        let asked = ChatBranchBefore { chat, ask };
        match ask_by_name(&self.host, &self.session(chat), asked) {
            ChatBranchBeforeReply::Branched(outcome) => outcome,
            reply => panic!("{reply:?}"),
        }
    }

    /// What it hears for each message that a new chat can take: a later one,
    /// and the one that began the conversation.
    fn copies(&self, chat: TerminalId) -> [chat::BranchedBefore; 2] {
        let place = BranchPlace {
            item: "aaaaaaaa-0000-4000-8000-000000000001:0".into(),
            name: "Edited".into(),
        };
        [BranchAsk::Before(place), BranchAsk::First].map(|ask| self.copied(chat, ask))
    }

    /// A chat launched in full access that the person narrowed to Plan, opened
    /// again by a daemon that is still to tell its process so.
    fn reopened_owing_plan(prepare: impl FnOnce(&Self)) -> (Self, TerminalId) {
        let mut chat = Self::worked_as(&FULL_ACCESS);
        let session = chat.session(chat.chat.id);
        let conversation = session.launch.session_id.clone().unwrap();
        chat.left_in(&session, "another-boot", "plan");
        owed_modes::owe(&chat.host, &conversation, Some("plan")).unwrap();
        prepare(&chat);
        let opened = resume::reopen(&chat.host, &session, resume::Basis::Boot)
            .unwrap()
            .session
            .id;
        (chat, opened)
    }
}

/// Such a chat first shows the mode it was launched with, which a new chat made
/// from it then would run in.
#[test]
fn a_new_chat_from_one_still_owed_its_mode_starts_in_that() {
    if isolated("host::agent_execution::continuation::tests::a_new_chat_from_one_still_owed_its_mode_starts_in_that").is_some() {
        return;
    }
    let (chat, id) = Limited::reopened_owing_plan(|chat| {
        std::fs::write(chat.root.join("hold-initialize"), "").unwrap();
    });
    let handle = chat.handle(id);
    assert!(owed_mode(&chat.host, id, &handle).is_some());
    for outcome in chat.copies(id) {
        assert_eq!(
            outcome,
            chat::BranchedBefore::Refused(
                "This chat isn't ready yet. Edit this message once it is.".into()
            )
        );
    }

    chat.arrive();
    eventually("the process being ready", || handle.is_ready());
    assert_eq!(
        chat.copied(id, BranchAsk::First),
        chat::BranchedBefore::New("plan".into())
    );
    assert_eq!(handle.permission_mode().as_deref(), Some("plan"));
}

#[test]
fn no_new_chat_starts_from_one_whose_mode_claude_refuses() {
    if isolated("host::agent_execution::continuation::tests::no_new_chat_starts_from_one_whose_mode_claude_refuses").is_some() {
        return;
    }
    let mut refusal = None;
    let (chat, id) = Limited::reopened_owing_plan(|chat| {
        refusal = Some(refuse_modes(&chat.accounts.default));
    });
    let handle = chat.handle(id);
    eventually("the process being ready", || handle.is_ready());
    for outcome in chat.copies(id) {
        assert_eq!(
            outcome,
            chat::BranchedBefore::Refused(
                "This chat's permission mode should be Plan, and isn't yet. Choose a permission mode, then edit this message.".into()
            )
        );
    }
    assert_eq!(
        handle.permission_mode().as_deref(),
        Some("bypassPermissions"),
        "what it shows is not what the person chose"
    );

    std::fs::remove_file(refusal.unwrap()).unwrap();
    eventually("the chat taking its mode", || {
        chat.copied(id, BranchAsk::First) == chat::BranchedBefore::New("plan".into())
    });
}

#[test]
fn no_new_chat_starts_from_one_whose_mode_is_unknown() {
    if isolated("host::agent_execution::continuation::tests::no_new_chat_starts_from_one_whose_mode_is_unknown").is_some() {
        return;
    }
    // It leaves the mode to settings, and Claude doesn't say which that is.
    let chat = Limited::worked_as(&["--setting-sources", "project"]);
    let id = chat.chat.id;
    assert_eq!(chat.handle(id).permission_modes(), (None, None));
    for outcome in chat.copies(id) {
        assert_eq!(
            outcome,
            chat::BranchedBefore::Refused(
                "This chat's permission mode isn't known. Choose a permission mode, then edit this message.".into()
            )
        );
    }
    chat.choose_mode(id, "acceptEdits");
    assert_eq!(
        chat.copied(id, BranchAsk::First),
        chat::BranchedBefore::New("acceptEdits".into())
    );
}

/// Any window can change the mode while the copy is made, and the one that asked
/// for the copy may not know of it yet.
#[test]
fn a_copy_opens_only_in_the_mode_its_chat_has_once_it_is_made() {
    if isolated("host::agent_execution::continuation::tests::a_copy_opens_only_in_the_mode_its_chat_has_once_it_is_made").is_some() {
        return;
    }
    const ANSWER: &str = "aaaaaaaa-0000-4000-8000-000000000002";
    const EDITED: &str = "aaaaaaaa-0000-4000-8000-000000000003";
    let chat = Limited::worked_as(&FULL_ACCESS);
    let id = chat.chat.id;
    let handle = chat.handle(id);
    let record = |kind: &str, id: &str, parent: Option<&str>| {
        let message = serde_json::json!({"role": kind, "content": "Text"});
        let record = serde_json::json!({
            "type": kind, "uuid": id, "parentUuid": parent, "message": message,
        });
        format!("{record}\n")
    };
    let conversation = [
        record("user", "aaaaaaaa-0000-4000-8000-000000000001", None),
        record(
            "assistant",
            ANSWER,
            Some("aaaaaaaa-0000-4000-8000-000000000001"),
        ),
        record("user", EDITED, Some(ANSWER)),
    ]
    .concat();
    std::fs::write(chat.history(&chat.accounts.default), conversation).unwrap();
    // What the window that asks hears where another chooses `mode` meanwhile.
    let copied_while_choosing = |mode: &str| {
        let place = BranchPlace {
            item: format!("{EDITED}:0"),
            name: "Edited".into(),
        };
        let asked = ChatBranchBefore {
            chat: id,
            ask: BranchAsk::Before(place),
        };
        let (host, session) = (Arc::clone(&chat.host), chat.session(id));
        let asks = std::thread::spawn(move || ask_by_name(&host, &session, asked));
        eventually("the copy being made", || {
            chat.root.join("copy-asked").exists()
        });
        let mode = mode.to_owned();
        chat.command(id, Command::SetPermissionMode { mode });
        std::fs::write(chat.root.join("copy-release"), "").unwrap();
        match asks.join().unwrap() {
            ChatBranchBeforeReply::Branched(outcome) => outcome,
            reply => panic!("{reply:?}"),
        }
    };
    let copy = || handle.snapshot(None).unwrap().forked.clone().unwrap();

    let made = copied_while_choosing("acceptEdits");
    let first = copy();
    assert_eq!(
        made,
        chat::BranchedBefore::Made {
            chat: first.clone(),
            mode: "acceptEdits".into()
        }
    );

    refuse_modes(&chat.accounts.default);
    let refused = copied_while_choosing("plan");
    assert_ne!(copy(), first, "that copy was made too");
    assert_eq!(handle.permission_mode().as_deref(), Some("acceptEdits"));
    let chat::BranchedBefore::Refused(reason) = refused else {
        panic!("it would open in more than the person chose: {refused:?}");
    };
    assert!(reason.starts_with("This chat's permission mode should be Plan"));
    assert!(reason.ends_with("is under Resume chat."));
}

/// A Codex chat is held to the same check, whichever message is edited.
#[cfg(target_os = "linux")]
#[test]
fn no_new_chat_starts_from_one_whose_mode_codex_refuses() {
    if isolated("host::agent_execution::continuation::tests::no_new_chat_starts_from_one_whose_mode_codex_refuses").is_some() {
        return;
    }
    let mut chat = Limited::codex();
    chat.courier = None;
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("Codex taking messages", || handle.takes_courier());
    assert_eq!(
        chat.copied(id, BranchAsk::First),
        chat::BranchedBefore::New("workspaceWrite".into())
    );

    let conversation = chat.named(id);
    let home = chat.accounts.default.resolved_home().unwrap();
    std::fs::write(home.join("fixture-mode-updates"), "refused").unwrap();
    owed_modes::owe(&chat.host, &conversation, Some("readOnly")).unwrap();
    for outcome in chat.copies(id) {
        let chat::BranchedBefore::Refused(reason) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(
            reason.starts_with("This chat's permission mode should be"),
            "{reason}"
        );
    }
    assert_eq!(handle.permission_mode().as_deref(), Some("workspaceWrite"));
}

/// The mode shown says nothing of what a permission profile of the person's own
/// denies, and a new chat launched in that mode would allow it.
#[cfg(target_os = "linux")]
#[test]
fn no_new_chat_begins_without_the_codex_profile_of_the_one_it_is_from() {
    if isolated("host::agent_execution::continuation::tests::no_new_chat_begins_without_the_codex_profile_of_the_one_it_is_from").is_some() {
        return;
    }
    let mut chat = Limited::codex_launched(
        &[],
        r#"{"approvalPolicy":"on-request","sandbox":{"type":"workspaceWrite"},
            "activePermissionProfile":{"id":"mine","extends":":workspace"}}"#,
    );
    chat.courier = None;
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("Codex taking messages", || handle.takes_courier());
    let chat::BranchedBefore::Refused(reason) = chat.copied(id, BranchAsk::First) else {
        panic!("a new chat starts");
    };
    assert!(
        reason.starts_with("This chat may have a Codex permission profile"),
        "{reason}"
    );
}

/// Its client hears that it wasn't sent, before this daemon goes. A run waits on
/// as it did, since the next daemon takes that up by itself.
#[test]
fn a_message_to_a_chat_that_starts_is_answered_before_the_next_daemon() {
    if isolated("host::agent_execution::continuation::tests::a_message_to_a_chat_that_starts_is_answered_before_the_next_daemon").is_some() {
        return;
    }
    let mut chat = Limited::worked_as(&FULL_ACCESS);
    let session = chat.session(chat.chat.id);
    let conversation = session.launch.session_id.clone().unwrap();
    chat.left_in(&session, "another-boot", "plan");
    owed_modes::owe(&chat.host, &conversation, Some("plan")).unwrap();
    std::fs::write(chat.root.join("hold-initialize"), "").unwrap();
    // What it returns keeps the chat reserved for as long as it is held.
    let id = resume::reopen(&chat.host, &session, resume::Basis::Boot)
        .unwrap()
        .session
        .id;
    let handle = chat.handle(id);
    assert!(owed_mode(&chat.host, id, &handle).is_some());
    chat.courier = None;
    let queue = Arc::new(DeliveryQueue::new(1, 8));
    let request = parting::carry_out(queue.take().unwrap());
    let sent = |patience| {
        let begun = Instant::now();
        let until = begun + patience;
        let refused = restored(&chat.host, id, &handle, until, until, false);
        assert_eq!(refused.map_err(String::from), Err(STILL_STARTING.into()));
        begun.elapsed()
    };
    assert!(sent(2 * POLL) >= 2 * POLL, "it waits while there is time");

    let closed = Instant::now();
    assert!(chat.host.control_gate().close(closed, closed, || false));
    started(&chat.host, id);
    assert!(sent(STARTING) < STARTING);
    assert!(closed.elapsed() < STARTING, "both answer at once");
    drop(request);
    assert!(sent(2 * POLL) >= 2 * POLL, "a run isn't given back");
    assert!(!handle.is_ready());
    chat.arrive();
}

/// The person's choice counts from when they make it, also where it allows more
/// than what only the record names.
#[test]
fn a_choice_replaces_what_only_the_record_names() {
    if isolated(
        "host::agent_execution::continuation::tests::a_choice_replaces_what_only_the_record_names",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::worked_as(&FULL_ACCESS);
    let id = chat.chat.id;
    let conversation = place(&chat.host, id).unwrap().name;
    let _refusal = refuse_modes(&chat.accounts.default);
    owed_modes::owe_recorded(&chat.host, &conversation, "plan").unwrap();
    let choosing = choosing_mode(&chat.host, id, "acceptEdits").unwrap();
    let modes = chat.host.services().owed_modes();
    assert_eq!(modes.get(&conversation).as_deref(), Some("acceptEdits"));
    assert!(!modes.is_recorded(&conversation));
    choosing.refused(&chat.host);
    assert_eq!(modes.get(&conversation).as_deref(), Some("acceptEdits"));
}

#[test]
fn a_mode_that_cannot_be_compared_with_the_launch_is_not_known_to_allow_less() {
    let launched = |mode: &str| PermissionPreview::Known(Some(mode.to_owned()));
    let less = |mode, launch| allows_less(Provider::Antigravity, mode, &launch);
    assert!(less("plan", launched("auto")));
    assert!(!less("auto", launched("auto")));
    assert!(!less("bypassPermissions", launched("auto")));
    assert!(!less("a-mode-of-its-own", launched("auto")));
    assert!(less("plan", PermissionPreview::ReadConfig));
    assert!(!less("auto", PermissionPreview::ReadConfig));
    assert!(!less("a-mode-of-its-own", PermissionPreview::ReadConfig));
}

/// Settings that a launch names, or leaves out, can say otherwise than its
/// account's.
#[test]
fn an_accounts_mode_says_nothing_of_a_launch_with_settings_of_its_own() {
    let account = tempfile::tempdir().unwrap();
    let account = account.path();
    let goes_on_in = |mode: &str, arguments: &[&str]| {
        let recipe = LaunchRecipe {
            program: "claude".into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: account.join("project"),
            environment: [(
                "CLAUDE_CONFIG_DIR".into(),
                account.to_string_lossy().into_owned(),
            )]
            .into(),
            unset_environment: ["HOME", "CLAUDE_CODE_PERMISSION_MODE"]
                .map(String::from)
                .into(),
        };
        let launched = starts_in(&recipe, Provider::Claude);
        allows_less(Provider::Claude, mode, &launched)
    };
    let account_starts_in = |mode: &str| {
        let chosen = serde_json::json!({"permissions": {"defaultMode": mode}});
        std::fs::write(account.join("settings.json"), chosen.to_string()).unwrap();
    };
    let with_settings: [&[&str]; 4] = [
        &["--settings", "own.json"],
        &["--settings=own.json"],
        &["--setting-sources", "project"],
        &["--setting-sources="],
    ];

    account_starts_in("bypassPermissions");
    assert!(goes_on_in("acceptEdits", &[]));
    for launch in with_settings {
        assert!(!goes_on_in("acceptEdits", launch), "{launch:?}");
    }
    account_starts_in("manual");
    assert!(!goes_on_in("manual", &[]));
    for launch in with_settings {
        assert!(goes_on_in("manual", launch), "{launch:?}");
    }
}

/// A terminal starts in the mode the person chose, also where the chat's
/// process never took it. Nothing is kept of it here from then on, since the
/// person can change it there unseen.
#[test]
fn a_terminal_takes_over_with_the_mode_still_owed() {
    if isolated("host::agent_execution::continuation::tests::a_terminal_takes_over_with_the_mode_still_owed").is_some() {
        return;
    }
    let chat = Limited::worked();
    let id = chat.chat.id;
    let conversation = place(&chat.host, id).unwrap().name;
    let _refusal = refuse_modes(&chat.accounts.default);
    chat.command(
        id,
        Command::SetPermissionMode {
            mode: "plan".into(),
        },
    );
    eventually("the provider refusing the mode", || {
        chat.root.join("setting-refused").exists()
    });
    let modes = chat.host.services().owed_modes();
    assert_eq!(modes.get(&conversation).as_deref(), Some("plan"));

    let request = ClientRequest::ChatReturnTerminal { chat_id: id };
    let (response, _, _) = process_request(&chat.host, WINDOW, request).unwrap();
    let ServerResponse::ChatTerminal {
        session: terminal, ..
    } = response
    else {
        panic!("the terminal did not take over");
    };
    let arguments = &terminal.launch.arguments;
    assert!(
        arguments
            .windows(2)
            .any(|pair| pair == ["--permission-mode", "plan"]),
        "{arguments:?}"
    );
    assert_eq!(modes.kept(&conversation), None);
    let saved = with_registry(&chat.host, |registry| registry.owed_modes()).unwrap();
    assert!(!saved.contains_key(&conversation));

    let taken = chat.host.lock().unwrap().terminals.remove(&terminal.id);
    let _ = taken.unwrap().handle.shutdown();
}

/// The process can change its mode itself, as it does once a plan is approved.
/// The next one opens in that, however soon this one goes.
#[test]
fn a_mode_changed_just_before_a_process_goes_is_there_in_the_next() {
    if isolated("host::agent_execution::continuation::tests::a_mode_changed_just_before_a_process_goes_is_there_in_the_next").is_some() {
        return;
    }
    let mut chat = Limited::worked();
    let id = chat.chat.id;
    chat.choose_mode(id, "plan");
    let handle = chat.handle(id);
    let conversation = place(&chat.host, id).unwrap().name;
    let modes = chat.host.services().owed_modes();
    eventually("the mode being noted", || {
        owed_mode(&chat.host, id, &handle).is_none() && modes.get(&conversation).is_none()
    });
    let session = chat.session(id);
    chat.save_pane(session.clone());
    // Nothing looks any more before it goes.
    chat.courier = None;
    handle
        .try_command(Command::SetPermissionMode {
            mode: "acceptEdits".into(),
        })
        .map_err(String::from)
        .unwrap();
    eventually("the mode changing", || {
        handle.permission_mode().as_deref() == Some("acceptEdits")
    });
    let given = chat.modes_given().len();
    chat.reboot();
    let saved = with_registry(&chat.host, |registry| registry.owed_modes()).unwrap();
    assert_eq!(
        saved.get(&conversation).map(String::as_str),
        Some("acceptEdits")
    );
    let opened = resume::reopen(&chat.host, &session, resume::Basis::Prompt)
        .unwrap()
        .session
        .id;
    let handle = chat.handle(opened);
    eventually("the mode being given", || {
        handle.permission_mode().as_deref() == Some("acceptEdits")
    });
    assert_eq!(chat.modes_given()[given..], ["acceptEdits"]);
}

/// So is one it changes to while the one chosen before is still being saved.
#[test]
fn a_mode_changed_while_the_one_before_is_saved_is_there_in_the_next() {
    if isolated("host::agent_execution::continuation::tests::a_mode_changed_while_the_one_before_is_saved_is_there_in_the_next").is_some() {
        return;
    }
    let mut chat = Limited::worked();
    let id = chat.chat.id;
    chat.choose_mode(id, "plan");
    let handle = chat.handle(id);
    let conversation = place(&chat.host, id).unwrap().name;
    let modes = chat.host.services().owed_modes();
    eventually("the mode being noted", || {
        owed_mode(&chat.host, id, &handle).is_none() && modes.get(&conversation).is_none()
    });
    chat.courier = None;
    // Its process goes on through an update, and ends when cagents stops.
    for (mode, stops) in [("acceptEdits", false), ("plan", true)] {
        let saving = modes.hold(&conversation, CONFIRM).unwrap();
        chat.takes_mode_unseen(mode);
        std::thread::scope(|scope| {
            let ending = scope.spawn(|| {
                if stops {
                    crate::host::finish_chat_shutdown(&chat.host)
                } else {
                    last_looks(&chat.host, &[id], CONFIRM)
                }
            });
            std::thread::sleep(POLL);
            drop(saving);
            ending.join().unwrap().unwrap();
        });
        let registry = Registry::at(&chat.root.join("registry.sqlite3")).unwrap();
        let saved = registry.owed_modes().unwrap();
        assert_eq!(saved.get(&conversation).map(String::as_str), Some(mode));
    }
}

/// So is what is saved of an agent, which its next run starts in.
#[test]
fn an_agent_keeps_the_mode_its_process_changed_to_last() {
    if isolated("host::agent_execution::continuation::tests::an_agent_keeps_the_mode_its_process_changed_to_last").is_some() {
        return;
    }
    let mut agent = LimitedAgent::new(|_, _| {});
    let id = agent.chat.chat.id;
    agent.chat.choose_mode_unadmitted("plan");
    let handle = agent.chat.handle(id);
    let conversation = place(&agent.chat.host, id).unwrap().name;
    let modes = agent.chat.host.services().owed_modes();
    eventually("the mode being noted", || {
        owed_mode(&agent.chat.host, id, &handle).is_none() && modes.get(&conversation).is_none()
    });
    agent.chat.courier = None;
    handle
        .try_command(Command::SetPermissionMode {
            mode: "acceptEdits".into(),
        })
        .map_err(String::from)
        .unwrap();
    eventually("the mode changing", || {
        handle.permission_mode().as_deref() == Some("acceptEdits")
    });
    crate::host::finish_chat_shutdown(&agent.chat.host).unwrap();
    let saved = Registry::at(&agent.chat.root.join("registry.sqlite3")).unwrap();
    assert_eq!(
        saved.agent_chosen_mode(agent.agent).unwrap().as_deref(),
        Some("acceptEdits")
    );
}

/// Turning a request down allows nothing, so it waits for no mode. An answer
/// that allows more than the request does.
#[test]
fn a_request_is_turned_down_while_a_mode_is_owed() {
    if isolated(
        "host::agent_execution::continuation::tests::a_request_is_turned_down_while_a_mode_is_owed",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::worked();
    let id = chat.chat.id;
    let handle = chat.handle(id);
    chat.prompt(id, "ASK_PLAN");
    eventually("the request", || !handle.requests().is_empty());
    let request_id = handle.requests()[0].id.clone();
    let _refusal = refuse_modes(&chat.accounts.default);
    let conversation = place(&chat.host, id).unwrap().name;
    owed_modes::owe(&chat.host, &conversation, Some("plan")).unwrap();
    let answer = |action: &str| {
        let request = ClientRequest::ChatCommand {
            chat_id: id,
            command: Command::Answer {
                request_id: request_id.clone(),
                action: action.into(),
                answers: Vec::new(),
            },
        };
        process_request(&chat.host, WINDOW, request).map(drop)
    };
    for wider in ["approve:acceptEdits", "approve:manual"] {
        let error = answer(wider).unwrap_err();
        assert!(error.message.contains(&not_in_plan()), "{wider}: {error:?}");
    }
    // As from `cagents agent answer`, by a person or an agent that may.
    let command = Control::Answer {
        request_id: request_id.clone(),
        action: "approve:acceptEdits".into(),
        answers: Vec::new(),
    };
    let named = AgentId::from_uuid(id.as_uuid());
    let error =
        super::super::control(&chat.host, &Authority::default(), named, command).unwrap_err();
    assert!(error.contains(&not_in_plan()), "{error}");
    answer("deny").unwrap();
    eventually("the answer arriving", || {
        std::fs::read_to_string(chat.root.join("decisions")).is_ok_and(|said| said == "deny\n")
    });
}

/// An answer from `cagents agent answer` that lasts past its request waits for
/// the mode chosen last, as the person's does. One for the request alone doesn't.
#[test]
fn an_answer_that_lasts_waits_for_the_owed_mode_whoever_gives_it() {
    if isolated(
        "host::agent_execution::continuation::tests::an_answer_that_lasts_waits_for_the_owed_mode_whoever_gives_it",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::worked();
    let id = chat.chat.id;
    let handle = chat.handle(id);
    chat.prompt(id, "ASK_LASTING");
    eventually("the request", || !handle.requests().is_empty());
    let request_id = handle.requests()[0].id.clone();
    let _refusal = refuse_modes(&chat.accounts.default);
    let conversation = place(&chat.host, id).unwrap().name;
    owed_modes::owe(&chat.host, &conversation, Some("plan")).unwrap();
    let answer = |action: &str| {
        let command = Control::Answer {
            request_id: request_id.clone(),
            action: action.into(),
            answers: Vec::new(),
        };
        let named = AgentId::from_uuid(id.as_uuid());
        super::super::control(&chat.host, &Authority::default(), named, command).map(drop)
    };
    let desktop = ClientRequest::ChatCommand {
        chat_id: id,
        command: Command::Answer {
            request_id: request_id.clone(),
            action: "allow_session".into(),
            answers: Vec::new(),
        },
    };
    let error = process_request(&chat.host, WINDOW, desktop).unwrap_err();
    assert!(error.message.contains(&not_in_plan()), "{error:?}");
    let error = answer("allow_session").unwrap_err();
    assert!(error.contains(&not_in_plan()), "{error}");
    answer("allow").unwrap();
    eventually("the answer arriving", || {
        std::fs::read_to_string(chat.root.join("decisions")).is_ok_and(|said| said == "allow\n")
    });
}

/// A choice made during the turn that ran out counts where the conversation goes
/// on, though its provider never took it.
#[test]
fn a_mode_never_taken_before_the_limit_holds_under_the_next_account() {
    if isolated("host::agent_execution::continuation::tests::a_mode_never_taken_before_the_limit_holds_under_the_next_account").is_some() {
        return;
    }
    let chat = Limited::held("1", |_, _| {});
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("the provider becoming ready", || handle.is_ready());
    let history = chat.history(&chat.accounts.default);
    std::fs::create_dir_all(history.parent().unwrap()).unwrap();
    std::fs::write(history, TOOL_RAN).unwrap();
    chat.prompt(id, "USAGE_LIMIT LIMIT_ONCE_RELEASED");
    eventually("the turn beginning", || {
        chat.root.join("turn-open").exists()
    });
    drop(choosing_mode(&chat.host, id, "plan").unwrap());
    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    eventually("the account running out", || ran_out(&handle));
    let successor = chat.assert_moved();
    eventually("the conversation being asked to go on", || {
        chat.prompts().len() == 2
    });
    let mode = chat.handle(successor).permission_mode();
    assert_eq!(mode.as_deref(), Some("plan"));
}

/// Nor does the wait for usage lose one.
#[test]
fn a_mode_refused_while_a_conversation_waits_holds_when_it_goes_on() {
    if isolated("host::agent_execution::continuation::tests::a_mode_refused_while_a_conversation_waits_holds_when_it_goes_on").is_some() {
        return;
    }
    let chat = Limited::waiting();
    let id = chat.chat.id;
    let refusal = refuse_modes(&chat.accounts.default);
    chat.command(
        id,
        Command::SetPermissionMode {
            mode: "plan".into(),
        },
    );
    eventually("the provider refusing the mode", || {
        chat.root.join("setting-refused").exists()
    });
    std::fs::remove_file(refusal).unwrap();
    chat.account_is_back();
    chat.assert_goes_on_where_it_is();
    let mode = chat.handle(id).permission_mode();
    assert_eq!(mode.as_deref(), Some("plan"));
}

/// A process that outlived its daemon was never told what that still owed it.
/// Once it has the mode, a later choice made in the process itself holds.
#[test]
fn a_process_that_outlived_its_daemon_is_given_the_mode_it_is_owed() {
    if isolated("host::agent_execution::continuation::tests::a_process_that_outlived_its_daemon_is_given_the_mode_it_is_owed").is_some() {
        return;
    }
    let chat = Limited::worked();
    let id = chat.chat.id;
    let handle = chat.handle(id);
    let conversation = place(&chat.host, id).unwrap().name;
    owed_modes::owe(&chat.host, &conversation, Some("plan")).unwrap();
    follow_modes(&chat.host);
    eventually("the mode being given", || {
        handle.permission_mode().as_deref() == Some("plan")
    });
    follow_modes(&chat.host);
    let modes = chat.host.services().owed_modes();
    eventually("the mode being noted", || {
        modes.get(&conversation).is_none()
    });
    let given = chat.modes_given();
    handle
        .try_command(Command::SetPermissionMode {
            mode: "manual".into(),
        })
        .map_err(String::from)
        .unwrap();
    eventually("the mode changing", || {
        handle.permission_mode().as_deref() == Some("manual")
    });
    super::super::admit_chat_input(&chat.host, id, &handle)
        .map_err(String::from)
        .unwrap()
        .finish(false);
    assert_eq!(modes.kept(&conversation).as_deref(), Some("manual"));
    assert_eq!(chat.modes_given()[given.len()..], ["manual"]);
}

/// The next process was still to get an older mode when the person chose a
/// narrower one there, as in a terminal it shares its conversation with.
#[test]
fn an_owed_mode_never_undoes_a_newer_narrower_one() {
    if isolated("host::agent_execution::continuation::tests::an_owed_mode_never_undoes_a_newer_narrower_one").is_some() {
        return;
    }
    let chat = Limited::held("1", |_, root| {
        // Each process says which mode it starts in.
        std::fs::write(root.join("runtime-settings"), "").unwrap();
    });
    let refusal = refuse_modes(&chat.accounts.other);
    chat.choose_mode(chat.chat.id, "acceptEdits");
    chat.run_out();
    let successor = chat.assert_moved();
    let handle = chat.handle(successor);
    assert_eq!(handle.permission_mode().as_deref(), Some("manual"));
    let conversation = place(&chat.host, successor).unwrap().name;
    let modes = chat.host.services().owed_modes();
    eventually("the provider refusing the older mode", || {
        chat.root.join("setting-refused").exists()
    });
    // It allows more, so the chat may go on there without it.
    assert_eq!(modes.kept(&conversation).as_deref(), Some("acceptEdits"));
    {
        // Nothing gives it the older one meanwhile.
        let _held = modes.hold(&conversation, CONFIRM).unwrap();
        std::fs::remove_file(refusal).unwrap();
        handle
            .try_command(Command::SetPermissionMode {
                mode: "plan".into(),
            })
            .map_err(String::from)
            .unwrap();
        eventually("the mode changing", || {
            handle.permission_mode().as_deref() == Some("plan")
        });
    }
    super::super::admit_chat_input(&chat.host, successor, &handle)
        .map_err(String::from)
        .unwrap()
        .finish(false);
    assert_eq!(handle.permission_mode().as_deref(), Some("plan"));
    assert_eq!(modes.kept(&conversation).as_deref(), Some("plan"));
    assert_eq!(chat.modes_given(), ["acceptEdits", "plan"]);
}

/// Two can look at a chat at once. The one that read its mode before another was
/// chosen can be the last to note what it read.
#[test]
fn a_mode_read_before_another_was_chosen_never_takes_its_place() {
    if isolated("host::agent_execution::continuation::tests::a_mode_read_before_another_was_chosen_never_takes_its_place").is_some() {
        return;
    }
    /// Who holds the mode as it changes.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Holder {
        /// Who chooses the next one here.
        Chooses,
        /// It changes in the process.
        Nobody,
        /// Who still saves the one before, as it changes in the process.
        Saves,
    }
    let chat = Limited::worked();
    let id = chat.chat.id;
    let handle = chat.handle(id);
    let Place { name, instance, .. } = place(&chat.host, id).unwrap();
    let modes = chat.host.services().owed_modes();
    for holder in [Holder::Chooses, Holder::Nobody, Holder::Saves] {
        // Chosen by a window's command, it would be held again by who saves that
        // it arrived, at a time this test doesn't decide.
        changes_mode(&handle, "acceptEdits");
        let held = modes.hold(&name, CONFIRM).unwrap();
        held.has("acceptEdits", instance, true, None);
        drop(held);
        let (host, named, process) = (Arc::clone(&chat.host), name.clone(), handle.clone());
        BEFORE_A_SHOWN_MODE_COUNTS.set(Some(Box::new(move || {
            let modes = host.services().owed_modes();
            let mut held = (holder != Holder::Nobody).then(|| modes.hold(&named, CONFIRM).unwrap());
            changes_mode(&process, "plan");
            if holder == Holder::Chooses {
                held = None;
            }
            assert_eq!(owed_mode(&host, id, &process), None);
            // Nothing is noted while it is held, so there the look that began
            // before is the one to find it.
            let kept = match held {
                Some(_) => "acceptEdits",
                None => "plan",
            };
            assert_eq!(modes.kept(&named).as_deref(), Some(kept), "{holder:?}");
        })));
        assert_eq!(owed_mode(&chat.host, id, &handle), None);
        assert!(BEFORE_A_SHOWN_MODE_COUNTS.take().is_none());
        assert_eq!(modes.kept(&name).as_deref(), Some("plan"), "{holder:?}");
    }
}

/// The process can take the mode a person chose here and go on to a narrower one
/// before anything looks at it.
#[test]
fn a_narrower_mode_right_after_a_choice_is_not_undone() {
    if isolated("host::agent_execution::continuation::tests::a_narrower_mode_right_after_a_choice_is_not_undone").is_some() {
        return;
    }
    let chat = Limited::worked();
    let id = chat.chat.id;
    let handle = chat.handle(id);
    changes_mode(&handle, "acceptEdits");
    chat.choose_mode_unadmitted("manual");
    changes_mode(&handle, "plan");
    assert_eq!(owed_mode(&chat.host, id, &handle), None);
    let name = place(&chat.host, id).unwrap().name;
    let modes = chat.host.services().owed_modes();
    assert_eq!(modes.kept(&name).as_deref(), Some("plan"));
    assert_eq!(chat.modes_given(), ["acceptEdits", "manual", "plan"]);
}

/// The process changes to `mode` by itself, as from a terminal that shares it.
fn changes_mode(process: &runtime::Handle, mode: &str) {
    process
        .try_command(Command::SetPermissionMode { mode: mode.into() })
        .map_err(String::from)
        .unwrap();
    eventually("the mode changing", || {
        process.permission_mode().as_deref() == Some(mode)
    });
}

/// The move waits a while for the next process to take the older mode, and the
/// person can choose there meanwhile.
#[test]
fn a_mode_chosen_while_a_move_waits_for_an_older_one_counts() {
    if isolated("host::agent_execution::continuation::tests::a_mode_chosen_while_a_move_waits_for_an_older_one_counts").is_some() {
        return;
    }
    let chat = Limited::held("1", |_, _| {});
    let refusal = refuse_modes(&chat.accounts.other);
    chat.choose_mode(chat.chat.id, "acceptEdits");
    let held = HeldSettings::hold();
    chat.run_out();
    eventually("the next process refusing the older mode", || {
        chat.scan_unless_moving();
        chat.root.join("setting-refused").exists()
    });
    std::fs::remove_file(refusal).unwrap();
    let successor = chat.arrived();
    changes_mode(&chat.handle(successor), "plan");
    assert!(chat.continuations().continuations().moving());
    drop(held);
    assert_eq!(chat.assert_moved(), successor);
    chat.assert_in_plan_mode(successor);
    assert_eq!(chat.modes_given(), ["acceptEdits", "plan"]);
}

/// Nor is it undone where the person picks the account. The mode not taken in
/// time stays owed there, and is given again.
#[test]
fn a_mode_chosen_while_a_picked_account_is_given_an_older_one_counts() {
    if isolated("host::agent_execution::continuation::tests::a_mode_chosen_while_a_picked_account_is_given_an_older_one_counts").is_some() {
        return;
    }
    let chat = Limited::new();
    let refusal = refuse_modes(&chat.accounts.other);
    chat.choose_mode(chat.chat.id, "acceptEdits");
    chat.hold(true);
    chat.run_out();
    chat.switch_changing_to("plan", &refusal);
    assert_eq!(chat.modes_given(), ["acceptEdits", "plan"]);
}

/// It is given its model first, which can take as long.
#[test]
fn a_mode_chosen_while_a_picked_account_is_given_its_model_counts() {
    if isolated("host::agent_execution::continuation::tests::a_mode_chosen_while_a_picked_account_is_given_its_model_counts").is_some() {
        return;
    }
    let (chat, refusal) = Limited::with_another_model("acceptEdits");
    chat.switch_changing_to("plan", &refusal);
    assert_eq!(chat.modes_given(), ["acceptEdits", "plan"]);
}

/// A process can leave the mode it opened in by itself, as where the account
/// doesn't have that. One that allows more than the person chose is no choice.
#[test]
fn a_wider_mode_while_a_picked_account_is_given_its_model_does_not_count() {
    if isolated("host::agent_execution::continuation::tests::a_wider_mode_while_a_picked_account_is_given_its_model_does_not_count").is_some() {
        return;
    }
    let (chat, refusal) = Limited::with_another_model("plan");
    chat.switch_changing_to("acceptEdits", &refusal);
    assert_eq!(chat.modes_given(), ["plan", "acceptEdits", "plan"]);
}

impl Limited {
    /// A chat at its limit that is in `mode` and has another model than its
    /// next process starts with. That refuses it while the file returned exists.
    fn with_another_model(mode: &str) -> (Self, PathBuf) {
        let chat = Self::held("1", |_, root| {
            // Each process says which model it starts with.
            std::fs::write(root.join("runtime-settings"), "").unwrap();
        });
        let refusal = chat
            .accounts
            .other
            .resolved_home()
            .unwrap()
            .join("refuse-setting");
        std::fs::write(&refusal, "set_model").unwrap();
        chat.choose_mode(chat.chat.id, mode);
        chat.command(
            chat.chat.id,
            Command::SetModel {
                model: "updated-model".into(),
                reasoning: None,
            },
        );
        let handle = chat.handle(chat.chat.id);
        eventually("the model changing", || {
            let shown = Kept::of(&handle.snapshot(None).unwrap());
            shown.model.as_deref() == Some("updated-model")
        });
        chat.hold(true);
        chat.run_out();
        (chat, refusal)
    }

    /// The person picks the other account, where the next process refuses a
    /// setting by `refusal`, and changes to `mode` while cagents waits for it to
    /// take that. The conversation is in plan mode then.
    fn switch_changing_to(&self, mode: &str, refusal: &Path) {
        let successor = std::thread::scope(|scope| {
            let held = HeldSettings::hold();
            let switching = scope.spawn(|| self.switch().unwrap());
            eventually("the next process refusing the setting", || {
                self.root.join("setting-refused").exists()
            });
            std::fs::remove_file(refusal).unwrap();
            changes_mode(&self.handle(self.arrived()), mode);
            assert!(!switching.is_finished());
            drop(held);
            switching.join().unwrap()
        });
        self.assert_in_plan_mode(successor);
    }

    /// The process the conversation went to, also before its move ended.
    fn arrived(&self) -> TerminalId {
        let mut running = self.running().into_iter().map(|(chat, _)| chat);
        running.find(|chat| *chat != self.chat.id).unwrap()
    }

    /// The process `chat` has plan mode when a message goes there, and so does
    /// the next one.
    fn assert_in_plan_mode(&self, chat: TerminalId) {
        let handle = self.handle(chat);
        super::super::admit_chat_input(&self.host, chat, &handle)
            .map_err(String::from)
            .unwrap()
            .finish(false);
        assert_eq!(handle.permission_mode().as_deref(), Some("plan"));
        let modes = self.host.services().owed_modes();
        let conversation = place(&self.host, chat).unwrap().name;
        assert_eq!(modes.kept(&conversation).as_deref(), Some("plan"));
    }
}

/// The choice counts for the next account too, though only the daemon before
/// this one was told of it.
#[cfg(target_os = "linux")]
#[test]
fn full_access_chosen_before_an_update_goes_along_to_another_account() {
    if isolated("host::agent_execution::continuation::tests::full_access_chosen_before_an_update_goes_along_to_another_account").is_some() {
        return;
    }
    let mut chat = Limited::codex();
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("Codex becoming ready", || handle.is_ready());
    assert_eq!(handle.permission_mode().as_deref(), Some("workspaceWrite"));
    chat.prompt(id, "Hello");
    eventually("the turn ending", || {
        handle.finished_at().is_some() && handle.is_idle()
    });
    chat.choose_mode(id, "yolo");
    let conversation = chat.named(id);
    eventually("the choice being saved", || {
        let next = owed_modes::OwedModes::default();
        with_registry(&chat.host, |registry| next.load(registry)).unwrap();
        next.chose(&conversation, |mode| mode == "yolo")
    });

    chat.courier = None;
    let modes = chat.host.services().owed_modes();
    with_registry(&chat.host, |registry| {
        modes.start_again(registry);
        Ok(())
    })
    .unwrap();
    assert_eq!(modes.kept(&conversation), None, "nobody is owed it");
    chat.host.lock().unwrap().chats[&id].set_start_mode(StartMode::Unknown);
    chat.courier = Some(Courier::start(&chat.host).unwrap());

    let home = chat.accounts.default.resolved_home().unwrap();
    std::fs::write(
        home.join("fixture-rate-limits.json"),
        r#"{"ordinaryUsageAllowed":false}"#,
    )
    .unwrap();
    std::fs::write(home.join("fixture-enforce-usage"), "").unwrap();
    chat.accounts
        .keep(&chat.accounts.default, UsageStatus::Limited, 1.0);
    chat.prompt(id, "Fix the build");
    // Until then it is settled where it is.
    eventually("the account running out", || ran_out(&handle));
    let successor = chat.assert_moved();
    let handle = chat.handle(successor);
    eventually("the work going on", || {
        handle.finished_at().is_some() && handle.is_idle()
    });
    assert_eq!(handle.permission_mode().as_deref(), Some("yolo"));
    assert_eq!(modes.get(&conversation), None);
}

#[cfg(target_os = "linux")]
impl Limited {
    /// The Codex chat does some work, and moves on to `account`. Returns the
    /// chat it is there, which has settled in its permission mode.
    fn works_then_moves(&self, chat: TerminalId, account: &Account) -> TerminalId {
        let handle = self.handle(chat);
        eventually("Codex becoming ready", || handle.is_ready());
        self.prompt(chat, "Hello");
        eventually("the turn ending", || {
            handle.finished_at().is_some() && handle.is_idle()
        });
        let moved = self.switch_to(chat, account).unwrap();
        self.settles_in_its_mode(moved);
        moved
    }

    fn settles_in_its_mode(&self, chat: TerminalId) {
        let handle = self.handle(chat);
        eventually("it having the mode it is to have", || {
            self.scan();
            handle.is_ready() && handle.is_idle() && !awaits_mode(&self.host, chat)
        });
    }

    fn mode(&self, chat: TerminalId) -> Option<String> {
        self.handle(chat).permission_mode()
    }
}

/// The mode it began in on another account is only given back too, where its
/// project was turned off since. What the record names since is compared with
/// that, so nothing offers more.
#[cfg(target_os = "linux")]
#[test]
fn a_moved_chat_started_in_full_access_stays_within_a_project_that_is_off() {
    if isolated("host::agent_execution::continuation::tests::a_moved_chat_started_in_full_access_stays_within_a_project_that_is_off").is_some() {
        return;
    }
    let mut chat = Limited::codex_launched(&[], CODEX_FULL_ACCESS_CONFIG);
    let second = chat.works_then_moves(chat.chat.id, &chat.accounts.other);
    assert_eq!(chat.mode(second).as_deref(), Some("yolo"));
    let session = chat.session(second);
    let conversation = chat.named(second);
    let mut saved = chat.rows_saved();
    assert_eq!(saved[&format!("moved:{conversation}")], "yolo");
    // Nothing else is kept of its mode.
    saved.remove(&conversation);

    chat.turn_off_project();
    let codex = session.launch.recipe.working_directory.join(".codex");
    std::fs::create_dir_all(&codex).unwrap();
    std::fs::write(
        codex.join("config.toml"),
        "sandbox_mode = \"read-only\"\napproval_policy = \"untrusted\"\n",
    )
    .unwrap();
    chat.reboot();
    let modes = chat.host.services().owed_modes();
    with_registry(&chat.host, |registry| {
        registry.save_owed_modes(&saved)?;
        modes.start_again(registry);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        modes.started_elsewhere(&conversation).as_deref(),
        Some("yolo")
    );
    assert_eq!(
        started_elsewhere(&chat.host, &session, &session.launch).as_deref(),
        Some("untrusted/read-only")
    );
    let opened = chat.opened_from_before(&session);
    chat.settles_in_its_mode(opened);
    assert_eq!(chat.mode(opened).as_deref(), Some("untrusted/read-only"));
    assert_ne!(modes.kept(&conversation).as_deref(), Some("yolo"));
}

/// Whoever started a chat, the mode it began in counts as chosen, also where
/// only the account's own configuration named it. So it goes along on every
/// move, and comes back where the chat is opened again there.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_started_in_full_access_keeps_it_on_every_account() {
    if isolated("host::agent_execution::continuation::tests::a_chat_started_in_full_access_keeps_it_on_every_account").is_some() {
        return;
    }
    let mut chat = Limited::codex_launched(&[], CODEX_FULL_ACCESS_CONFIG);
    let third = chat.accounts.another();
    codex_answers(&third, CODEX_ASKS_CONFIG);
    chat.accounts.keep(&third, UsageStatus::Ok, 0.1);
    let second = chat.works_then_moves(chat.chat.id, &chat.accounts.other);
    assert_eq!(chat.mode(second).as_deref(), Some("yolo"));
    let last = chat.works_then_moves(second, &third);
    assert_eq!(chat.mode(last).as_deref(), Some("yolo"));

    let session = chat.session(last);
    chat.reboot();
    let opened = chat.opened_from_before(&session);
    chat.settles_in_its_mode(opened);
    assert_eq!(chat.mode(opened).as_deref(), Some("yolo"));
}

#[cfg(target_os = "linux")]
impl Limited {
    /// The daemon and the chat's process are gone at once, and the next daemon
    /// opens the chat again with only what was saved by then. `meanwhile` is
    /// told the account's home before it does. Returns what Codex was then
    /// asked to change, once the chat has its mode and
    /// nothing is left to do.
    fn crashed(
        &mut self,
        session: &chat::Session,
        boot: &str,
        saved: &std::collections::BTreeMap<String, String>,
        meanwhile: impl FnOnce(&Path),
    ) -> Vec<String> {
        let conversation = session.launch.session_id.clone().unwrap();
        self.reboot_into(boot);
        let modes = self.host.services().owed_modes();
        with_registry(&self.host, |registry| {
            registry.save_owed_modes(saved)?;
            modes.start_again(registry);
            Ok(())
        })
        .unwrap();
        assert!(modes.to_do(&conversation).is_some());
        let home = self.accounts.default.resolved_home().unwrap();
        meanwhile(&home);
        let audit = home.join("fixture-goal-audit");
        std::fs::write(&audit, "").unwrap();
        let opened = self.opened_from_before(session);
        self.settles_in_its_mode(opened);
        eventually("nothing being left to do", || {
            let saved = with_registry(&self.host, |registry| registry.owed_modes()).unwrap();
            modes.to_do(&conversation).is_none()
                && !saved.contains_key(&format!("to-do:{conversation}"))
        });
        let asked = std::fs::read_to_string(audit).unwrap();
        let asked: Vec<_> = asked.lines().map(str::to_owned).collect();
        let resumed = asked
            .iter()
            .rposition(|asked| asked.starts_with("thread/resume"))
            .unwrap();
        asked[resumed + 1..].to_vec()
    }

    fn rows_saved(&self) -> std::collections::BTreeMap<String, String> {
        with_registry(&self.host, |registry| registry.owed_modes()).unwrap()
    }
}

/// Codex saves the mode, but not that the paths the person's own profile denies
/// are still to be denied again. So the next process names the profile first.
#[cfg(target_os = "linux")]
#[test]
fn a_profile_still_owed_as_everything_ends_is_put_back_by_the_next_process() {
    if isolated("host::agent_execution::continuation::tests::a_profile_still_owed_as_everything_ends_is_put_back_by_the_next_process").is_some() {
        return;
    }
    let mut chat = Limited::codex_launched(&[], CODEX_FULL_ACCESS_CONFIG);
    let id = chat.chat.id;
    let handle = chat.handle(id);
    let home = chat.accounts.default.resolved_home().unwrap();
    // Codex reads it with the thread, so before the first message.
    std::fs::write(home.join("config.toml"), "default_permissions = \"mine\"\n").unwrap();
    eventually("Codex becoming ready", || handle.is_ready());
    chat.prompt(id, "Hello");
    eventually("the turn ending", || {
        handle.finished_at().is_some() && handle.is_idle()
    });
    let session = chat.session(id);
    // Codex records what a turn ran with.
    let turn = serde_json::json!({
        "timestamp": "2020-01-01T00:00:00.000Z", "type": "turn_context", "payload": {
            "approval_policy": "never", "sandbox_policy": {"type": "danger-full-access"},
        },
    });
    record(&home, &chat.named(id), &turn.to_string());
    chat.reboot_into("with-the-profile");
    let id = chat.opened_from_before(&session);
    chat.attach(id);
    chat.settles_in_its_mode(id);
    let handle = chat.handle(id);
    assert_eq!(handle.permission_mode().as_deref(), Some("yolo"));

    let answers = std::fs::read_to_string(home.join("fixture-turn.json")).unwrap();
    std::fs::write(
        home.join("fixture-turn.json"),
        r#"{"name":"Limited Codex","items":[],"answer":"Done.","running":{"seconds":600,"items":[{"id":"build","type":"commandExecution","command":"make","cwd":"/","status":"inProgress"}]}}"#,
    )
    .unwrap();
    chat.prompt(id, "Build it");
    eventually("the turn running", || handle.turn_state().running);
    chat.command(
        id,
        Command::SetPermissionMode {
            mode: "readOnly".into(),
        },
    );
    let conversation = chat.named(id);
    let row = format!("to-do:{conversation}");
    eventually("what is left being saved", || {
        chat.rows_saved().contains_key(&row)
    });
    let saved = chat.rows_saved();
    assert!(saved[&row].contains(r#""profile":{"id":"mine"}"#));
    assert_eq!(saved[&conversation], "readOnly");

    std::fs::write(home.join("fixture-turn.json"), answers).unwrap();
    let asked = chat.crashed(&chat.session(id), "after-the-crash", &saved, |_| {});
    let mut changes: Vec<_> = asked
        .iter()
        .filter_map(|asked| asked.strip_prefix("thread/settings/update "))
        .collect();
    // One that is slow to show the mode is asked for it again.
    changes.dedup();
    assert_eq!(changes, ["readOnly"]);
    // The resume itself named the profile.
    let audit = std::fs::read_to_string(home.join("fixture-goal-audit")).unwrap();
    let resumed = audit
        .lines()
        .rfind(|asked| asked.starts_with("thread/resume"));
    assert_eq!(resumed, Some("thread/resume mine"));
}

/// A goal that cagents paused only until the mode is there goes on after a
/// crash. One that anyone set since doesn't.
#[cfg(target_os = "linux")]
#[test]
fn a_goal_paused_for_a_mode_goes_on_in_the_next_process() {
    if isolated("host::agent_execution::continuation::tests::a_goal_paused_for_a_mode_goes_on_in_the_next_process").is_some() {
        return;
    }
    let mut chat = Limited::codex();
    let id = chat.chat.id;
    let home = chat.accounts.default.resolved_home().unwrap();
    std::fs::write(home.join("fixture-goals"), "").unwrap();
    let handle = chat.handle(id);
    eventually("Codex becoming ready", || handle.is_ready());
    chat.prompt(id, "Hello");
    eventually("the turn ending", || {
        handle.finished_at().is_some() && handle.is_idle()
    });
    chat.choose_mode(id, "readOnly");
    let conversation = chat.named(id);
    let session = chat.session(id);
    for (created, boot, goes_on) in [(8, "another-goal", false), (7, "the-same-goal", true)] {
        let mut saved = chat.rows_saved();
        saved.insert(conversation.clone(), "readOnly".into());
        saved.insert(
            format!("to-do:{conversation}"),
            format!(
                r#"{{"goal":{{"createdAt":{created},"objective":"Fix the build"}},"profile":null}}"#
            ),
        );
        let asked = chat.crashed(&session, boot, &saved, |home| {
            pause_goal(home, &conversation);
        });
        let set = asked.iter().any(|asked| asked == "thread/goal/set active");
        assert_eq!(set, goes_on, "{asked:?}");
    }
}

/// Codex goes on with an active goal by itself as soon as its thread is back,
/// so that waits until the thread has the narrower mode the chat is owed.
#[cfg(target_os = "linux")]
#[test]
fn an_active_goal_goes_on_only_in_the_mode_the_reopened_chat_is_owed() {
    if isolated("host::agent_execution::continuation::tests::an_active_goal_goes_on_only_in_the_mode_the_reopened_chat_is_owed").is_some() {
        return;
    }
    let mut chat = Limited::codex();
    let id = chat.chat.id;
    let home = chat.accounts.default.resolved_home().unwrap();
    std::fs::write(home.join("fixture-goals"), "").unwrap();
    let handle = chat.handle(id);
    eventually("Codex becoming ready", || handle.is_ready());
    chat.prompt(id, "Hello");
    eventually("the turn ending", || {
        handle.finished_at().is_some() && handle.is_idle()
    });
    assert_eq!(chat.mode(id).as_deref(), Some("workspaceWrite"));
    let conversation = chat.named(id);
    let session = chat.session(id);
    let mut saved = chat.rows_saved();
    saved.insert(conversation.clone(), "readOnly".into());

    chat.reboot_into("with-an-active-goal");
    let modes = chat.host.services().owed_modes();
    with_registry(&chat.host, |registry| {
        registry.save_owed_modes(&saved)?;
        modes.start_again(registry);
        Ok(())
    })
    .unwrap();
    save_goal(&home, &conversation, "active");
    let audit = home.join("fixture-goal-audit");
    std::fs::write(&audit, "").unwrap();
    let opened = chat.opened_from_before(&session);
    let asked = || std::fs::read_to_string(&audit).unwrap();
    eventually("the goal going on", || {
        asked().contains("thread/goal/set active")
    });
    chat.settles_in_its_mode(opened);

    // The thread has the mode from the resume itself, or from a change before
    // the goal goes on. Nothing changes it afterwards.
    assert_eq!(chat.mode(opened).as_deref(), Some("readOnly"));
    let asked = asked();
    let asked: Vec<_> = asked.lines().collect();
    let [
        "thread/goal/set paused",
        "thread/resume",
        between @ ..,
        "thread/goal/set active",
    ] = &asked[..]
    else {
        panic!("{asked:?}");
    };
    assert!(
        between
            .iter()
            .all(|asked| *asked == "thread/settings/update readOnly"),
        "{asked:?}"
    );
}

/// Has Codex in `home` keep a paused goal of `conversation`, set at 7.
#[cfg(target_os = "linux")]
fn pause_goal(home: &Path, conversation: &str) {
    save_goal(home, conversation, "paused");
}

/// Has Codex in `home` keep a goal of `conversation`, set at 7, in `status`.
#[cfg(target_os = "linux")]
fn save_goal(home: &Path, conversation: &str, status: &str) {
    let kept = file_named(&home.join("sessions"), &format!("turn-{conversation}.json"));
    let text = std::fs::read_to_string(&kept).unwrap();
    let mut state: serde_json::Value = serde_json::from_str(&text).unwrap();
    state["goal"] = serde_json::json!({
        "threadId": conversation, "objective": "Fix the build", "status": status,
        "tokenBudget": null, "tokensUsed": 0, "timeUsedSeconds": 0,
        "createdAt": 7, "updatedAt": 7,
    });
    std::fs::write(kept, state.to_string()).unwrap();
}

/// Codex in `home` records that it gave the thread `conversation` Read only.
#[cfg(target_os = "linux")]
fn record_read_only(home: &Path, conversation: &str, at: &str) {
    let applied = serde_json::json!({
        "timestamp": at, "type": "event_msg", "payload": {
            "type": "thread_settings_applied", "thread_id": conversation, "thread_settings": {
                "approval_policy": "on-request", "sandbox_policy": {"type": "read-only"},
            },
        },
    });
    record(home, conversation, &applied.to_string());
}

/// Codex in `home` records that `conversation` was given `sandbox` with an
/// approval policy that no mode stands for.
#[cfg(target_os = "linux")]
fn record_granular(home: &Path, conversation: &str, sandbox: &str) {
    let applied = serde_json::json!({
        "timestamp": "2099-01-01T00:00:00.000Z", "type": "event_msg", "payload": {
            "type": "thread_settings_applied", "thread_id": conversation, "thread_settings": {
                "approval_policy": {"granular": {}}, "sandbox_policy": {"type": sandbox},
            },
        },
    });
    record(home, conversation, &applied.to_string());
}

/// Codex in `home` opens a thread again in the permissions of its configuration,
/// whichever it is asked for or had last.
#[cfg(target_os = "linux")]
fn ignore_resumes(home: &Path) {
    let path = home.join("fixture-permissions.json");
    let text = std::fs::read_to_string(&path).unwrap();
    let mut permissions: serde_json::Value = serde_json::from_str(&text).unwrap();
    permissions["ignoresResume"] = true.into();
    permissions["forgetsPermissions"] = true.into();
    std::fs::write(path, permissions.to_string()).unwrap();
}

#[cfg(target_os = "linux")]
fn record(home: &Path, conversation: &str, line: &str) {
    use std::io::Write as _;
    let kept = file_named(&home.join("sessions"), &format!("-{conversation}.jsonl"));
    let mut kept = std::fs::OpenOptions::new().append(true).open(kept).unwrap();
    writeln!(kept, "{line}").unwrap();
}

/// A mode that allows less and was chosen outside cagents since isn't widened
/// to the one kept. Where that was chosen last, or the record can't be read, it
/// is given as ever.
#[cfg(target_os = "linux")]
#[test]
fn a_mode_narrowed_outside_cagents_since_stays_and_the_one_kept_is_offered() {
    if isolated("host::agent_execution::continuation::tests::a_mode_narrowed_outside_cagents_since_stays_and_the_one_kept_is_offered").is_some() {
        return;
    }
    let mut chat = Limited::codex_launched(&[], CODEX_FULL_ACCESS_CONFIG);
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("Codex becoming ready", || handle.is_ready());
    chat.prompt(id, "Hello");
    eventually("the turn ending", || {
        handle.finished_at().is_some() && handle.is_idle()
    });
    chat.choose_mode(id, "workspaceWrite");
    let conversation = chat.named(id);
    let session = chat.session(id);
    let known = format!("known:{conversation}");
    let saved = chat.rows_saved();
    assert_eq!(saved[&conversation], "workspaceWrite");
    assert!(saved.contains_key(&known), "the choice is dated");
    let home = chat.accounts.default.resolved_home().unwrap();
    let (before, since) = ("2020-01-01T00:00:00.000Z", "2099-01-01T00:00:00.000Z");
    for (boot, dated, recorded, narrower) in [
        ("chosen-last", true, Some(before), false),
        ("narrowed-since", true, Some(since), true),
        ("nobody-knows", false, Some(before), true),
        ("unreadable", false, None, false),
    ] {
        chat.reboot_into(boot);
        let modes = chat.host.services().owed_modes();
        with_registry(&chat.host, |registry| {
            let mut saved = saved.clone();
            if !dated {
                saved.remove(&known);
            }
            registry.save_owed_modes(&saved)?;
            modes.start_again(registry);
            Ok(())
        })
        .unwrap();
        match recorded {
            Some(at) => record_read_only(&home, &conversation, at),
            None => record(
                &home,
                &conversation,
                r#"{"type":"thread_settings_applied","#,
            ),
        }
        let has = if narrower {
            "readOnly"
        } else {
            "workspaceWrite"
        };
        // A window that only reads the chat meanwhile shows the same.
        let told = goes_on_with(&chat.host, &session).mode;
        assert_eq!(told.as_deref(), Some(has), "{boot}");
        let id = chat.opened_from_before(&session);
        chat.attach(id);
        chat.settles_in_its_mode(id);
        let handle = chat.handle(id);
        assert_eq!(chat.mode(id).as_deref(), Some(has), "{boot}");

        // What anyone sends goes at once, in that mode.
        let turns = handle.turn_state().generation;
        chat.prompt(id, "Go on");
        eventually("the turn ending", || {
            handle.turn_state().generation > turns && handle.is_idle()
        });
        chat.scan();
        assert_eq!(chat.mode(id).as_deref(), Some(has), "{boot}");
        let place = place(&chat.host, id).unwrap();
        assert_eq!(
            goes_on_with_less(&chat.host, &place, &handle).as_deref(),
            narrower.then_some(
                "This chat was last used with Read only, so it has that now. To go back to Workspace write, choose it."
            ),
            "{boot}"
        );
        if narrower {
            chat.choose_mode(id, "workspaceWrite");
            assert_eq!(goes_on_with_less(&chat.host, &place, &handle), None);
        }
    }
}

/// An attempt that opens a chat which waited holds its mode, so it looks at the
/// record before that. What it finds counts once, and is still said after.
#[cfg(target_os = "linux")]
#[test]
fn a_mode_narrowed_outside_cagents_while_a_chat_waits_counts_when_it_goes_on() {
    if isolated("host::agent_execution::continuation::tests::a_mode_narrowed_outside_cagents_while_a_chat_waits_counts_when_it_goes_on").is_some() {
        return;
    }
    let (mut chat, session, saved) = Limited::kept_in_workspace_write(CODEX_FULL_ACCESS_CONFIG);
    let conversation = session.launch.session_id.clone().unwrap();
    chat.reboot_into("narrowed-while-it-waits");
    let modes = chat.host.services().owed_modes();
    with_registry(&chat.host, |registry| {
        registry.save_owed_modes(&saved)?;
        modes.start_again(registry);
        Ok(())
    })
    .unwrap();
    let finds = |mode: &str| {
        let kept = Kept {
            permission_mode: Some(mode.into()),
            ..Kept::default()
        };
        narrowed_meanwhile(&chat.host, &session, &kept)
    };
    assert!(!finds("workspaceWrite"), "nobody changed it");
    let home = chat.accounts.default.resolved_home().unwrap();
    record_read_only(&home, &conversation, "2099-01-01T00:00:00.000Z");
    assert!(finds("workspaceWrite"));
    assert_eq!(modes.kept(&conversation).as_deref(), Some("readOnly"));
    assert!(!finds("readOnly"), "the next look goes on");

    let held = modes.hold(&conversation, Duration::ZERO).unwrap();
    let id = chat.opened_from_before(&session);
    drop(held);
    chat.settles_in_its_mode(id);
    assert_eq!(chat.mode(id).as_deref(), Some("readOnly"));
    let place = place(&chat.host, id).unwrap();
    let said = goes_on_with_less(&chat.host, &place, &chat.handle(id));
    assert_eq!(
        said,
        Some(chat::failure::mode_used_last(
            Provider::Codex,
            Some("readOnly"),
            "workspaceWrite"
        ))
    );
}

/// The record can take a while to read. Whoever opens the chat meanwhile finds
/// the narrower mode as well, and what the person chooses meanwhile is newer.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_opened_while_its_record_is_read_has_the_narrower_mode_too() {
    if isolated("host::agent_execution::continuation::tests::a_chat_opened_while_its_record_is_read_has_the_narrower_mode_too").is_some() {
        return;
    }
    let (mut chat, session, saved) = Limited::kept_in_workspace_write(CODEX_FULL_ACCESS_CONFIG);
    let conversation = session.launch.session_id.clone().unwrap();
    chat.reboot_into("opened-while-it-is-read");
    let home = chat.accounts.default.resolved_home().unwrap();
    record_read_only(&home, &conversation, "2099-01-01T00:00:00.000Z");
    let modes = chat.host.services().owed_modes();
    let wide = || Some("workspaceWrite".to_owned());
    let finds = |meanwhile: Box<dyn FnOnce()>| {
        with_registry(&chat.host, |registry| {
            registry.save_owed_modes(&saved)?;
            modes.start_again(registry);
            Ok(())
        })
        .unwrap();
        BEFORE_A_NARROWER_MODE_COUNTS.set(Some(meanwhile));
        let kept = Kept {
            permission_mode: wide(),
            ..Kept::default()
        };
        let found = narrowed_meanwhile(&chat.host, &session, &kept);
        assert!(BEFORE_A_NARROWER_MODE_COUNTS.take().is_none());
        found
    };

    let (host, opened) = (Arc::clone(&chat.host), session.clone());
    let (named, noted) = (conversation.clone(), Arc::clone(&modes));
    assert!(finds(Box::new(move || {
        narrowed_elsewhere(&host, &opened, &opened.launch, wide());
        opens(&host, &opened, None);
        assert_eq!(noted.kept(&named).as_deref(), Some("readOnly"));
    })));
    assert_eq!(modes.kept(&conversation).as_deref(), Some("readOnly"));

    // A last look finds that its process ended, before it was narrowed.
    let (named, looked) = (conversation.clone(), Arc::clone(&modes));
    assert!(finds(Box::new(move || looked.knows(&named, now()))));
    assert_eq!(modes.kept(&conversation).as_deref(), Some("readOnly"));

    // The record says when to the millisecond, as Codex does.
    let narrowed = jiff::Timestamp::from_millisecond(now().try_into().unwrap()).unwrap();
    record_read_only(&home, &conversation, &narrowed.to_string());
    let (named, chosen) = (conversation.clone(), Arc::clone(&modes));
    assert!(!finds(Box::new(move || {
        let held = chosen.hold(&named, Duration::ZERO).unwrap();
        held.note_choice(wide());
    })));
    assert_eq!(modes.kept(&conversation).as_deref(), Some("workspaceWrite"));
}

/// An update notes until when the service knew the mode of each chat. One whose
/// process had ended before can have gone on elsewhere in a narrower one since.
#[cfg(target_os = "linux")]
#[test]
fn a_mode_narrowed_outside_cagents_before_an_update_counts_after_it() {
    if isolated("host::agent_execution::continuation::tests::a_mode_narrowed_outside_cagents_before_an_update_counts_after_it").is_some() {
        return;
    }
    let (mut chat, session, _) = Limited::kept_in_workspace_write(CODEX_FULL_ACCESS_CONFIG);
    let conversation = session.launch.session_id.clone().unwrap();
    let home = chat.accounts.default.resolved_home().unwrap();
    record_read_only(&home, &conversation, "2021-01-01T00:00:00.000Z");
    let narrowed = 1_609_459_200_000;
    for (boot, known_until, mode) in [
        ("narrowed-since", Some(narrowed - 1), "readOnly"),
        ("narrowed-before", Some(narrowed), "workspaceWrite"),
        ("nobody-knows", None, "readOnly"),
    ] {
        chat.reboot_into(boot);
        let modes = chat.host.services().owed_modes();
        with_registry(&chat.host, |registry| {
            registry.save_owed_modes(&Default::default())?;
            modes.start_again(registry);
            Ok(())
        })
        .unwrap();
        let had = crate::update::EndedMode {
            chat: session.id,
            provider: Provider::Codex,
            conversation: Some(conversation.clone()),
            mode: "workspaceWrite".into(),
            as_launched: false,
            known_until,
        };
        owe_modes_had(&chat.host, &[had]).unwrap();
        assert_eq!(modes.kept(&conversation).as_deref(), Some("workspaceWrite"));
        let kept = Kept {
            permission_mode: Some("workspaceWrite".into()),
            ..Kept::default()
        };
        let narrower = narrowed_meanwhile(&chat.host, &session, &kept);
        assert_eq!(narrower, mode == "readOnly", "{boot}");
        assert_eq!(modes.kept(&conversation).as_deref(), Some(mode), "{boot}");
    }
}

/// The record names a narrower mode dated later, which shows whether it was
/// read.
#[cfg(target_os = "linux")]
#[test]
fn a_record_not_written_since_the_mode_was_known_is_not_read() {
    if isolated("host::agent_execution::continuation::tests::a_record_not_written_since_the_mode_was_known_is_not_read").is_some() {
        return;
    }
    let (mut chat, session, saved) = Limited::kept_in_workspace_write(CODEX_FULL_ACCESS_CONFIG);
    let conversation = session.launch.session_id.clone().unwrap();
    chat.reboot_into("not-written-since");
    let modes = chat.host.services().owed_modes();
    with_registry(&chat.host, |registry| {
        registry.save_owed_modes(&saved)?;
        modes.start_again(registry);
        Ok(())
    })
    .unwrap();
    let home = chat.accounts.default.resolved_home().unwrap();
    record_read_only(&home, &conversation, "2099-01-01T00:00:00.000Z");
    let rollout = file_named(&home.join("sessions"), &format!("-{conversation}.jsonl"));
    let known = std::time::UNIX_EPOCH + Duration::from_millis(modes.known(&conversation));
    let kept = Kept {
        permission_mode: Some("workspaceWrite".into()),
        ..Kept::default()
    };
    for (written, read) in [(known - Duration::from_millis(1), false), (known, true)] {
        let file = std::fs::File::options().write(true).open(&rollout);
        file.unwrap().set_modified(written).unwrap();
        assert_eq!(narrowed_meanwhile(&chat.host, &session, &kept), read);
    }
}

/// Nobody else can give a chat its mode while an attempt opens it. Where Codex
/// opens it with more than the most it may have, it is given that, though no
/// mode stands for what it opened in.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_opened_with_more_than_the_most_it_may_have_is_given_that() {
    if isolated("host::agent_execution::continuation::tests::a_chat_opened_with_more_than_the_most_it_may_have_is_given_that").is_some() {
        return;
    }
    restores_the_most_it_may_have("danger-full-access", true);
}

/// Nor is it given that where it opens with less.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_opened_with_less_than_the_most_it_may_have_keeps_that() {
    if isolated("host::agent_execution::continuation::tests::a_chat_opened_with_less_than_the_most_it_may_have_keeps_that").is_some() {
        return;
    }
    restores_the_most_it_may_have("read-only", false);
}

/// An attempt opens a chat, which may have no more than Workspace write, after
/// it was given `sandbox` elsewhere, with approvals that no mode stands for.
/// Codex opens it in more only where it ignores what it is asked for.
#[cfg(target_os = "linux")]
fn restores_the_most_it_may_have(sandbox: &str, has_more: bool) {
    let permissions = r#"{"approvalPolicy":{"granular":{}},"sandbox":{"type":"dangerFullAccess"}}"#;
    let (mut chat, session, saved) = Limited::kept_in_workspace_write(permissions);
    let conversation = session.launch.session_id.clone().unwrap();
    chat.reboot_into("opened-by-an-attempt");
    let modes = chat.host.services().owed_modes();
    with_registry(&chat.host, |registry| {
        registry.save_owed_modes(&saved)?;
        modes.start_again(registry);
        Ok(())
    })
    .unwrap();
    let offer = owed_modes::Offer {
        instead: None,
        mode: "workspaceWrite".into(),
    };
    let held = modes.hold(&conversation, Duration::ZERO).unwrap();
    held.offer(offer);
    drop(held);
    let home = chat.accounts.default.resolved_home().unwrap();
    record_granular(&home, &conversation, sandbox);
    if has_more {
        ignore_resumes(&home);
    }
    let audit = home.join("fixture-goal-audit");
    std::fs::write(&audit, "").unwrap();

    let held = modes.hold(&conversation, Duration::ZERO);
    assert!(held.is_some());
    let id = chat.opened_from_before(&session);
    let handle = chat.handle(id);
    eventually("Codex becoming ready", || handle.is_ready());
    if !has_more {
        assert_eq!(handle.permission_mode(), None, "no mode stands for it");
    }
    let courier = chat.continuations();
    let wait = LimitWait::new(
        Lineage(id),
        chat.session(id),
        None,
        now(),
        None,
        Kept::default(),
        None,
    );
    let begin = Begin {
        wait: wait.clone(),
        live: None,
        original: false,
        limit: None,
        pressed: false,
        reread: false,
        not_before: 0,
        pick: None,
        saved: false,
    };
    let attempt = Attempt {
        host: &chat.host,
        continuations: courier.continuations(),
        chat: id,
        turn: None,
        wait,
        begin: &begin,
        first: None,
        reopened: None,
        mode: held,
    };
    assert_eq!(attempt.restore(id, &handle, &Kept::default()), Ok(true));
    let has = has_more.then_some("workspaceWrite");
    // Codex has a mode a moment before the chat shows it.
    eventually("the chat showing its mode", || {
        handle.permission_mode().as_deref() == has
    });
    let asked = std::fs::read_to_string(audit).unwrap();
    let mut asked = asked.lines();
    let given = asked.any(|asked| asked == "thread/settings/update workspaceWrite");
    assert_eq!(given, has_more);
    assert_eq!(modes.most(&conversation).as_deref(), Some("workspaceWrite"));
}

/// The goal waits for the mode the chat is to have, which is the narrower one
/// then.
#[cfg(target_os = "linux")]
#[test]
fn a_paused_goal_goes_on_in_the_mode_chosen_outside_cagents() {
    if isolated("host::agent_execution::continuation::tests::a_paused_goal_goes_on_in_the_mode_chosen_outside_cagents").is_some() {
        return;
    }
    let mut chat = Limited::codex_launched(&[], CODEX_FULL_ACCESS_CONFIG);
    let id = chat.chat.id;
    let home = chat.accounts.default.resolved_home().unwrap();
    std::fs::write(home.join("fixture-goals"), "").unwrap();
    let handle = chat.handle(id);
    eventually("Codex becoming ready", || handle.is_ready());
    chat.prompt(id, "Hello");
    eventually("the turn ending", || {
        handle.finished_at().is_some() && handle.is_idle()
    });
    chat.choose_mode(id, "workspaceWrite");
    let conversation = chat.named(id);
    let mut saved = chat.rows_saved();
    saved.insert(
        format!("to-do:{conversation}"),
        r#"{"goal":{"createdAt":7,"objective":"Fix the build"},"profile":null}"#.into(),
    );
    let session = chat.session(id);
    let asked = chat.crashed(&session, "narrowed-since", &saved, |home| {
        pause_goal(home, &conversation);
        record_read_only(home, &conversation, "2099-01-01T00:00:00.000Z");
    });
    let set = asked.iter().any(|asked| asked == "thread/goal/set active");
    assert!(set, "{asked:?}");
    let modes = chat.host.services().owed_modes();
    assert_eq!(modes.kept(&conversation).as_deref(), Some("readOnly"));
}

#[cfg(target_os = "linux")]
impl Limited {
    /// A chat in Workspace write, where Codex opens it again in `permissions`
    /// unless it is asked for others. With what is saved of it.
    fn kept_in_workspace_write(
        permissions: &str,
    ) -> (
        Self,
        chat::Session,
        std::collections::BTreeMap<String, String>,
    ) {
        let chat = Self::codex_launched(&[], CODEX_FULL_ACCESS_CONFIG);
        let id = chat.chat.id;
        let home = chat.accounts.default.resolved_home().unwrap();
        std::fs::write(home.join("fixture-goals"), "").unwrap();
        let handle = chat.handle(id);
        eventually("Codex becoming ready", || handle.is_ready());
        chat.prompt(id, "Hello");
        eventually("the turn ending", || {
            handle.finished_at().is_some() && handle.is_idle()
        });
        chat.choose_mode(id, "workspaceWrite");
        let mut opens: serde_json::Value = serde_json::from_str(permissions).unwrap();
        opens["forgetsPermissions"] = true.into();
        std::fs::write(home.join("fixture-permissions.json"), opens.to_string()).unwrap();
        let session = chat.session(id);
        let saved = chat.rows_saved();
        assert_eq!(saved[&chat.named(id)], "workspaceWrite");
        (chat, session, saved)
    }

    /// The chat that is open now.
    fn open_now(&self) -> TerminalId {
        let state = self.host.lock().unwrap();
        let mut chats = state.chats.iter();
        let open = chats.find(|(_, record)| !record.handle().is_completed());
        *open.unwrap().0
    }
}

/// No mode stands for what the record names, so nothing says what to ask Codex
/// for. It never goes on in more than the mode kept.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_given_permissions_of_its_own_elsewhere_gets_no_more_than_the_mode_kept() {
    if isolated("host::agent_execution::continuation::tests::a_chat_given_permissions_of_its_own_elsewhere_gets_no_more_than_the_mode_kept").is_some() {
        return;
    }
    opens_after_permissions_were_chosen("danger-full-access", true);
}

/// Nor is it asked for that mode where it has less by itself, and a goal goes on.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_given_permissions_of_its_own_elsewhere_keeps_them_where_they_allow_less() {
    if isolated("host::agent_execution::continuation::tests::a_chat_given_permissions_of_its_own_elsewhere_keeps_them_where_they_allow_less").is_some() {
        return;
    }
    opens_after_permissions_were_chosen("read-only", false);
}

/// A chat kept in Workspace write is opened after it was given `sandbox`
/// elsewhere, with approvals that no mode stands for. Codex is asked to change to
/// that mode only where it opened the chat in more, as it does where it ignores
/// what it is asked for.
#[cfg(target_os = "linux")]
fn opens_after_permissions_were_chosen(sandbox: &str, has_more: bool) {
    let (mut chat, session, mut saved) = Limited::kept_in_workspace_write(CODEX_FULL_ACCESS_CONFIG);
    let conversation = session.launch.session_id.clone().unwrap();
    saved.insert(
        format!("to-do:{conversation}"),
        r#"{"goal":{"createdAt":7,"objective":"Fix the build"},"profile":null}"#.into(),
    );
    let asked = chat.crashed(&session, "permissions-chosen", &saved, |home| {
        pause_goal(home, &conversation);
        record_granular(home, &conversation, sandbox);
        if has_more {
            ignore_resumes(home);
        }
    });
    let position = |wanted: &str| asked.iter().position(|asked| asked == wanted);
    let mode = position("thread/settings/update workspaceWrite");
    let goal = position("thread/goal/set active");
    assert!(goal.is_some() && mode < goal, "{asked:?}");
    assert_eq!(mode.is_some(), has_more, "{asked:?}");

    let id = chat.open_now();
    let handle = chat.handle(id);
    let place = place(&chat.host, id).unwrap();
    let has = has_more.then_some("workspaceWrite");
    // Codex has a mode a moment before the chat shows it.
    eventually("the chat showing its mode", || {
        chat.mode(id).as_deref() == has
    });
    assert_eq!(
        goes_on_with_less(&chat.host, &place, &handle),
        (!has_more).then(|| chat::failure::mode_used_last(Provider::Codex, None, "workspaceWrite"))
    );
    // The next daemon doesn't let it have more either.
    owed_modes::save(&chat.host).unwrap();
    let modes = chat.host.services().owed_modes();
    with_registry(&chat.host, |registry| {
        modes.start_again(registry);
        Ok(())
    })
    .unwrap();
    assert_eq!(modes.kept(&conversation).as_deref(), Some("workspaceWrite"));
    // Once it had the mode, it no longer matters whether that is only the most.
    assert!(has_more || modes.is_most(&conversation));
}

/// Codex doesn't take the narrower mode its own record names, and opened the
/// chat in full access. So the mode kept is still owed, and what is sent waits
/// for that.
#[cfg(target_os = "linux")]
#[test]
fn a_narrower_mode_from_elsewhere_that_codex_refuses_leaves_the_one_kept_owed() {
    if isolated("host::agent_execution::continuation::tests::a_narrower_mode_from_elsewhere_that_codex_refuses_leaves_the_one_kept_owed").is_some() {
        return;
    }
    let (mut chat, session, saved) = Limited::kept_in_workspace_write(CODEX_FULL_ACCESS_CONFIG);
    let conversation = session.launch.session_id.clone().unwrap();
    let home = chat.accounts.default.resolved_home().unwrap();
    chat.reboot_into("refused");
    let modes = chat.host.services().owed_modes();
    with_registry(&chat.host, |registry| {
        registry.save_owed_modes(&saved)?;
        modes.start_again(registry);
        Ok(())
    })
    .unwrap();
    record_read_only(&home, &conversation, "2099-01-01T00:00:00.000Z");
    let refuses = home.join("fixture-mode-updates");
    std::fs::write(&refuses, "refused").unwrap();
    ignore_resumes(&home);
    let id = chat.opened_from_before(&session);
    chat.attach(id);
    let handle = chat.handle(id);
    eventually("the one kept being owed", || {
        chat.scan();
        modes.get(&conversation).as_deref() == Some("workspaceWrite")
    });
    let turns = handle.turn_state().generation;
    let place = place(&chat.host, id).unwrap();
    assert_eq!(chat.mode(id), None, "full access is nobody's choice");
    assert_eq!(goes_on_with_less(&chat.host, &place, &handle), None);
    let now = Instant::now();
    let sent = restored(
        &chat.host,
        id,
        &handle,
        now,
        now + Duration::from_secs(1),
        false,
    );
    assert!(sent.is_err(), "nothing goes out in full access");
    assert_eq!(handle.turn_state().generation, turns);

    std::fs::remove_file(refuses).unwrap();
    chat.prompt(id, "Go on");
    eventually("the turn ending", || {
        handle.turn_state().generation > turns && handle.is_idle()
    });
    assert_eq!(chat.mode(id).as_deref(), Some("workspaceWrite"));
}

/// Whether Codex refused the mode or stayed silent, the fork's own process gives
/// it that, also after a crash and where Codex opens it in another, and only
/// then has its goal go on.
#[cfg(target_os = "linux")]
#[test]
fn a_fork_gets_its_mode_before_its_goal_goes_on() {
    if isolated(
        "host::agent_execution::continuation::tests::a_fork_gets_its_mode_before_its_goal_goes_on",
    )
    .is_some()
    {
        return;
    }
    let mut chat = Limited::codex();
    let id = chat.chat.id;
    let home = chat.accounts.default.resolved_home().unwrap();
    std::fs::write(home.join("fixture-goals"), "").unwrap();
    let handle = chat.handle(id);
    eventually("Codex becoming ready", || handle.is_ready());
    chat.prompt(id, "Hello");
    eventually("the turn ending", || {
        handle.finished_at().is_some() && handle.is_idle()
    });
    let conversation = chat.named(id);
    let session = chat.session(id);
    // The conversation stands for the fork.
    let mut fork = chat::ForkMade {
        id: conversation.clone(),
        permission_mode: Some("readOnly".into()),
        confirmed: false,
        left_to_do: r#"{"goal":{"createdAt":7,"objective":"Fix the build"},"profile":null}"#.into(),
    };
    fork_made(&chat.host, &fork);
    let saved = chat.rows_saved();
    assert_eq!(saved[&conversation], "readOnly");
    let asked = chat.crashed(&session, "the-fork-opens", &saved, |home| {
        pause_goal(home, &conversation);
        ignore_resumes(home);
    });
    let position = |wanted: &str| asked.iter().position(|asked| asked.starts_with(wanted));
    let mode = position("thread/settings/update readOnly").unwrap();
    let goal = position("thread/goal/set active").unwrap();
    assert!(mode < goal, "{asked:?}");

    // The chat it was made from has permissions that no mode stands for.
    fork.permission_mode = None;
    fork.left_to_do = String::new();
    fork_made(&chat.host, &fork);
    let id = chat.open_now();
    chat.attach(id);
    chat.settles_in_its_mode(id);
    assert_eq!(chat.mode(id).as_deref(), Some("readOnly"));
    let handle = chat.handle(id);
    let place = place(&chat.host, id).unwrap();
    assert_eq!(
        goes_on_with_less(&chat.host, &place, &handle).as_deref(),
        Some(chat::failure::FORK_WITH_LESS)
    );
    // Codex takes no other mode while a turn of the goal runs.
    eventually("the goal being done", || {
        handle.snapshot(None).is_some_and(|shown| {
            shown.items.iter().any(|item| {
                matches!(&item.content, chat::ItemContent::Text { text, .. } if text == "Goal done.")
            })
        })
    });
    chat.choose_mode(id, "workspaceWrite");
    assert_eq!(goes_on_with_less(&chat.host, &place, &handle), None);
}

/// The chat is in read only again, and was in full access at the turn that its
/// fork goes back to.
#[cfg(target_os = "linux")]
#[test]
fn a_fork_of_a_turn_in_full_access_stays_in_read_only() {
    if isolated("host::agent_execution::continuation::tests::a_fork_of_a_turn_in_full_access_stays_in_read_only").is_some() {
        return;
    }
    opens_a_fork("readOnly", "never", "danger-full-access");
}

/// Nor does a turn in read only that was copied narrow it.
#[cfg(target_os = "linux")]
#[test]
fn a_fork_of_a_turn_in_read_only_stays_in_workspace_write() {
    if isolated("host::agent_execution::continuation::tests::a_fork_of_a_turn_in_read_only_stays_in_workspace_write").is_some() {
        return;
    }
    opens_a_fork("workspaceWrite", "on-request", "read-only");
}

/// A chat in `mode` was forked at a turn that had `approval` and `sandbox`, and
/// the daemon ended before the fork was opened. Codex would open it in full access
/// if it weren't asked for less.
#[cfg(target_os = "linux")]
fn opens_a_fork(mode: &str, approval: &str, sandbox: &str) {
    let (mut chat, session, _) = Limited::kept_in_workspace_write(CODEX_FULL_ACCESS_CONFIG);
    // The conversation stands for the fork.
    let conversation = session.launch.session_id.clone().unwrap();
    let fork = chat::ForkMade {
        id: conversation.clone(),
        permission_mode: Some(mode.into()),
        confirmed: true,
        left_to_do: String::new(),
    };
    fork_made(&chat.host, &fork);
    let known = format!("known:{conversation}");
    let mut saved = chat.rows_saved();
    // Of a fork nothing else is known.
    saved.retain(|row, _| *row == conversation || *row == known);
    assert_eq!(saved.len(), 2, "{saved:?}");
    let home = chat.accounts.default.resolved_home().unwrap();
    chat.reboot_into("before-the-fork-opens");
    let modes = chat.host.services().owed_modes();
    with_registry(&chat.host, |registry| {
        registry.save_owed_modes(&saved)?;
        modes.start_again(registry);
        Ok(())
    })
    .unwrap();
    // Codex copies what the chat had, and then records what the fork has. Only
    // their order tells that nobody chose that, as it dates all of it later.
    let parent = uuid::Uuid::new_v4().to_string();
    let rollout = file_named(&home.join("sessions"), &format!("-{conversation}.jsonl"));
    let text = std::fs::read_to_string(&rollout).unwrap();
    let (first, rest) = text.split_once('\n').unwrap();
    // Codex writes the kind of a record before its payload.
    let (kind, payload) = first.split_once(r#""payload":{"#).unwrap();
    let meta = format!(r#"{kind}"payload":{{"forked_from_id":"{parent}",{payload}"#);
    // What it copied is still the parent's.
    let own = |thread: &str| format!(r#""thread_id":"{thread}""#);
    let rest = rest.replace(&own(&conversation), &own(&parent));
    std::fs::write(&rollout, format!("{meta}\n{rest}")).unwrap();
    let settings =
        serde_json::json!({"approval_policy": approval, "sandbox_policy": {"type": sandbox}});
    let at = "2099-01-01T00:00:00.000Z";
    let mut turn = serde_json::json!({"timestamp": at, "type": "turn_context"});
    turn["payload"] = settings.clone();
    record(&home, &conversation, &turn.to_string());
    for thread in [&parent, &conversation] {
        let applied = serde_json::json!({
            "timestamp": at, "type": "event_msg", "payload": {
                "type": "thread_settings_applied", "thread_id": thread,
                "thread_settings": settings,
            },
        });
        record(&home, &conversation, &applied.to_string());
    }

    let id = chat.opened_from_before(&session);
    chat.attach(id);
    chat.settles_in_its_mode(id);
    assert_eq!(chat.mode(id).as_deref(), Some(mode));
    let handle = chat.handle(id);
    let turns = handle.turn_state().generation;
    chat.prompt(id, "Go on");
    eventually("the turn ending", || {
        handle.turn_state().generation > turns && handle.is_idle()
    });
    chat.scan();
    assert_eq!(chat.mode(id).as_deref(), Some(mode));
    let place = place(&chat.host, id).unwrap();
    assert_eq!(goes_on_with_less(&chat.host, &place, &handle), None);
}

/// Compared with what the process had, and not with what it was launched with,
/// it allows less. So the next one has it, though this one can't take it.
#[cfg(target_os = "linux")]
#[test]
fn a_narrower_mode_chosen_after_the_process_ended_counts_for_the_next_one() {
    if isolated("host::agent_execution::continuation::tests::a_narrower_mode_chosen_after_the_process_ended_counts_for_the_next_one").is_some() {
        return;
    }
    let reads = ["--ask-for-approval", "on-request", "--sandbox", "read-only"];
    let chat = Limited::codex_launched(&reads, CODEX_ASKS_CONFIG);
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("Codex becoming ready", || handle.is_ready());
    chat.prompt(id, "Hello");
    eventually("the turn ending", || {
        handle.finished_at().is_some() && handle.is_idle()
    });
    chat.choose_mode(id, "yolo");
    let conversation = chat.named(id);
    handle.close().unwrap();
    eventually("the process ending", || handle.is_completed());
    let choosing = choosing_mode(&chat.host, id, "workspaceWrite").unwrap();
    choosing.refused(&chat.host);
    let modes = chat.host.services().owed_modes();
    assert_eq!(modes.kept(&conversation).as_deref(), Some("workspaceWrite"));
}

/// A Codex chat started in Read only and widened to Workspace write keeps
/// Workspace write across a service restart and an update, even though its
/// saved launch arguments still name Read only.
#[cfg(target_os = "linux")]
#[test]
fn a_read_only_codex_chat_widened_to_workspace_write_keeps_it_across_restart_and_update() {
    if isolated("host::agent_execution::continuation::tests::a_read_only_codex_chat_widened_to_workspace_write_keeps_it_across_restart_and_update").is_some() {
        return;
    }
    let reads = ["--ask-for-approval", "on-request", "--sandbox", "read-only"];
    let read_only = r#"{"approvalPolicy":"on-request","sandbox":{"type":"readOnly"},"forgetsPermissions":true}"#;
    let mut chat = Limited::codex_launched(&reads, read_only);
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("Codex becoming ready", || handle.is_ready());
    assert_eq!(chat.mode(id).as_deref(), Some("readOnly"));
    chat.prompt(id, "Hello");
    eventually("the turn ending", || {
        handle.finished_at().is_some() && handle.is_idle()
    });
    chat.choose_mode(id, "workspaceWrite");
    let conversation = chat.named(id);
    eventually("the choice being saved", || {
        let next = owed_modes::OwedModes::default();
        with_registry(&chat.host, |registry| next.load(registry)).unwrap();
        next.chose(&conversation, |mode| mode == "workspaceWrite")
    });
    let session = chat.session(id);
    let home = chat.accounts.default.resolved_home().unwrap();

    // Codex records the mode change in its rollout; the launch still names
    // Read only and the fixture configuration still defaults to Read only.
    let applied = serde_json::json!({
        "timestamp": "2020-01-01T00:00:00.000Z", "type": "event_msg", "payload": {
            "type": "thread_settings_applied", "thread_id": &conversation, "thread_settings": {
                "approval_policy": "on-request", "sandbox_policy": {"type": "workspace-write"},
            },
        },
    });
    record(&home, &conversation, &applied.to_string());
    chat.reboot_into("after-restart");
    let reopened = chat.opened_from_before(&session);
    chat.attach(reopened);
    chat.settles_in_its_mode(reopened);
    assert_eq!(chat.mode(reopened).as_deref(), Some("workspaceWrite"));

    // Through an update, EndedMode notes Workspace write (as_launched = false)
    // and owe_modes_had saves it as owed; on reopen that wins over both the
    // Read only launch arguments and an older Read only rollout record.
    let snapshot = chat.handle(reopened).snapshot(None).unwrap();
    let current = chat.session(reopened);
    let mut hosted = crate::update::Hosted::default();
    hosted.note(None, &current, &snapshot);
    assert_eq!(hosted.modes.len(), 1);
    assert_eq!(hosted.modes[0].mode, "workspaceWrite");
    assert!(!hosted.modes[0].as_launched);
    let note = chat.root.join("hosted-read-only.json");
    std::fs::write(&note, serde_json::to_vec(&hosted).unwrap()).unwrap();
    record_read_only(&home, &conversation, "2020-01-01T00:00:01.000Z");
    chat.reboot_into("after-update");
    crate::host::update_recovery::continue_ended(&chat.host, &note).unwrap();
    assert_eq!(
        chat.mode_kept(&conversation).as_deref(),
        Some("workspaceWrite")
    );
    let updated = chat.opened_from_before(&current);
    chat.attach(updated);
    chat.settles_in_its_mode(updated);
    assert_eq!(chat.mode(updated).as_deref(), Some("workspaceWrite"));
}

/// The one file whose name ends in `name` somewhere in `directory`.
#[cfg(target_os = "linux")]
fn file_named(directory: &Path, name: &str) -> PathBuf {
    let mut left = vec![directory.to_owned()];
    while let Some(directory) = left.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                left.push(path);
            } else if path.to_string_lossy().ends_with(name) {
                return path;
            }
        }
    }
    panic!("no {name}");
}

/// An account that refuses full access doesn't take the chat over. The chat has
/// it as before on its own account, and on another that allows it.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_started_in_full_access_has_it_again_after_an_account_that_refuses_it() {
    if isolated("host::agent_execution::continuation::tests::a_chat_started_in_full_access_has_it_again_after_an_account_that_refuses_it").is_some() {
        return;
    }
    let chat = Limited::codex_launched(&[], CODEX_FULL_ACCESS_CONFIG);
    let third = chat.accounts.another();
    codex_answers(&third, CODEX_ASKS_CONFIG);
    chat.accounts.keep(&third, UsageStatus::Ok, 0.1);
    let refuses = chat.accounts.other.resolved_home().unwrap();
    std::fs::write(refuses.join("fixture-mode-updates"), "refused").unwrap();
    // Nor does it take the mode that is asked for as the thread is resumed.
    ignore_resumes(&refuses);
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("Codex becoming ready", || handle.is_ready());
    chat.prompt(id, "Hello");
    eventually("the turn ending", || {
        handle.finished_at().is_some() && handle.is_idle()
    });
    let session = chat.session(id);
    let refused = chat.switch_to(id, &chat.accounts.other).unwrap_err();
    let why = &refused.message;
    assert!(why.contains("refuses this permission mode"), "{refused:?}");

    let id = resume::reopen(&chat.host, &session, resume::Basis::Prompt)
        .unwrap()
        .session
        .id;
    chat.show(id);
    chat.settles_in_its_mode(id);
    assert_eq!(chat.mode(id).as_deref(), Some("yolo"));
    let last = chat.works_then_moves(id, &third);
    assert_eq!(chat.mode(last).as_deref(), Some("yolo"));
}

/// Codex confirms the thread before it answers to the mode, so its refusal can
/// come once the chat is open there.
#[cfg(target_os = "linux")]
#[test]
fn an_account_that_refuses_full_access_late_does_not_take_the_chat_over() {
    if isolated("host::agent_execution::continuation::tests::an_account_that_refuses_full_access_late_does_not_take_the_chat_over").is_some() {
        return;
    }
    let chat = Limited::codex_launched(&[], CODEX_FULL_ACCESS_CONFIG);
    let refuses = chat.accounts.other.resolved_home().unwrap();
    std::fs::write(refuses.join("fixture-mode-updates"), "refused late").unwrap();
    ignore_resumes(&refuses);
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("Codex becoming ready", || handle.is_ready());
    chat.prompt(id, "Hello");
    eventually("the turn ending", || {
        handle.finished_at().is_some() && handle.is_idle()
    });
    let refused = chat.switch_to(id, &chat.accounts.other).unwrap_err();
    let why = &refused.message;
    assert!(why.contains("refuses this permission mode"), "{refused:?}");
}

#[cfg(target_os = "linux")]
impl Limited {
    /// How often the chat says that it lost its permission mode.
    fn says_mode_lost(&self, chat: TerminalId) -> usize {
        let snapshot = self.handle(chat).snapshot(None).unwrap();
        let texts = snapshot
            .items
            .iter()
            .filter_map(|item| match &item.content {
                chat::ItemContent::Text { text, .. } => Some(text),
                _ => None,
            });
        texts
            .filter(|text| {
                text.starts_with("This chat changed accounts, and its permission mode is now")
            })
            .count()
    }
}

/// A version that kept nothing let the person widen it. Nobody is known to have
/// chosen that, so it doesn't go along, and the chat says so. That holds
/// nothing up.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_that_loses_a_mode_nobody_is_known_to_have_chosen_says_so_once() {
    if isolated("host::agent_execution::continuation::tests::a_chat_that_loses_a_mode_nobody_is_known_to_have_chosen_says_so_once").is_some() {
        return;
    }
    let chat = Limited::codex();
    let third = chat.accounts.another();
    codex_answers(&third, CODEX_ASKS_CONFIG);
    chat.accounts.keep(&third, UsageStatus::Ok, 0.1);
    let id = chat.chat.id;
    eventually("Codex becoming ready", || chat.handle(id).is_ready());
    // Else Codex's own record would tell.
    let home = chat.accounts.default.resolved_home().unwrap();
    std::fs::write(home.join("fixture-settings-unrecorded"), "").unwrap();
    chat.takes_mode_unseen("yolo");
    let second = chat.works_then_moves(id, &chat.accounts.other);
    assert_eq!(chat.mode(second).as_deref(), Some("workspaceWrite"));
    assert_eq!(chat.says_mode_lost(second), 1);
    assert_eq!(chat.handle(second).snapshot(None).unwrap().error, None);

    // It works on, and loses nothing on the next move.
    let last = chat.works_then_moves(second, &third);
    assert_eq!(chat.mode(last).as_deref(), Some("workspaceWrite"));
    assert_eq!(chat.says_mode_lost(last), 0);
}

/// Its thread can be given permissions since that no mode stands for. So a move
/// doesn't give it full access again.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_with_permissions_no_mode_stands_for_no_longer_counts_as_started_in_one() {
    if isolated("host::agent_execution::continuation::tests::a_chat_with_permissions_no_mode_stands_for_no_longer_counts_as_started_in_one").is_some() {
        return;
    }
    let mut chat = Limited::codex_launched(
        &[],
        r#"{"approvalPolicy":{"granular":{}},"sandbox":{"type":"workspaceWrite"}}"#,
    );
    chat.courier = None;
    let id = chat.chat.id;
    let handle = chat.handle(id);
    eventually("Codex taking messages", || handle.takes_courier());
    assert_eq!(chat.mode(id), None);
    let conversation = chat.named(id);
    let modes = chat.host.services().owed_modes();
    assert!(modes.starts(&conversation, "yolo"));
    assert!(modes.chose(&conversation, |mode| mode == "yolo"));
    last_look(&chat.host, id);
    assert!(!modes.chose(&conversation, |mode| mode == "yolo"));
}

/// What the person chose since is what counts, on either account.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_started_in_full_access_leaves_it_for_the_mode_chosen_since() {
    if isolated("host::agent_execution::continuation::tests::a_chat_started_in_full_access_leaves_it_for_the_mode_chosen_since").is_some() {
        return;
    }
    let chat = Limited::codex_launched(&[], CODEX_FULL_ACCESS_CONFIG);
    codex_answers(&chat.accounts.other, CODEX_FULL_ACCESS_CONFIG);
    chat.choose_mode(chat.chat.id, "readOnly");
    let second = chat.works_then_moves(chat.chat.id, &chat.accounts.other);
    assert_eq!(chat.mode(second).as_deref(), Some("readOnly"));
    let conversation = chat.named(second);
    let modes = chat.host.services().owed_modes();
    assert_eq!(modes.started_elsewhere(&conversation), None);
}

/// As an agent or an automation starts one. An update of cagents in between
/// changes nothing.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_launched_in_full_access_keeps_it_over_an_update_and_two_moves() {
    if isolated("host::agent_execution::continuation::tests::a_chat_launched_in_full_access_keeps_it_over_an_update_and_two_moves").is_some() {
        return;
    }
    let launched = [
        "--ask-for-approval",
        "never",
        "--sandbox",
        "danger-full-access",
    ];
    // Codex opens a new thread in what the launch names.
    let mut chat = Limited::codex_launched(&launched, CODEX_FULL_ACCESS_CONFIG);
    let third = chat.accounts.another();
    codex_answers(&third, CODEX_ASKS_CONFIG);
    chat.accounts.keep(&third, UsageStatus::Ok, 0.1);
    let id = chat.chat.id;
    chat.settles_in_its_mode(id);
    assert_eq!(chat.mode(id).as_deref(), Some("yolo"));
    chat.courier = None;
    let modes = chat.host.services().owed_modes();
    with_registry(&chat.host, |registry| {
        modes.start_again(registry);
        Ok(())
    })
    .unwrap();
    chat.host.lock().unwrap().chats[&id].set_start_mode(StartMode::Unknown);
    chat.courier = Some(Courier::start(&chat.host).unwrap());

    let second = chat.works_then_moves(id, &chat.accounts.other);
    assert_eq!(chat.mode(second).as_deref(), Some("yolo"));
    let last = chat.works_then_moves(second, &third);
    assert_eq!(chat.mode(last).as_deref(), Some("yolo"));
}

/// Codex can open a thread in a mode of its own configuration. That is never
/// given to the next process as if the person had chosen it.
#[test]
fn a_wider_mode_codex_opened_by_itself_is_not_carried() {
    use crate::host::state::{HostLock, HostState};
    let host: SharedHost = Arc::new(HostLock::new(HostState::new(
        crate::model::HostSessionProof {
            host_session_id: "carried".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        },
    )));
    let session = |provider, arguments: &[&str]| chat::Session {
        id: TerminalId::new(),
        owned_codex_listener: None,
        native_continuity: Default::default(),
        proof: None,
        terminal: None,
        launch: chat::Launch {
            provider,
            session_id: Some(uuid::Uuid::new_v4().to_string()),
            recipe: LaunchRecipe {
                program: "agent".into(),
                arguments: arguments.iter().map(|&argument| argument.into()).collect(),
                working_directory: "/project".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        },
    };
    let carried = |session: &chat::Session, mode: &str| {
        let shown = chat::Snapshot {
            permission_mode: Some(mode.into()),
            ..Default::default()
        };
        Kept::carried(&host, session, &shown).permission_mode
    };
    let launched = [
        "--ask-for-approval",
        "on-request",
        "--sandbox",
        "workspace-write",
    ];
    let codex = session(Provider::Codex, &launched);
    assert_eq!(carried(&codex, "yolo"), None);
    assert_eq!(
        carried(&codex, "workspaceWrite").as_deref(),
        Some("workspaceWrite"),
        "as launched"
    );
    assert_eq!(carried(&codex, "readOnly").as_deref(), Some("readOnly"));
    let mut unnamed = session(Provider::Codex, &[]);
    let home = tempfile::tempdir().unwrap();
    unnamed
        .launch
        .recipe
        .environment
        .insert("CODEX_HOME".into(), home.path().to_str().unwrap().into());
    assert_eq!(carried(&unnamed, "workspaceWrite"), None);
    assert_eq!(
        carried(&unnamed, "readOnly").as_deref(),
        Some("readOnly"),
        "the next account's configuration can allow more"
    );

    let modes = host.services().owed_modes();
    let conversation = conversation_of(&unnamed);
    let held = modes.hold(&conversation, Duration::ZERO).unwrap();
    held.note_choice(Some("workspaceWrite".into()));
    drop(held);
    assert_eq!(
        carried(&unnamed, "workspaceWrite").as_deref(),
        Some("workspaceWrite"),
        "the person chose it"
    );
    // Another daemon knows that only once a process had the mode.
    let database = home.path().join("registry.sqlite3");
    let mut registry = crate::host::model::Registry::at(&database).unwrap();
    let start_again = |registry: &mut crate::host::model::Registry| {
        modes.save(registry).unwrap();
        modes.start_again(registry);
    };
    start_again(&mut registry);
    assert_eq!(carried(&unnamed, "workspaceWrite"), None);
    let held = modes.hold(&conversation, Duration::ZERO).unwrap();
    held.confirms("workspaceWrite".into());
    drop(held);
    start_again(&mut registry);
    assert_eq!(
        carried(&unnamed, "workspaceWrite").as_deref(),
        Some("workspaceWrite"),
        "a process had what the person chose"
    );
    assert_eq!(carried(&unnamed, "yolo"), None, "nobody chose this one");
    // A process that ends in another mode, as a terminal can have it, ends
    // that choice.
    modes.ended_in(&conversation, |mode| mode == "workspaceWrite");
    assert!(modes.chose(&conversation, |mode| mode == "workspaceWrite"));
    modes.ended_in(&conversation, |mode| mode == "readOnly");
    assert_eq!(carried(&unnamed, "workspaceWrite"), None);

    // The person's own configuration is their choice as well.
    std::fs::write(
        home.path().join("config.toml"),
        "approval_policy = 'never'\nsandbox_mode = 'danger-full-access'",
    )
    .unwrap();
    assert_eq!(carried(&unnamed, "yolo").as_deref(), Some("yolo"));
    assert_eq!(carried(&codex, "yolo"), None, "its launch says otherwise");
    std::fs::remove_file(home.path().join("config.toml")).unwrap();

    // What is still owed goes ahead of what a process had.
    let held = modes.hold(&conversation, Duration::ZERO).unwrap();
    held.confirms("yolo".into());
    drop(held);
    modes.note(&conversation, Some("readOnly"));
    start_again(&mut registry);
    assert_eq!(
        carried(&unnamed, "workspaceWrite").as_deref(),
        Some("readOnly"),
        "it is still to get this one"
    );
    // The others start as launched, so what they show was chosen since.
    let claude = session(Provider::Claude, &[]);
    assert_eq!(
        carried(&claude, "acceptEdits").as_deref(),
        Some("acceptEdits")
    );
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

fn snapshot_sqlite(from: &Path, to: &Path) {
    let _ = std::fs::remove_file(to);
    let db = rusqlite::Connection::open(from).unwrap();
    db.execute("VACUUM INTO ?1", [to.to_str().unwrap()])
        .unwrap();
}

/// Fixture backing a hosted Claude conversation with a surviving `takes_once`
/// [`runtime::ScriptedHelper`] so tests can stop `Attempt::ask` at the exact
/// commit-before-send or post-admission instant and boot a fresh daemon on the
/// exact SQLite crash snapshot.
struct ScriptedAsking {
    host: SharedHost,
    db_path: PathBuf,
    root: PathBuf,
    accounts: Accounts,
    session: chat::Session,
    helper: runtime::ScriptedHelper,
    actor: uuid::Uuid,
}

impl ScriptedAsking {
    fn new() -> Self {
        let (host, _, db_path) = fixture();
        let root = db_path.parent().unwrap().to_owned();
        let accounts = Accounts::of(Provider::Claude);
        accounts.edit(|registry| {
            registry.set_label(&accounts.default, Some("Personal".into()));
            registry.set_label(&accounts.other, Some("Work".into()));
        });
        accounts.keep(&accounts.default, UsageStatus::Limited, 1.0);
        accounts.keep(&accounts.other, UsageStatus::Ok, 0.1);
        host.lock().unwrap().register_client(WINDOW);

        let mut recipe = LaunchRecipe {
            program: root.join("bin/claude").to_str().unwrap().into(),
            arguments: Vec::new(),
            working_directory: root.join("project").canonicalize().unwrap(),
            environment: [
                ("HOME", std::env::var("HOME").unwrap()),
                ("PATH", std::env::var("PATH").unwrap()),
                (AUTOMATIC_MARKER, "1".into()),
            ]
            .map(|(name, value)| (name.to_owned(), value))
            .into(),
            unset_environment: Default::default(),
        };
        accounts.other.bind_launch(&mut recipe).unwrap();

        let id = TerminalId::new();
        let proof = host.lock().unwrap().proof().clone();
        let session = chat::Session {
            id,
            owned_codex_listener: None,
            native_continuity: chat::NativeContinuity::RetainedClaudeActor {
                protocol: chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
            },
            proof: Some(proof),
            terminal: None,
            launch: chat::Launch {
                provider: Provider::Claude,
                session_id: Some(uuid::Uuid::new_v4().to_string()),
                recipe,
                draft_model: None,
            },
        };
        let (handle, helper) =
            runtime::Handle::fixture_scripted(&session, Err("fixture has no account".into()));
        let actor = handle.surviving_once_actor().expect("takes_once helper");
        let snapshot = Self::ready_snapshot(&session);
        helper.script.lock().unwrap().snapshot = Some(snapshot);

        Self::seed_pane(&host, &root, session.clone());
        Self::attach(&host, &session, handle, actor);
        Self {
            host,
            db_path,
            root,
            accounts,
            session,
            helper,
            actor,
        }
    }

    fn ready_snapshot(session: &chat::Session) -> chat::Snapshot {
        chat::Snapshot {
            ready: true,
            session_id: session.launch.session_id.clone(),
            selected_model: Some("opus".into()),
            permission_mode: Some("plan".into()),
            native_continuity: session.native_continuity.clone(),
            items: vec![Arc::new(chat::Item {
                started_at: None,
                id: "11111111-1111-4111-8111-111111111111:0".into(),
                role: chat::Role::User,
                content: chat::ItemContent::Text {
                    text: "Finish the task.".into(),
                    thinking: false,
                    phase: chat::Phase::default(),
                },
                at: None,
            })],
            ..Default::default()
        }
    }

    fn seed_pane(host: &SharedHost, root: &Path, session: chat::Session) {
        use crate::workspace_model::{
            ModelEdit,
            views::{Pane, Scope},
        };
        with_registry(host, |registry| {
            registry
                .apply(&ModelEdit::SeedView {
                    scope: Scope::Worktree {
                        repository: root.join("project"),
                        path: root.join("project"),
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

    fn attach(
        host: &SharedHost,
        session: &chat::Session,
        handle: runtime::Handle,
        instance: uuid::Uuid,
    ) {
        let mut state = host.lock().unwrap();
        let stream = crate::host::chat::presentation::ChatStream::shared(
            handle,
            instance,
            session,
            Default::default(),
            Default::default(),
        );
        state.chats.insert(
            session.id,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream,
            },
        );
    }

    fn lineage(&self) -> Lineage {
        Lineage(self.session.id)
    }

    fn point(&self) -> ResumePoint {
        ResumePoint::last_sent(Provider::Claude, &Self::ready_snapshot(&self.session))
            .expect("ready snapshot has a Claude resume point")
    }

    fn unsaid(&self) -> Unsaid {
        Unsaid {
            account: self.accounts.other.id(),
            moved: Moved {
                to: Some("Work".into()),
                from: Some("Personal".into()),
                left: Cause::Usage,
                back_ms: None,
                archived: false,
            },
            why: chat::CONTINUE_ON_ACCOUNT.into(),
            ended: 0,
        }
    }

    fn make_wait(&self, stopped_ms: u64, unsaid: Option<Unsaid>) -> LimitWait {
        let mut wait = LimitWait::new(
            self.lineage(),
            self.session.clone(),
            Some(self.accounts.other.id()),
            stopped_ms,
            Some(self.point()),
            Kept {
                model: Some("opus".into()),
                reasoning: None,
                permission_mode: Some("plan".into()),
            },
            None,
        );
        wait.mode_chosen = true;
        wait.unsaid = unsaid;
        wait
    }

    fn open_daemon(&self, db_path: &Path, adopt: bool) -> (SharedHost, Option<runtime::Handle>) {
        let registry = crate::host::model::Registry::at(db_path).unwrap();
        let mut state = crate::host::state::HostState::new(crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new(format!(
                "restart-{}",
                uuid::Uuid::new_v4()
            )),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: crate::model::HostIncarnation::new("incarnation-next"),
        });
        state.install_model(registry);
        state.register_client(WINDOW);
        let host: SharedHost = Arc::new(crate::host::state::HostLock::new(state));
        if adopt {
            let mut session = self.session.clone();
            session.proof = Some(host.lock().unwrap().proof().clone());
            let handle = runtime::Handle::fixture_scripted_reattach(
                &self.helper,
                &session,
                Err("fixture has no account".into()),
            );
            handle.refresh_retained_state().unwrap();
            Self::attach(&host, &session, handle.clone(), self.actor);
            (host, Some(handle))
        } else {
            (host, None)
        }
    }

    fn save_asking(host: &SharedHost, wait: LimitWait, actor: Option<uuid::Uuid>) -> LimitWait {
        with_registry(host, |registry| {
            let mut saved = registry.follow_limit_stop(wait)?;
            saved.begin_asking(actor);
            assert!(registry.change_limit_wait(&mut saved)?);
            Ok(saved)
        })
        .unwrap()
    }

    fn manual_courier(host: &SharedHost) -> mailbox::Handle {
        Courier::paused_for_test(host).unwrap()
    }

    fn wait_in(host: &SharedHost) -> Option<LimitWait> {
        with_registry(host, |registry| registry.limit_waits())
            .unwrap()
            .pop()
    }

    fn plan_in(host: &SharedHost, chat: TerminalId) -> Option<LimitWaitState> {
        plan(
            host,
            &LimitWaits {
                chats: vec![chat],
                change: None,
            },
        )
        .unwrap()
        .waits
        .pop()
        .map(|view| view.state)
    }
}

/// Real stop-at-the-instant crash before helper admission: Daemon #1 runs real
/// `Attempt::ask`, commits `WaitPhase::Asking` + `asking_actor` + `unsaid` to
/// SQLite, and stops before the surviving helper admits `"input"`. Fresh
/// Daemon #2 queries `taken_and_pending`, gets `([], [])`, resets
/// `Asking -> Waiting`, and sends the continuation prompt once with the
/// preserved `unsaid` move explanation and deterministic `Once` name.
#[test]
fn asking_crash_before_send_on_surviving_helper_recovers_and_preserves_unsaid() {
    if isolated(
        "host::agent_execution::continuation::tests::asking_crash_before_send_on_surviving_helper_recovers_and_preserves_unsaid",
    )
    .is_some()
    {
        return;
    }
    let fixture = ScriptedAsking::new();
    let stopped_ms = now() - 2_000;
    let expected_name = limit_wait_prompt_name(fixture.lineage(), stopped_ms);
    with_registry(&fixture.host, |registry| {
        registry.follow_limit_stop(fixture.make_wait(stopped_ms, Some(fixture.unsaid())))
    })
    .unwrap();

    // Pause Daemon #1 at the exact commit-before-send instant inside `Attempt::ask`.
    let held_input = fixture.helper.hold_next_input();
    let courier1 = ScriptedAsking::manual_courier(&fixture.host);
    let stepped = courier1.continuations().step_waits(
        &courier1,
        &fixture.host,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped, waits::Stepped::Begun));

    let decide = held_input
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .expect("real Attempt::ask must send continuation prompt to helper");

    let crash_db = fixture.root.join("asking-before-send-crash.sqlite3");
    snapshot_sqlite(&fixture.db_path, &crash_db);
    {
        let snapped = crate::host::model::Registry::at(&crash_db)
            .unwrap()
            .limit_wait(fixture.lineage())
            .unwrap()
            .expect("Asking wait must be committed on disk before helper admission");
        assert_eq!(snapped.phase, WaitPhase::Asking);
        assert_eq!(snapped.current_asking_actor(), Some(fixture.actor));
        assert!(
            snapped.unsaid.is_some(),
            "unsaid must remain persisted while asking a surviving takes_once helper"
        );
        let script = fixture.helper.script.lock().unwrap();
        assert!(script.idle_prompts.is_empty());
        assert!(script.taken_names.is_empty());
    }

    // Abort Daemon #1 cleanly without admitting the input on the helper.
    decide
        .send(Err("simulated crash before helper admission".into()))
        .unwrap();
    eventually("Daemon #1 attempt ends", || {
        !courier1.continuations().moving()
    });
    assert!(
        fixture
            .helper
            .script
            .lock()
            .unwrap()
            .idle_prompts
            .is_empty()
    );
    let reverted1 = ScriptedAsking::wait_in(&fixture.host).unwrap();
    assert_eq!(reverted1.phase, WaitPhase::Waiting);
    assert_eq!(reverted1.asking_actor, None);
    assert!(reverted1.unsaid.is_some());

    // Fresh Daemon #2 boots from the exact crash snapshot and adopts the
    // surviving helper.
    let (host2, _handle2) = fixture.open_daemon(&crash_db, true);
    let courier2 = ScriptedAsking::manual_courier(&host2);
    let stepped2 = courier2.continuations().step_waits(
        &courier2,
        &host2,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(
        matches!(stepped2, waits::Stepped::Begun),
        "Daemon #2 must recover Asking -> Waiting and immediately retry"
    );
    eventually("Daemon #2 recovery attempt finishes", || {
        !courier2.continuations().moving()
    });

    {
        let script = fixture.helper.script.lock().unwrap();
        assert_eq!(script.calls_of("taken_or_pending"), 1);
        assert_eq!(
            script.idle_prompts.len(),
            1,
            "recovered continuation must send exactly once"
        );
        assert_eq!(script.idle_prompts[0].0, vec![expected_name]);
        assert!(
            script.idle_prompts[0].1.contains("Continued on Work."),
            "recovered prompt must preserve unsaid move explanation: {:?}",
            script.idle_prompts[0].1
        );
    }
    assert!(
        ScriptedAsking::wait_in(&host2).is_none(),
        "recovered wait must be forgotten once asked"
    );
    let _ = crate::host::finish_chat_shutdown(&host2);
    let _ = crate::host::finish_chat_shutdown(&fixture.host);
}

/// Real crash after the surviving helper already admitted the continuation
/// prompt and before Daemon #1 could forget the wait: Daemon #2 sees `taken`,
/// refreshes retained state, forgets the wait cleanly, leaves the stale old
/// stop so it is never re-followed, never suppresses a newer turn, and also
/// settles `taken` (while failing closed on untaken) for a completed helper.
#[test]
fn asking_crash_after_helper_took_prompt_forgets_wait_without_refollowing_old_stop() {
    if isolated(
        "host::agent_execution::continuation::tests::asking_crash_after_helper_took_prompt_forgets_wait_without_refollowing_old_stop",
    )
    .is_some()
    {
        return;
    }
    let fixture = ScriptedAsking::new();
    let stopped_ms = now() - 2_000;
    let expected_name = limit_wait_prompt_name(fixture.lineage(), stopped_ms);
    with_registry(&fixture.host, |registry| {
        registry.follow_limit_stop(fixture.make_wait(stopped_ms, Some(fixture.unsaid())))
    })
    .unwrap();

    // Let the surviving helper admit the continuation prompt, then pause its
    // receipt before Daemon #1 can forget the wait.
    let held_input = fixture.helper.hold_next_input();
    let courier1 = ScriptedAsking::manual_courier(&fixture.host);
    let stepped = courier1.continuations().step_waits(
        &courier1,
        &fixture.host,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped, waits::Stepped::Begun));

    let decide = held_input
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .expect("real Attempt::ask must send continuation prompt");
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    decide.send(Ok(Some(release_rx))).unwrap();
    eventually("helper admitted continuation prompt", || {
        fixture.helper.script.lock().unwrap().idle_prompts.len() == 1
    });

    let crash_db = fixture.root.join("asking-after-send-crash.sqlite3");
    snapshot_sqlite(&fixture.db_path, &crash_db);
    {
        let snapped = crate::host::model::Registry::at(&crash_db)
            .unwrap()
            .limit_wait(fixture.lineage())
            .unwrap()
            .expect("Asking wait must still be on disk before Daemon #1 concludes");
        assert_eq!(snapped.phase, WaitPhase::Asking);
        assert_eq!(snapped.current_asking_actor(), Some(fixture.actor));
    }
    release_tx.send(()).unwrap();
    eventually("Daemon #1 worker exits", || {
        !courier1.continuations().moving()
    });

    // Simulate the transient race where ResidentState still reports the old
    // stop (`finished_at <= stopped_ms`, `!turn_accepted`).
    {
        let mut script = fixture.helper.script.lock().unwrap();
        script.finished_at = Some(stopped_ms);
        script.failure = Some("You've hit your usage limit".into());
    }
    let (host2, _handle2) = fixture.open_daemon(&crash_db, true);
    let courier2 = ScriptedAsking::manual_courier(&host2);
    let state_calls_before = fixture.helper.script.lock().unwrap().calls_of("state");
    let stepped2 = courier2.continuations().step_waits(
        &courier2,
        &host2,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped2, waits::Stepped::Look(None)));
    assert!(ScriptedAsking::wait_in(&host2).is_none());
    {
        let script = fixture.helper.script.lock().unwrap();
        assert_eq!(script.idle_prompts.len(), 1, "must never double-send");
        assert_eq!(script.idle_prompts[0].0, vec![expected_name]);
        assert!(
            script.calls_of("state") > state_calls_before,
            "must refresh retained state before judging old_stopped"
        );
    }
    let old_turn = Turn::of(&host2, fixture.session.id).unwrap();
    assert!(
        courier2
            .continuations()
            .has_ended(fixture.session.id, &old_turn),
        "old stop must be marked left while retained state still shows finished_at <= stopped_ms"
    );

    // When retained state already moved to a newer turn (`finished_at > stopped_ms`),
    // settling `taken` must forget the wait WITHOUT suppressing the newer turn.
    let newer_stopped_ms = stopped_ms - 1_000;
    let newer_name = limit_wait_prompt_name(fixture.lineage(), newer_stopped_ms);
    {
        let mut script = fixture.helper.script.lock().unwrap();
        script.taken_names.push(newer_name);
        script.turn = 1;
        script.finished_at = Some(stopped_ms + 5_000);
    }
    let newer_wait = fixture.make_wait(newer_stopped_ms, None);
    ScriptedAsking::save_asking(&host2, newer_wait, Some(fixture.actor));
    let (host3, _handle3) = fixture.open_daemon(&crash_db, true);
    let courier3 = ScriptedAsking::manual_courier(&host3);
    courier3.continuations().step_waits(
        &courier3,
        &host3,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(ScriptedAsking::wait_in(&host3).is_none());
    let newer_turn = Turn::of(&host3, fixture.session.id).unwrap();
    assert!(
        !courier3
            .continuations()
            .has_ended(fixture.session.id, &newer_turn),
        "settling a taken wait must never suppress a newer turn"
    );

    // Completed (`exited`) surviving helper: still settles `taken` cleanly,
    // while failing closed to `Unsure` if `([], [])` (never re-asking).
    {
        let mut script = fixture.helper.script.lock().unwrap();
        script.exited = true;
    }
    let completed_taken_ms = stopped_ms - 2_000;
    let completed_taken_name = limit_wait_prompt_name(fixture.lineage(), completed_taken_ms);
    fixture
        .helper
        .script
        .lock()
        .unwrap()
        .taken_names
        .push(completed_taken_name);
    let exited_taken = fixture.make_wait(completed_taken_ms, None);
    ScriptedAsking::save_asking(&host3, exited_taken, Some(fixture.actor));
    let (host4, _handle4) = fixture.open_daemon(&crash_db, true);
    let courier4 = ScriptedAsking::manual_courier(&host4);
    courier4.continuations().step_waits(
        &courier4,
        &host4,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(
        ScriptedAsking::wait_in(&host4).is_none(),
        "completed surviving helper reporting taken must still forget wait"
    );

    let completed_untaken_ms = stopped_ms - 3_000;
    let exited_untaken = fixture.make_wait(completed_untaken_ms, None);
    ScriptedAsking::save_asking(&host4, exited_untaken, Some(fixture.actor));
    let stepped_exited = courier4.continuations().step_waits(
        &courier4,
        &host4,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped_exited, waits::Stepped::Look(None)));
    assert_eq!(
        ScriptedAsking::plan_in(&host4, fixture.session.id),
        Some(LimitWaitState::Unsure)
    );
    assert_eq!(fixture.helper.script.lock().unwrap().idle_prompts.len(), 1);

    let _ = crate::host::finish_chat_shutdown(&host4);
    let _ = crate::host::finish_chat_shutdown(&host3);
    let _ = crate::host::finish_chat_shutdown(&host2);
    let _ = crate::host::finish_chat_shutdown(&fixture.host);
}

/// In-flight `pending` and transient helper RPC failures defer without
/// double-sending, and a pre-`taken_or_pending` helper whose in-flight prompt
/// falls back to `([], [])` deduplicates safely via `ALREADY_TAKEN` on retry.
#[test]
fn asking_in_flight_pending_defers_and_pre_taken_or_pending_helper_dedups_via_already_taken() {
    if isolated(
        "host::agent_execution::continuation::tests::asking_in_flight_pending_defers_and_pre_taken_or_pending_helper_dedups_via_already_taken",
    )
    .is_some()
    {
        return;
    }
    let fixture = ScriptedAsking::new();
    let stopped_ms = now() - 2_000;
    let name = limit_wait_prompt_name(fixture.lineage(), stopped_ms);

    let wait = fixture.make_wait(stopped_ms, Some(fixture.unsaid()));
    ScriptedAsking::save_asking(&fixture.host, wait, Some(fixture.actor));

    // 1. Transient RPC error keeps `Asking` + `asking_actor` and defers.
    fixture.helper.script.lock().unwrap().fail_taken_or_pending = Some("temporary busy".into());
    let (host2, _handle2) = fixture.open_daemon(&fixture.db_path, true);
    let courier2 = ScriptedAsking::manual_courier(&host2);
    let stepped_err = courier2.continuations().step_waits(
        &courier2,
        &host2,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped_err, waits::Stepped::Look(Some(_))));
    let after_err = ScriptedAsking::wait_in(&host2).unwrap();
    assert_eq!(after_err.phase, WaitPhase::Asking);
    assert_eq!(after_err.current_asking_actor(), Some(fixture.actor));
    assert!(
        fixture
            .helper
            .script
            .lock()
            .unwrap()
            .idle_prompts
            .is_empty()
    );

    // 2. Helper reports `pending`: defers, then forgets once settled as `taken`.
    {
        let mut script = fixture.helper.script.lock().unwrap();
        script.fail_taken_or_pending = None;
        script.pending_names.push(name.clone());
    }
    let stepped_pending = courier2.continuations().step_waits(
        &courier2,
        &host2,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped_pending, waits::Stepped::Look(Some(_))));
    let after_pending = ScriptedAsking::wait_in(&host2).unwrap();
    assert_eq!(after_pending.phase, WaitPhase::Asking);
    assert_eq!(after_pending.current_asking_actor(), Some(fixture.actor));
    assert!(
        fixture
            .helper
            .script
            .lock()
            .unwrap()
            .idle_prompts
            .is_empty()
    );

    {
        let mut script = fixture.helper.script.lock().unwrap();
        script.pending_names.clear();
        script.taken_names.push(name);
    }
    let stepped_taken = courier2.continuations().step_waits(
        &courier2,
        &host2,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped_taken, waits::Stepped::Look(None)));
    assert!(ScriptedAsking::wait_in(&host2).is_none());
    assert!(
        fixture
            .helper
            .script
            .lock()
            .unwrap()
            .idle_prompts
            .is_empty()
    );

    // 3. Pre-`taken_or_pending` helper with an in-flight prompt: fallback
    //    `"taken"` returns `([], [])`, recovery resets `Asking -> Waiting`, and
    //    retrying the exact same `limit-wait:<lineage>:<stopped_ms>` receives
    //    `ALREADY_TAKEN` -> `After::Asked` with zero duplicate execution.
    let legacy_stopped_ms = stopped_ms - 5_000;
    let legacy_name = limit_wait_prompt_name(fixture.lineage(), legacy_stopped_ms);
    {
        let mut script = fixture.helper.script.lock().unwrap();
        script.predates_taken_or_pending = true;
        script.taken_names.clear();
        script.pending_names = vec![legacy_name.clone()];
        script.input_names_received.clear();
        script.idle_prompts.clear();
    }
    let legacy_wait = fixture.make_wait(legacy_stopped_ms, Some(fixture.unsaid()));
    ScriptedAsking::save_asking(&host2, legacy_wait, Some(fixture.actor));

    let (host3, _handle3) = fixture.open_daemon(&fixture.db_path, true);
    let courier3 = ScriptedAsking::manual_courier(&host3);
    let stepped_legacy = courier3.continuations().step_waits(
        &courier3,
        &host3,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped_legacy, waits::Stepped::Begun));
    eventually("legacy dedup attempt finishes", || {
        !courier3.continuations().moving()
    });
    assert!(
        ScriptedAsking::wait_in(&host3).is_none(),
        "ALREADY_TAKEN must settle as Asked and forget the wait"
    );
    {
        let script = fixture.helper.script.lock().unwrap();
        assert!(
            script.idle_prompts.is_empty(),
            "ALREADY_TAKEN must prevent duplicate prompt execution"
        );
        assert!(
            script
                .input_names_received
                .iter()
                .any(|names| names == &[legacy_name.clone()]),
            "retry must reuse the exact deterministic limit-wait name"
        );
    }

    let _ = crate::host::finish_chat_shutdown(&host3);
    let _ = crate::host::finish_chat_shutdown(&host2);
    let _ = crate::host::finish_chat_shutdown(&fixture.host);
}

/// Startup adoption defers instead of prematurely giving up as `Unsure`, while
/// absent/dead helpers, replaced helpers (`actor_B != asking_actor`), legacy
/// `!takes_once` helpers, and pre-fix rows (`asking_actor: None`) stay fail-closed
/// in `LimitWaitState::Unsure` and never query another actor's journal.
#[test]
fn asking_replaced_dead_or_legacy_helper_fails_closed_while_startup_adoption_defers() {
    if isolated(
        "host::agent_execution::continuation::tests::asking_replaced_dead_or_legacy_helper_fails_closed_while_startup_adoption_defers",
    )
    .is_some()
    {
        return;
    }
    let fixture = ScriptedAsking::new();
    let stopped_ms = now() - 2_000;
    let expected_name = limit_wait_prompt_name(fixture.lineage(), stopped_ms);

    let wait = fixture.make_wait(stopped_ms, Some(fixture.unsaid()));
    ScriptedAsking::save_asking(&fixture.host, wait, Some(fixture.actor));

    // 1. Startup adoption in flight (`taking_up` still adopting, then
    //    `chat_spawning` holding the chat before it lands in `host.chats`):
    //    defers with retry deadline instead of prematurely giving up as Unsure.
    let (host_adopting, _) = fixture.open_daemon(&fixture.db_path, false);
    host_adopting.lifecycle().taking_up().begin();
    let courier_adopting = ScriptedAsking::manual_courier(&host_adopting);
    let stepped_taking_up = courier_adopting.continuations().step_waits(
        &courier_adopting,
        &host_adopting,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(
        matches!(stepped_taking_up, waits::Stepped::Look(Some(_))),
        "must defer while taking_up is still adopting"
    );
    host_adopting.lifecycle().taking_up().open();
    host_adopting
        .lock()
        .unwrap()
        .chat_spawning
        .insert(fixture.session.id, fixture.session.clone());
    let stepped_defer = courier_adopting.continuations().step_waits(
        &courier_adopting,
        &host_adopting,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(
        matches!(stepped_defer, waits::Stepped::Look(Some(_))),
        "must defer while startup/chat adoption is still in flight"
    );
    assert_eq!(
        ScriptedAsking::wait_in(&host_adopting).unwrap().phase,
        WaitPhase::Asking
    );
    assert!(
        fixture
            .helper
            .script
            .lock()
            .unwrap()
            .idle_prompts
            .is_empty()
    );

    // Once adoption completes and `actor_A` lands in `host.chats`, recovery runs.
    let mut adopted_session = fixture.session.clone();
    adopted_session.proof = Some(host_adopting.lock().unwrap().proof().clone());
    let adopted_handle = runtime::Handle::fixture_scripted_reattach(
        &fixture.helper,
        &adopted_session,
        Err("fixture has no account".into()),
    );
    adopted_handle.refresh_retained_state().unwrap();
    {
        host_adopting
            .lock()
            .unwrap()
            .chat_spawning
            .remove(&fixture.session.id);
    }
    ScriptedAsking::attach(
        &host_adopting,
        &adopted_session,
        adopted_handle,
        fixture.actor,
    );
    let stepped_recovered = courier_adopting.continuations().step_waits(
        &courier_adopting,
        &host_adopting,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped_recovered, waits::Stepped::Begun));
    eventually("adopted recovery finishes", || {
        !courier_adopting.continuations().moving()
    });
    assert!(ScriptedAsking::wait_in(&host_adopting).is_none());
    {
        let script = fixture.helper.script.lock().unwrap();
        assert_eq!(script.idle_prompts.len(), 1);
        assert_eq!(script.idle_prompts[0].0, vec![expected_name]);
    }

    // 2. Absent/dead helper after startup completes: fails closed as `Unsure`.
    let dead_stopped_ms = stopped_ms - 1_000;
    let dead_wait = fixture.make_wait(dead_stopped_ms, None);
    ScriptedAsking::save_asking(&host_adopting, dead_wait, Some(fixture.actor));
    let (host_dead, _) = fixture.open_daemon(&fixture.db_path, false);
    let courier_dead = ScriptedAsking::manual_courier(&host_dead);
    let stepped_dead = courier_dead.continuations().step_waits(
        &courier_dead,
        &host_dead,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped_dead, waits::Stepped::Look(None)));
    assert_eq!(
        ScriptedAsking::plan_in(&host_dead, fixture.session.id),
        Some(LimitWaitState::Unsure)
    );

    // 3. Replaced helper (`actor_B != asking_actor`): NEVER queries `actor_B`
    //    and stays fail-closed in `Unsure`.
    let mut replacement_session = fixture.session.clone();
    replacement_session.proof = Some(host_dead.lock().unwrap().proof().clone());
    let (handle_b, helper_b) = runtime::Handle::fixture_scripted(
        &replacement_session,
        Err("fixture has no account".into()),
    );
    helper_b.script.lock().unwrap().snapshot =
        Some(ScriptedAsking::ready_snapshot(&replacement_session));
    let actor_b = handle_b.surviving_once_actor().unwrap();
    assert_ne!(actor_b, fixture.actor);
    ScriptedAsking::attach(&host_dead, &replacement_session, handle_b, actor_b);
    let stepped_replaced = courier_dead.continuations().step_waits(
        &courier_dead,
        &host_dead,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped_replaced, waits::Stepped::Look(None)));
    assert_eq!(
        ScriptedAsking::plan_in(&host_dead, fixture.session.id),
        Some(LimitWaitState::Unsure)
    );
    {
        let script_b = helper_b.script.lock().unwrap();
        assert_eq!(
            script_b.calls_of("taken_or_pending"),
            0,
            "must never query replacement actor_B for actor_A's journal"
        );
        assert_eq!(script_b.calls_of("taken"), 0);
        assert!(script_b.idle_prompts.is_empty());
    }

    // 4. Pre-fix row (`asking_actor: None`) on a modern helper stays fail-closed
    //    and never queries `taken_or_pending`.
    let legacy_row = fixture.make_wait(stopped_ms - 2_000, None);
    ScriptedAsking::save_asking(&host_dead, legacy_row, None);
    let stepped_none = courier_dead.continuations().step_waits(
        &courier_dead,
        &host_dead,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped_none, waits::Stepped::Look(None)));
    assert_eq!(
        ScriptedAsking::plan_in(&host_dead, fixture.session.id),
        Some(LimitWaitState::Unsure)
    );
    assert_eq!(
        helper_b.script.lock().unwrap().calls_of("taken_or_pending"),
        0
    );

    // 5. Legacy `!takes_once` helper: `Attempt::ask` records `asking_actor: None`
    //    and takes `unsaid`, leaving any crash fail-closed in `Unsure`.
    let (host_legacy, _) = fixture.open_daemon(&fixture.db_path, false);
    let mut legacy_session = fixture.session.clone();
    legacy_session.proof = Some(host_legacy.lock().unwrap().proof().clone());
    let (handle_legacy, helper_legacy) =
        runtime::Handle::fixture_scripted(&legacy_session, Err("fixture has no account".into()));
    {
        let mut script = helper_legacy.script.lock().unwrap();
        script.predates_takes_once = true;
        script.snapshot = Some(ScriptedAsking::ready_snapshot(&legacy_session));
    }
    handle_legacy.refresh_retained_state().unwrap();
    assert!(handle_legacy.surviving_once_actor().is_none());
    let legacy_instance = handle_legacy.actor_identity().unwrap().instance;
    ScriptedAsking::attach(
        &host_legacy,
        &legacy_session,
        handle_legacy,
        legacy_instance,
    );
    with_registry(&host_legacy, |registry| {
        registry.follow_limit_stop(fixture.make_wait(stopped_ms - 3_000, Some(fixture.unsaid())))
    })
    .unwrap();

    let held_legacy = helper_legacy.hold_next_input();
    let courier_legacy = ScriptedAsking::manual_courier(&host_legacy);
    let stepped_legacy_ask = courier_legacy.continuations().step_waits(
        &courier_legacy,
        &host_legacy,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped_legacy_ask, waits::Stepped::Begun));
    let decide_legacy = held_legacy
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .expect("legacy helper receives prompt");
    let committed_legacy = ScriptedAsking::wait_in(&host_legacy).unwrap();
    assert_eq!(committed_legacy.phase, WaitPhase::Asking);
    assert_eq!(committed_legacy.asking_actor, None);
    assert_eq!(committed_legacy.unsaid, None);
    decide_legacy
        .send(Err("simulated legacy crash".into()))
        .unwrap();
    eventually("legacy attempt unwinds", || {
        !courier_legacy.continuations().moving()
    });
    let reverted_legacy = ScriptedAsking::wait_in(&host_legacy).unwrap();
    assert_eq!(reverted_legacy.phase, WaitPhase::Waiting);
    assert_eq!(reverted_legacy.asking_actor, None);
    assert!(reverted_legacy.unsaid.is_some());

    let _ = crate::host::finish_chat_shutdown(&host_legacy);
    let _ = crate::host::finish_chat_shutdown(&host_dead);
    let _ = crate::host::finish_chat_shutdown(&host_adopting);
    let _ = crate::host::finish_chat_shutdown(&fixture.host);
}

/// If the user interrupted the conversation before recovery ran, resetting
/// `Asking -> Waiting` flows into `has_ended` and moves the wait to
/// `WaitPhase::Ended` (`asking_actor: None`) without auto-continuing. Explicit
/// `interrupted` and `wait_again` transitions also clear `asking_actor`.
#[test]
fn asking_user_interrupted_before_recovery_ends_wait_without_continuing() {
    if isolated(
        "host::agent_execution::continuation::tests::asking_user_interrupted_before_recovery_ends_wait_without_continuing",
    )
    .is_some()
    {
        return;
    }
    let fixture = ScriptedAsking::new();
    let stopped_ms = now() - 2_000;
    let wait = fixture.make_wait(stopped_ms, Some(fixture.unsaid()));
    ScriptedAsking::save_asking(&fixture.host, wait, Some(fixture.actor));

    // 1. User interrupted before `step_waits` recovers `Asking -> Waiting`.
    let (host2, _handle2) = fixture.open_daemon(&fixture.db_path, true);
    let courier2 = ScriptedAsking::manual_courier(&host2);
    let turn = Turn::of(&host2, fixture.session.id).unwrap();
    courier2
        .continuations()
        .leave(&host2, fixture.session.id, turn);

    let stepped = courier2.continuations().step_waits(
        &courier2,
        &host2,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped, waits::Stepped::Look(None)));
    let ended = ScriptedAsking::wait_in(&host2).unwrap();
    assert_eq!(ended.phase, WaitPhase::Ended);
    assert_eq!(ended.asking_actor, None);
    assert_eq!(ended.asking_revision, None);
    assert!(
        fixture
            .helper
            .script
            .lock()
            .unwrap()
            .idle_prompts
            .is_empty(),
        "interrupted conversation must not auto-continue after recovery"
    );

    // 2. `waits::interrupted` clears `asking_actor` when moving `Asking -> Ended`.
    let asking_again = fixture.make_wait(stopped_ms - 1_000, None);
    ScriptedAsking::save_asking(&host2, asking_again, Some(fixture.actor));
    waits::interrupted(&courier2, &host2, fixture.session.id);
    let after_interrupt = ScriptedAsking::wait_in(&host2).unwrap();
    assert_eq!(after_interrupt.phase, WaitPhase::Ended);
    assert_eq!(after_interrupt.asking_actor, None);
    assert_eq!(after_interrupt.asking_revision, None);

    // 3. `waits::wait_again` clears `asking_actor` when moving `Asking -> Waiting`.
    let asking_start = fixture.make_wait(stopped_ms - 2_000, None);
    let asking_start = ScriptedAsking::save_asking(&host2, asking_start, Some(fixture.actor));
    waits::wait_again(
        &courier2,
        &host2,
        fixture.session.id,
        fixture.lineage(),
        LimitWaitChange::Start,
        Some(asking_start),
    )
    .unwrap();
    let after_start = ScriptedAsking::wait_in(&host2).unwrap();
    assert_eq!(after_start.phase, WaitPhase::Waiting);
    assert_eq!(after_start.asking_actor, None);
    assert_eq!(after_start.asking_revision, None);

    let _ = crate::host::finish_chat_shutdown(&host2);
    let _ = crate::host::finish_chat_shutdown(&fixture.host);
}

/// Same-daemon `Unacknowledged` guard: while the local `RemoteActor` proxy
/// still has an in-flight/uncertain input, `step_waits` defers without calling
/// `taken_and_pending` or resetting `Asking -> Waiting`; once settled, it
/// cleans up or retries cleanly; if the proxy marks the uncertain input
/// `Unsettleable`, `step_waits` fails closed to `Unsure`.
#[test]
fn asking_same_daemon_in_flight_and_unsettleable_proxy_inputs_never_double_send() {
    if isolated(
        "host::agent_execution::continuation::tests::asking_same_daemon_in_flight_and_unsettleable_proxy_inputs_never_double_send",
    )
    .is_some()
    {
        return;
    }
    let fixture = ScriptedAsking::new();
    let (host, handle) = fixture.open_daemon(&fixture.db_path, true);
    let handle = handle.expect("adopted handle");
    let courier = ScriptedAsking::manual_courier(&host);

    // 1. In-flight proxy input -> defers, then settles as `taken` once answered.
    let stopped1 = now() - 3_000;
    let name1 = limit_wait_prompt_name(fixture.lineage(), stopped1);
    ScriptedAsking::save_asking(
        &host,
        fixture.make_wait(stopped1, Some(fixture.unsaid())),
        Some(fixture.actor),
    );
    let held1 = fixture.helper.hold_next_input();
    let answer1 = handle
        .begin_courier_prompt(
            "continue once".into(),
            runtime::CourierEntry::Prompt,
            None,
            vec![name1.clone()],
            Duration::from_millis(20),
        )
        .unwrap();
    let decide1 = held1
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .expect("helper received held input");
    assert_eq!(
        handle.local_input_status(),
        runtime::LocalInputStatus::InFlight
    );
    let stepped_inflight = courier.continuations().step_waits(
        &courier,
        &host,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(
        matches!(stepped_inflight, waits::Stepped::Look(Some(_))),
        "must defer while local proxy still has an in-flight input"
    );
    assert_eq!(
        fixture
            .helper
            .script
            .lock()
            .unwrap()
            .calls_of("taken_or_pending"),
        0
    );
    assert_eq!(
        ScriptedAsking::wait_in(&host)
            .unwrap()
            .current_asking_actor(),
        Some(fixture.actor)
    );

    decide1.send(Ok(None)).unwrap();
    assert_eq!(answer1.within(crate::test_timing::EVENTUALLY), Some(Ok(())));
    assert_eq!(
        handle.local_input_status(),
        runtime::LocalInputStatus::Clear
    );

    let stepped_taken = courier.continuations().step_waits(
        &courier,
        &host,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped_taken, waits::Stepped::Look(None)));
    assert!(ScriptedAsking::wait_in(&host).is_none());
    {
        let script = fixture.helper.script.lock().unwrap();
        assert_eq!(script.idle_prompts.len(), 1);
        assert_eq!(script.idle_prompts[0].0, vec![name1]);
    }

    // 2. In-flight proxy input that is refused -> defers until clear, then
    //    recovers `Asking -> Waiting` and retries once.
    let stopped2 = stopped1 - 1_000;
    let name2 = limit_wait_prompt_name(fixture.lineage(), stopped2);
    ScriptedAsking::save_asking(
        &host,
        fixture.make_wait(stopped2, Some(fixture.unsaid())),
        Some(fixture.actor),
    );
    let queries_before = fixture
        .helper
        .script
        .lock()
        .unwrap()
        .calls_of("taken_or_pending");
    let held2 = fixture.helper.hold_next_input();
    let answer2 = handle
        .begin_courier_prompt(
            "refused first".into(),
            runtime::CourierEntry::Prompt,
            None,
            vec![name2.clone()],
            Duration::from_millis(20),
        )
        .unwrap();
    let decide2 = held2
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .expect("helper received second held input");
    assert_eq!(
        handle.local_input_status(),
        runtime::LocalInputStatus::InFlight
    );
    let stepped_inflight2 = courier.continuations().step_waits(
        &courier,
        &host,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped_inflight2, waits::Stepped::Look(Some(_))));
    assert_eq!(
        fixture
            .helper
            .script
            .lock()
            .unwrap()
            .calls_of("taken_or_pending"),
        queries_before
    );

    decide2.send(Err("transient refusal".into())).unwrap();
    assert!(matches!(
        answer2.within(crate::test_timing::EVENTUALLY),
        Some(Err(runtime::Rejection::Refused(_)))
    ));
    assert_eq!(
        handle.local_input_status(),
        runtime::LocalInputStatus::Clear
    );

    let stepped_retry = courier.continuations().step_waits(
        &courier,
        &host,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped_retry, waits::Stepped::Begun));
    eventually("retried continuation finishes", || {
        !courier.continuations().moving()
    });
    assert!(ScriptedAsking::wait_in(&host).is_none());
    {
        let script = fixture.helper.script.lock().unwrap();
        assert_eq!(script.idle_prompts.len(), 2);
        assert_eq!(script.idle_prompts[1].0, vec![name2]);
    }

    // 3. Unsettleable proxy fence -> fails closed immediately to `Unsure`
    //    without querying `taken_and_pending` or burning attempts.
    let stopped3 = stopped1 - 2_000;
    let name3 = limit_wait_prompt_name(fixture.lineage(), stopped3);
    ScriptedAsking::save_asking(
        &host,
        fixture.make_wait(stopped3, Some(fixture.unsaid())),
        Some(fixture.actor),
    );
    let queries_before_unsettleable = fixture
        .helper
        .script
        .lock()
        .unwrap()
        .calls_of("taken_or_pending");
    let held3 = fixture.helper.hold_next_input();
    let answer3 = handle
        .begin_courier_prompt(
            "unsettleable".into(),
            runtime::CourierEntry::Prompt,
            None,
            vec![name3],
            Duration::from_millis(20),
        )
        .unwrap();
    let decide3 = held3
        .recv_timeout(crate::test_timing::EVENTUALLY)
        .expect("helper received third held input");
    handle.fixture_stop_settling_uncertain_input();
    assert_eq!(
        handle.local_input_status(),
        runtime::LocalInputStatus::Unsettleable
    );
    let stepped_unsettleable = courier.continuations().step_waits(
        &courier,
        &host,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped_unsettleable, waits::Stepped::Look(None)));
    assert_eq!(
        ScriptedAsking::plan_in(&host, fixture.session.id),
        Some(LimitWaitState::Unsure)
    );
    assert_eq!(
        fixture
            .helper
            .script
            .lock()
            .unwrap()
            .calls_of("taken_or_pending"),
        queries_before_unsettleable
    );
    decide3.send(Err("cleanup".into())).unwrap();
    let _ = answer3.within(crate::test_timing::EVENTUALLY);

    let _ = crate::host::finish_chat_shutdown(&host);
    let _ = crate::host::finish_chat_shutdown(&fixture.host);
}

/// When `recover_asking` gets `([], [])` on an `Asking` wait lacking a
/// `ResumePoint` after a turn (`turn.number > 0`), running before `at_the_stop`
/// ensures resetting `Asking -> Waiting` flows into `at_the_stop`, which sees
/// `went_on == None` and returns it to `Asking { asking_actor: None }`
/// (`Unsure`) without auto-continuing.
#[test]
fn asking_without_resume_point_after_turn_falls_back_to_unsure_via_at_the_stop() {
    if isolated(
        "host::agent_execution::continuation::tests::asking_without_resume_point_after_turn_falls_back_to_unsure_via_at_the_stop",
    )
    .is_some()
    {
        return;
    }
    let fixture = ScriptedAsking::new();
    let stopped_ms = now() - 2_000;
    fixture.helper.script.lock().unwrap().turn = 1;
    let mut wait = fixture.make_wait(stopped_ms, None);
    wait.point = None;
    ScriptedAsking::save_asking(&fixture.host, wait, Some(fixture.actor));

    let (host2, _handle2) = fixture.open_daemon(&fixture.db_path, true);
    let courier2 = ScriptedAsking::manual_courier(&host2);
    assert_eq!(Turn::of(&host2, fixture.session.id).unwrap().number, 1);
    let stepped = courier2.continuations().step_waits(
        &courier2,
        &host2,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped, waits::Stepped::Look(None)));
    let after = ScriptedAsking::wait_in(&host2).unwrap();
    assert_eq!(after.phase, WaitPhase::Asking);
    assert_eq!(after.asking_actor, None);
    assert_eq!(after.asking_revision, None);
    assert_eq!(
        ScriptedAsking::plan_in(&host2, fixture.session.id),
        Some(LimitWaitState::Unsure)
    );
    {
        let script = fixture.helper.script.lock().unwrap();
        assert_eq!(script.calls_of("taken_or_pending"), 1);
        assert!(
            script.idle_prompts.is_empty(),
            "missing ResumePoint with turn.number > 0 must not auto-continue"
        );
    }

    let _ = crate::host::finish_chat_shutdown(&host2);
    let _ = crate::host::finish_chat_shutdown(&fixture.host);
}

/// Multi-session lineage: while an older session of the lineage is already
/// live and `wait.session` (hosting `asking_actor`) is still arriving in
/// `chat_spawning`, `recover_asking` runs before `at_the_stop` so `wait.session`
/// is not clobbered, the older actor is never queried, and recovery runs once
/// `asking_actor` lands.
#[test]
fn asking_multi_session_lineage_defers_while_asking_session_arrives_without_clobbering() {
    if isolated(
        "host::agent_execution::continuation::tests::asking_multi_session_lineage_defers_while_asking_session_arrives_without_clobbering",
    )
    .is_some()
    {
        return;
    }
    let fixture = ScriptedAsking::new();
    let old_session = fixture.session.clone();
    let mut new_session = old_session.account_successor();
    new_session.proof = old_session.proof.clone();
    new_session.native_continuity = old_session.native_continuity.clone();
    with_registry(&fixture.host, |registry| {
        registry.prepare_chat_successor(new_session.id, &old_session, None, |_| false)
    })
    .unwrap();

    let (handle_new, helper_new) =
        runtime::Handle::fixture_scripted(&new_session, Err("fixture has no account".into()));
    let actor_new = handle_new
        .surviving_once_actor()
        .expect("takes_once successor helper");
    assert_ne!(actor_new, fixture.actor);
    let new_snapshot = ScriptedAsking::ready_snapshot(&new_session);
    helper_new.script.lock().unwrap().snapshot = Some(new_snapshot.clone());

    let stopped_ms = now() - 2_000;
    let expected_name = limit_wait_prompt_name(fixture.lineage(), stopped_ms);
    let mut wait = LimitWait::new(
        fixture.lineage(),
        new_session.clone(),
        Some(fixture.accounts.other.id()),
        stopped_ms,
        ResumePoint::last_sent(Provider::Claude, &new_snapshot),
        Kept {
            model: Some("opus".into()),
            reasoning: None,
            permission_mode: Some("plan".into()),
        },
        None,
    );
    wait.mode_chosen = true;
    wait.unsaid = Some(fixture.unsaid());
    ScriptedAsking::save_asking(&fixture.host, wait, Some(actor_new));

    // Daemon #2 already hosts the older session (`fixture.actor`), while
    // `new_session` (`actor_new`) is still arriving in `chat_spawning`.
    let (host2, _) = fixture.open_daemon(&fixture.db_path, false);
    let mut old_attached = old_session.clone();
    old_attached.proof = Some(host2.lock().unwrap().proof().clone());
    let old_handle = runtime::Handle::fixture_scripted_reattach(
        &fixture.helper,
        &old_attached,
        Err("fixture has no account".into()),
    );
    old_handle.refresh_retained_state().unwrap();
    ScriptedAsking::attach(&host2, &old_attached, old_handle, fixture.actor);
    host2
        .lock()
        .unwrap()
        .chat_spawning
        .insert(new_session.id, new_session.clone());

    let courier2 = ScriptedAsking::manual_courier(&host2);
    let stepped_defer = courier2.continuations().step_waits(
        &courier2,
        &host2,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(
        matches!(stepped_defer, waits::Stepped::Look(Some(_))),
        "must defer while wait.session is still arriving even if an older session is live"
    );
    let preserved = ScriptedAsking::wait_in(&host2).unwrap();
    assert_eq!(
        preserved.session.id, new_session.id,
        "wait.session must not be clobbered to the older live session"
    );
    assert_eq!(preserved.phase, WaitPhase::Asking);
    assert_eq!(preserved.current_asking_actor(), Some(actor_new));
    assert_eq!(
        fixture
            .helper
            .script
            .lock()
            .unwrap()
            .calls_of("taken_or_pending"),
        0
    );
    assert!(helper_new.script.lock().unwrap().idle_prompts.is_empty());

    // Once `new_session` lands with `actor_new`, recovery sends once on it.
    let mut new_attached = new_session.clone();
    new_attached.proof = Some(host2.lock().unwrap().proof().clone());
    let new_handle = runtime::Handle::fixture_scripted_reattach(
        &helper_new,
        &new_attached,
        Err("fixture has no account".into()),
    );
    new_handle.refresh_retained_state().unwrap();
    host2.lock().unwrap().chat_spawning.remove(&new_session.id);
    ScriptedAsking::attach(&host2, &new_attached, new_handle, actor_new);

    let stepped_recovered = courier2.continuations().step_waits(
        &courier2,
        &host2,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(matches!(stepped_recovered, waits::Stepped::Begun));
    eventually("multi-session recovery finishes", || {
        !courier2.continuations().moving()
    });
    assert!(ScriptedAsking::wait_in(&host2).is_none());
    {
        let script_new = helper_new.script.lock().unwrap();
        assert_eq!(script_new.idle_prompts.len(), 1);
        assert_eq!(script_new.idle_prompts[0].0, vec![expected_name]);
        assert!(script_new.idle_prompts[0].1.contains("Continued on Work."));
    }
    assert!(
        fixture
            .helper
            .script
            .lock()
            .unwrap()
            .idle_prompts
            .is_empty()
    );
    assert_eq!(
        fixture
            .helper
            .script
            .lock()
            .unwrap()
            .calls_of("taken_or_pending"),
        0
    );

    let _ = crate::host::finish_chat_shutdown(&host2);
    let _ = crate::host::finish_chat_shutdown(&fixture.host);
}

/// A lost/out-of-reach helper on an `Asking` wait fails closed immediately
/// (`Look::At(None)`, `LimitWaitState::Unsure`) before `at_the_stop`, rather
/// than retrying every 15s when no ready snapshot is available.
#[test]
fn asking_lost_helper_fails_closed_immediately_without_spinning() {
    if isolated(
        "host::agent_execution::continuation::tests::asking_lost_helper_fails_closed_immediately_without_spinning",
    )
    .is_some()
    {
        return;
    }
    let fixture = ScriptedAsking::new();
    let stopped_ms = now() - 2_000;
    ScriptedAsking::save_asking(
        &fixture.host,
        fixture.make_wait(stopped_ms, Some(fixture.unsaid())),
        Some(fixture.actor),
    );

    let (host2, handle2) = fixture.open_daemon(&fixture.db_path, true);
    let handle2 = handle2.expect("adopted handle");
    fixture.helper.script.lock().unwrap().snapshot = None;
    handle2.fixture_lose_helper();
    assert!(handle2.lost_helper());

    let courier2 = ScriptedAsking::manual_courier(&host2);
    let stepped = courier2.continuations().step_waits(
        &courier2,
        &host2,
        &BTreeMap::new(),
        &BTreeMap::new(),
        now(),
    );
    assert!(
        matches!(stepped, waits::Stepped::Look(None)),
        "lost helper must fail closed immediately instead of scheduling a retry"
    );
    assert_eq!(
        ScriptedAsking::plan_in(&host2, fixture.session.id),
        Some(LimitWaitState::Unsure)
    );
    {
        let script = fixture.helper.script.lock().unwrap();
        assert_eq!(script.calls_of("taken_or_pending"), 0);
        assert!(script.idle_prompts.is_empty());
    }

    let _ = crate::host::finish_chat_shutdown(&host2);
    let _ = crate::host::finish_chat_shutdown(&fixture.host);
}

/// Non-automation `agent send` queued behind sign-in stays held (does not
/// cascade queued prompts behind it), reports the wait reason in `status`,
/// and resumes once on `Event::LoginRecovered`.
#[test]
fn a_queued_agent_send_behind_sign_in_stays_held_and_resumes_once_on_login_recovery() {
    if isolated("host::agent_execution::continuation::tests::a_queued_agent_send_behind_sign_in_stays_held_and_resumes_once_on_login_recovery").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    agent
        .chat
        .accounts
        .keep(&agent.chat.accounts.default, UsageStatus::NeedsLogin, 0.0);
    let first = agent.submit("SIGNED_OUT");
    eventually("the signed-out run being held", || agent.is_held(first));
    let second = agent.submit("Follow up after sign-in");
    agent.chat.scan();

    // Run 1 stays held and Run 2 stays queued behind it without cascading.
    assert!(agent.is_held(first));
    assert_eq!(
        agent.registry(|registry| registry.run_ahead_of(second).unwrap()),
        Some(first)
    );
    assert_eq!(agent.chat.prompts().len(), 2);

    // `Operation::Status` surfaces the held head's wait reason on Run 2.
    let Reply::Status { run, .. } = process(
        &agent.chat.host,
        Authority::default(),
        Operation::Status(agent.agent),
    )
    .unwrap() else {
        panic!("expected status reply");
    };
    assert_eq!(run.id, second);
    assert_eq!(run.state, RunState::Accepted);
    let diagnostic = run.result.diagnostic.as_deref().unwrap_or_default();
    assert!(
        diagnostic.starts_with("Queued behind an earlier run: Waiting for Claude Code sign-in"),
        "{diagnostic}"
    );

    // Recovering login wakes the held head via `Event::LoginRecovered`, carries
    // it on once with `CONTINUE_SIGNED_IN`, and then advances Run 2.
    let handle = agent.chat.handle(agent.chat.chat.id);
    std::fs::write(agent.chat.root.join("signed-in"), "").unwrap();
    agent.chat.command(
        agent.chat.chat.id,
        Command::ResumeAfterLogin {
            failure: handle.failure().unwrap(),
            expected: None,
        },
    );
    eventually("login recovery clearing the failure", || {
        handle.failure().is_none()
    });
    assert!(
        !agent.registry(|registry| registry.agent_is_interactive(agent.agent).unwrap()),
        "verifying login recovery must not take over the agent"
    );
    let (held, unattached) = held_runs(&agent.chat.host).unwrap();
    let stopped = held[&agent.chat.chat.id].stopped_ms;
    let sure = after(stopped, RETRY);
    let look = |at| {
        Continuations::default().settle_held(
            &agent.chat.host,
            &mut held.clone(),
            &unattached,
            &[],
            &BTreeMap::new(),
            at,
        )
    };
    assert_eq!(look(stopped), Some(sure));
    assert!(agent.is_held(first));
    assert_eq!(look(sure), None);
    assert!(!agent.is_held(first));

    assert_eq!(
        run_ended(&agent.chat.host, first).state,
        RunState::Succeeded
    );
    assert_eq!(
        run_ended(&agent.chat.host, second).state,
        RunState::Succeeded
    );
    let prompts = agent.chat.prompts();
    assert_eq!(prompts.len(), 4, "{prompts:?}");
    assert!(prompts[2].contains(chat::CONTINUE_SIGNED_IN), "{prompts:?}");
    assert!(
        prompts[3].contains("Follow up after sign-in"),
        "{prompts:?}"
    );
}

/// Non-automation `agent send` queued behind a missing/unexecutable CLI holds
/// Run 1 with a clear wait diagnostic (does not cascade Run 2+), and resumes
/// both prompts once the CLI is executable again.
#[test]
fn a_queued_agent_send_behind_a_missing_cli_stays_held_and_resumes_once_restored() {
    use std::os::unix::fs::PermissionsExt;
    if isolated("host::agent_execution::continuation::tests::a_queued_agent_send_behind_a_missing_cli_stays_held_and_resumes_once_restored").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    agent
        .chat
        .accounts
        .keep(&agent.chat.accounts.default, UsageStatus::Ok, 0.1);
    let id = agent.chat.chat.id;
    agent.chat.save_pane(agent.chat.session(id));
    pause(&agent.chat.handle(id));

    // Break the provider executable so reopening fails before any prompt goes.
    let cli = agent.chat.root.join("bin/claude");
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o600)).unwrap();

    let first = agent.submit("First prompt after CLI broke");
    eventually("the launch-failed run being held", || agent.is_held(first));
    let second = agent.submit("Second prompt behind launch failure");
    agent.chat.scan();

    assert!(agent.is_held(first));
    assert_eq!(
        agent.registry(|registry| registry.run_ahead_of(second).unwrap()),
        Some(first)
    );
    let Reply::Status { run, .. } = process(
        &agent.chat.host,
        Authority::default(),
        Operation::Status(agent.agent),
    )
    .unwrap() else {
        panic!("expected status reply");
    };
    assert_eq!(run.id, second);
    assert_eq!(run.state, RunState::Accepted);
    let diagnostic = run.result.diagnostic.as_deref().unwrap_or_default();
    assert!(
        diagnostic.starts_with(
            "Queued behind an earlier run: Waiting because Claude Code could not start"
        ),
        "{diagnostic}"
    );

    // Restoring the CLI respects the initial backoff, then releases Run 1 and
    // Run 2 once each.
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (held, unattached) = held_runs(&agent.chat.host).unwrap();
    let stopped = held[&id].stopped_ms;
    let backoff = after(stopped, RETRY);
    let look = |at| {
        Continuations::default().settle_held(
            &agent.chat.host,
            &mut held.clone(),
            &unattached,
            &[],
            &BTreeMap::new(),
            at,
        )
    };
    assert_eq!(look(stopped), Some(backoff));
    assert!(agent.is_held(first));
    assert_eq!(look(backoff), None);
    assert!(!agent.is_held(first));

    assert_eq!(
        run_ended(&agent.chat.host, first).state,
        RunState::Succeeded
    );
    assert_eq!(
        run_ended(&agent.chat.host, second).state,
        RunState::Succeeded
    );
    let prompts = agent.chat.prompts();
    let count = |needle: &str| {
        prompts
            .iter()
            .filter(|prompt| prompt.contains(needle))
            .count()
    };
    assert_eq!(count("First prompt after CLI broke"), 1, "{prompts:?}");
    assert_eq!(
        count("Second prompt behind launch failure"),
        1,
        "{prompts:?}"
    );
}

/// A freshly held non-Claude/Codex `Usage` run whose live handle still carries
/// the usage limit MUST stay held even when the passed `limits` map does not
/// yet contain the chat.
#[test]
fn a_freshly_held_other_provider_usage_run_stays_held_when_limits_map_is_empty() {
    if isolated("host::agent_execution::continuation::tests::a_freshly_held_other_provider_usage_run_stays_held_when_limits_map_is_empty").is_some() {
        return;
    }
    let agent = LimitedAgent::new(|_, _| {});
    let run = agent.stopped_and_undecided();
    let chat = agent.chat.chat.id;
    let handle = agent.chat.handle(chat);
    eventually("its usage failure settling on the handle", || {
        handle.failure().is_some() && handle.finished_at().is_some()
    });
    let (mut held, unattached) = held_runs(&agent.chat.host).unwrap();
    let waiting = held.get_mut(&chat).unwrap();
    waiting.agent.spec.provider = Provider::Omp;
    let at = after(waiting.stopped_ms, RETRY);
    let _ = Continuations::default().settle_held(
        &agent.chat.host,
        &mut held,
        &unattached,
        &[],
        &BTreeMap::new(),
        at,
    );
    assert!(
        held.contains_key(&chat),
        "must remain held when handle.failure() still reports a usage limit"
    );
    assert!(agent.is_held(run));
}

impl Limited {
    fn install_exited_queue_archive(&self) {
        let boot = self.host.lock().unwrap().proof().boot_id.clone();
        self.host
            .lock()
            .unwrap()
            .exited_queue_archive
            .replace(Arc::new(crate::host::chat::queue_transfer::Archive::new(
                &self.root, boot,
            )));
    }

    fn queue_prompt(&self, chat: TerminalId, text: &str) {
        self.command(
            chat,
            Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Queue,
            },
        );
    }

    fn prompt_texts(&self) -> Vec<String> {
        self.prompts()
            .into_iter()
            .map(|line| {
                let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                frame["message"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }

    fn read_exited_queue(&self, source: &chat::Session) -> Option<chat::ExitedQueue> {
        let (ServerResponse::ChatExitedQueue { queued, .. }, _, _) = process_request(
            &self.host,
            WINDOW,
            ClientRequest::ChatReadExitedQueue {
                source: source.clone(),
                execution: None,
            },
        )
        .unwrap() else {
            panic!("expected ChatExitedQueue response");
        };
        queued.map(|page| postcard::from_bytes::<chat::ExitedQueue>(&page.bytes).unwrap())
    }

    fn commit_exited_queue(&self, source: &chat::Session, queue_ids: Vec<String>) {
        let (ServerResponse::Accepted, _, _) = process_request(
            &self.host,
            WINDOW,
            ClientRequest::ChatCommitExitedQueue {
                source: source.clone(),
                queue_ids,
            },
        )
        .unwrap() else {
            panic!("expected Accepted response");
        };
    }

    fn read_retired_queue_attestation(&self, source: &chat::Session) -> Option<chat::ExitedQueue> {
        let (ServerResponse::ChatExitedQueue { queued, .. }, _, _) = process_request(
            &self.host,
            WINDOW,
            ClientRequest::ChatReadRetiredQueueAttestation {
                source: source.clone(),
            },
        )
        .unwrap() else {
            panic!("expected ChatExitedQueue response");
        };
        queued.map(|page| postcard::from_bytes::<chat::ExitedQueue>(&page.bytes).unwrap())
    }

    fn watch_queue_ended(
        &self,
        subscriber: ClientId,
    ) -> std::sync::mpsc::Receiver<(chat::Session, uuid::Uuid, bool)> {
        let queue = self.host.lock().unwrap().register_client(subscriber);
        let (sent, heard) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while let Some(outbound) = queue.pop() {
                if let crate::terminal_ipc::ServerMessage::ChatQueueEnded {
                    source,
                    execution,
                    current,
                } = outbound.into_message()
                {
                    let _ = sent.send((source, execution, current));
                }
            }
        });
        heard
    }

    /// Opens a Claude turn that pauses until `limit-release`, queues `queued`
    /// while it runs, waits for session confirmation, and returns the original
    /// handle and confirmed session descriptor before releasing the limit.
    fn open_claude_limit_turn_with_queue(
        &self,
        queued: &[&str],
    ) -> (runtime::Handle, chat::Session) {
        let original = self.handle(self.chat.id);
        eventually("the provider becoming ready", || original.is_ready());
        let history = self.history(&self.accounts.default);
        std::fs::create_dir_all(history.parent().unwrap()).unwrap();
        std::fs::write(history, TOOL_RAN).unwrap();
        self.prompt(self.chat.id, "USAGE_LIMIT LIMIT_ONCE_RELEASED");
        eventually("turn 1 open", || self.root.join("turn-open").is_file());
        eventually("session confirmed", || {
            original.confirmed_session_id().is_some()
        });
        for text in queued {
            self.queue_prompt(self.chat.id, text);
        }
        assert_eq!(self.prompt_texts(), ["USAGE_LIMIT LIMIT_ONCE_RELEASED"]);
        let original_session = self.session(self.chat.id);
        (original, original_session)
    }
}

/// A Claude prompt held locally for a usage limit moves with the conversation
/// onto another account, runs once each in order, and neither stays waiting
/// nor triggers an extra continuation prompt.
#[test]
fn a_claude_prompt_held_for_a_limit_goes_on_under_another_account_once() {
    if isolated(
        "host::agent_execution::continuation::tests::a_claude_prompt_held_for_a_limit_goes_on_under_another_account_once",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::held("1", |accounts, root| {
        std::fs::write(root.join("takes-steers"), "").unwrap();
        // Keep Account B temporarily out of usage so we can prove [P1, P2]
        // stay held on Account A before #11180 carries them to Account B.
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    chat.install_exited_queue_archive();
    let (original, original_session) = chat.open_claude_limit_turn_with_queue(&["P1", "P2"]);
    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    eventually(
        "Account A hitting the usage limit with [P1, P2] held",
        || ran_out(&original) && original.limit_held_queue(),
    );
    assert!(!original.takes_courier());
    assert!(original.takes_courier_for_limit_move());
    assert_eq!(chat.prompt_texts(), ["USAGE_LIMIT LIMIT_ONCE_RELEASED"]);
    let held_on_a: Vec<_> = original
        .snapshot(None)
        .unwrap()
        .queued_messages
        .into_iter()
        .map(|message| message.text)
        .collect();
    assert_eq!(held_on_a, ["P1", "P2"]);

    // Give Account B room and let #11180 carry the conversation on.
    chat.accounts
        .keep(&chat.accounts.other, UsageStatus::Ok, 0.1);
    chat.look_now();
    let successor = chat.assert_moved();
    assert_ne!(successor, chat.chat.id);
    let next = chat.handle(successor);
    eventually("P1 and P2 running on Account B and settling idle", || {
        chat.prompts().len() == 3 && next.takes_courier()
    });
    for _ in 0..3 {
        chat.scan();
    }
    assert_eq!(
        chat.prompt_texts(),
        ["USAGE_LIMIT LIMIT_ONCE_RELEASED", "P1", "P2"],
        "P1 and P2 must run exactly once each in order on Account B with no CONTINUE_ON_ACCOUNT prompt"
    );
    assert!(next.is_idle());
    assert!(next.snapshot(None).unwrap().queued_messages.is_empty());
    let successor_session = chat.session(successor);
    assert!(chat.read_exited_queue(&original_session).is_none());
    assert!(chat.read_exited_queue(&successor_session).is_none());
    assert!(original.snapshot(None).unwrap().queued_messages.is_empty());
    assert!(chat.wait().is_none());
}

/// Manual continue_on accepts a Claude chat whose queue is held for a usage
/// limit, moves it to the chosen account, sends [P1, P2] once each, and leaves
/// no archived or waiting duplicate.
#[test]
fn continue_on_moves_a_claude_chat_with_a_limit_held_queue_and_sends_it_once() {
    if isolated(
        "host::agent_execution::continuation::tests::continue_on_moves_a_claude_chat_with_a_limit_held_queue_and_sends_it_once",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::held("0", |_, root| {
        std::fs::write(root.join("takes-steers"), "").unwrap();
    });
    chat.install_exited_queue_archive();
    let (original, original_session) = chat.open_claude_limit_turn_with_queue(&["P1", "P2"]);
    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    eventually(
        "Account A hitting the usage limit with [P1, P2] held",
        || ran_out(&original) && original.limit_held_queue(),
    );
    chat.settled();
    chat.assert_stays(1);

    assert_eq!(
        chat.continue_on(chat.chat.id, &chat.accounts.other),
        Ok(ChatContinueOnReply::Continued)
    );
    let successor = chat.assert_moved();
    let next = chat.handle(successor);
    eventually("P1 and P2 running on Account B and settling idle", || {
        chat.prompts().len() == 3 && next.takes_courier()
    });
    for _ in 0..3 {
        chat.scan();
    }
    assert_eq!(
        chat.prompt_texts(),
        ["USAGE_LIMIT LIMIT_ONCE_RELEASED", "P1", "P2"]
    );
    assert!(next.is_idle());
    assert!(next.snapshot(None).unwrap().queued_messages.is_empty());
    let successor_session = chat.session(successor);
    assert!(chat.read_exited_queue(&original_session).is_none());
    assert!(chat.read_exited_queue(&successor_session).is_none());
    assert!(original.snapshot(None).unwrap().queued_messages.is_empty());
}

/// A reader Stop outranks a usage limit (`limit_held_queue() == false`), so
/// neither #11180 nor manual continue_on auto-sends a Stop-held prompt.
#[test]
fn a_claude_prompt_held_by_a_reader_stop_does_not_auto_send_across_a_limit() {
    if isolated(
        "host::agent_execution::continuation::tests::a_claude_prompt_held_by_a_reader_stop_does_not_auto_send_across_a_limit",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::held("1", |_, root| {
        std::fs::write(root.join("takes-steers"), "").unwrap();
    });
    let (original, _) = chat.open_claude_limit_turn_with_queue(&["P1"]);
    // Reader Stop upgrades the queue hold to ForReader before the usage limit
    // result settles.
    original.command(Command::Interrupt).unwrap();
    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    eventually("Account A finishing at the usage limit", || {
        ran_out(&original)
    });
    assert!(!original.limit_held_queue());
    assert!(!original.takes_courier_for_limit_move());
    assert!(original.snapshot(None).unwrap().capabilities.queue_holds);
    chat.assert_stays(1);
    chat.assert_refused(&chat.accounts.other, "message waiting");
    assert_eq!(chat.prompt_texts(), ["USAGE_LIMIT LIMIT_ONCE_RELEASED"]);
}

/// If Account B refuses to start after Account A closed, the carried Claude
/// queue remains durably recoverable in the host archive (with the stale
/// local RAM copy cleared) so [P1, P2] are never silently lost.
#[test]
fn a_failed_account_move_keeps_the_limit_held_claude_queue_recoverable() {
    if isolated(
        "host::agent_execution::continuation::tests::a_failed_account_move_keeps_the_limit_held_claude_queue_recoverable",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::held("0", |accounts, root| {
        std::fs::write(root.join("takes-steers"), "").unwrap();
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("refuse-start"), "").unwrap();
    });
    chat.install_exited_queue_archive();
    let (original, original_session) = chat.open_claude_limit_turn_with_queue(&["P1", "P2"]);
    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    eventually(
        "Account A hitting the usage limit with [P1, P2] held",
        || ran_out(&original) && original.limit_held_queue(),
    );
    chat.settled();

    chat.assert_refused(&chat.accounts.other, "didn't move to that account");
    assert!(original.is_completed());
    assert!(
        original.exited_recovery_queue().is_none(),
        "local handle clears its stale RAM copy once archived durably"
    );
    let archived = chat
        .read_exited_queue(&original_session)
        .expect("archive keeps exited queue after failed move");
    let archived_texts: Vec<_> = archived
        .messages
        .into_iter()
        .map(|message| message.text)
        .collect();
    assert_eq!(archived_texts, ["P1", "P2"]);
    // Closing the closed original while the archived receipt is uncommitted
    // must succeed without failing `retain_beside` or losing `[P1, P2]`.
    assert!(matches!(
        process_request(
            &chat.host,
            WINDOW,
            ClientRequest::ChatClose {
                chat_id: original_session.id,
            },
        )
        .unwrap(),
        (ServerResponse::ChatClosed { .. }, _, _)
    ));
    let after_close = chat
        .read_exited_queue(&original_session)
        .expect("archive still holds [P1, P2] after ChatClose on original");
    let after_close_texts: Vec<_> = after_close
        .messages
        .into_iter()
        .map(|message| message.text)
        .collect();
    assert_eq!(after_close_texts, ["P1", "P2"]);
    assert_eq!(chat.prompt_texts(), ["USAGE_LIMIT LIMIT_ONCE_RELEASED"]);
}

/// When the chat's own account resets while a Claude queue is held for a usage
/// limit, the actor-guarded `send_limit_held_queue_now` runs [P1, P2] once
/// each without sending `CONTINUE_PAST_LIMIT`.
#[test]
fn same_account_reset_sends_limit_held_queue_once() {
    if isolated(
        "host::agent_execution::continuation::tests::same_account_reset_sends_limit_held_queue_once",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::held("1", |accounts, root| {
        std::fs::write(root.join("takes-steers"), "").unwrap();
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    let (original, _) = chat.open_claude_limit_turn_with_queue(&["P1", "P2"]);
    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    eventually(
        "Account A hitting the usage limit with [P1, P2] held",
        || ran_out(&original) && original.limit_held_queue(),
    );
    chat.settled();
    assert!(chat.wait().is_some());
    assert_eq!(chat.prompt_texts(), ["USAGE_LIMIT LIMIT_ONCE_RELEASED"]);

    chat.account_is_back();
    eventually(
        "P1 and P2 running on Account A after reset and settling idle",
        || {
            chat.scan();
            chat.prompts().len() == 3 && original.takes_courier()
        },
    );
    eventually("the wait ending", || {
        chat.scan();
        chat.wait().is_none()
    });
    assert_eq!(
        chat.prompt_texts(),
        ["USAGE_LIMIT LIMIT_ONCE_RELEASED", "P1", "P2"]
    );
    assert!(original.is_idle());
    assert!(original.snapshot(None).unwrap().queued_messages.is_empty());
}

/// The actor-side guard on `send_limit_held_queue_now` refuses if a reader
/// Stop upgraded a usage-limit-held queue to `ForReader` before dispatch.
#[test]
fn send_limit_held_queue_now_refuses_after_idle_stop() {
    if isolated(
        "host::agent_execution::continuation::tests::send_limit_held_queue_now_refuses_after_idle_stop",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::held("0", |_, root| {
        std::fs::write(root.join("takes-steers"), "").unwrap();
    });
    let (original, _) = chat.open_claude_limit_turn_with_queue(&["P1"]);
    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    eventually("Account A hitting the usage limit with P1 held", || {
        ran_out(&original) && original.limit_held_queue()
    });
    original.command(Command::Interrupt).unwrap();
    eventually("Stop clearing limit_held_queue", || {
        !original.limit_held_queue()
    });
    assert!(matches!(
        original.send_limit_held_queue_now(),
        Err(runtime::Rejection::Refused(_))
    ));
    assert_eq!(chat.prompt_texts(), ["USAGE_LIMIT LIMIT_ONCE_RELEASED"]);
}

fn assert_carried_queue_archived_before_successor_ready(retained: bool) {
    let chat = Limited::held("0", |accounts, root| {
        std::fs::write(root.join("takes-steers"), "").unwrap();
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("refuse-start"), "").unwrap();
    });
    chat.install_exited_queue_archive();
    let (original, original_session) = chat.open_claude_limit_turn_with_queue(&["P1", "P2", "P3"]);
    assert_eq!(original.actor_identity().is_some(), retained);
    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    eventually(
        "Account A hitting the usage limit with [P1, P2, P3] held",
        || ran_out(&original) && original.limit_held_queue(),
    );
    chat.settled();

    let retained_queue_path = retained.then(|| {
        let record = original.actor_identity().expect("retained actor").record;
        crate::daemon::holder_registry::directory(crate::daemon::holder_registry::Kind::Native)
            .unwrap()
            .join(format!(
                "{}-{}-{}.final-queue",
                record.terminal, record.holder.pid, record.holder.start
            ))
    });
    let boot = chat.host.lock().unwrap().proof().boot_id.clone();
    let archive_root = chat.root.clone();
    let other_account = chat.accounts.other.clone();
    let original_for_hook = original_session.clone();
    let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed_hook = Arc::clone(&observed);
    *crate::host::chat::AFTER_CARRIED_QUEUE_ARCHIVED
        .lock()
        .unwrap() = Some(Box::new(move |handle, source, _execution| {
        let fresh = crate::host::chat::queue_transfer::Archive::new(&archive_root, boot);
        let from_original = fresh
            .read_for_test(&original_for_hook, None)
            .unwrap()
            .expect("fresh archive must load [P1, P2, P3] for original before successor ready");
        let original_texts: Vec<_> = from_original
            .messages
            .into_iter()
            .map(|message| message.text)
            .collect();
        assert_eq!(original_texts, ["P1", "P2", "P3"]);

        let mut moved = source.account_successor();
        moved.proof = source.proof.clone();
        other_account.bind_launch(&mut moved.launch.recipe).unwrap();
        let from_moved = fresh
            .read_for_test(&moved, None)
            .unwrap()
            .expect("fresh archive must load [P1, P2, P3] for moved successor session");
        let moved_texts: Vec<_> = from_moved
            .messages
            .into_iter()
            .map(|message| message.text)
            .collect();
        assert_eq!(moved_texts, ["P1", "P2", "P3"]);

        if retained {
            let record = handle.actor_identity().expect("retained actor").record;
            let queue_path = crate::daemon::holder_registry::directory(
                crate::daemon::holder_registry::Kind::Native,
            )
            .unwrap()
            .join(format!(
                "{}-{}-{}.final-queue",
                record.terminal, record.holder.pid, record.holder.start
            ));
            assert!(
                queue_path.is_file(),
                "retained .final-queue must remain untouched before successor is ready"
            );
            let strict_texts: Vec<_> = handle
                .read_carried_limit_queue()
                .unwrap()
                .into_iter()
                .map(|message| message.text)
                .collect();
            assert_eq!(strict_texts, ["P1", "P2", "P3"]);
        }
        observed_hook.store(true, std::sync::atomic::Ordering::Release);
    }));

    chat.assert_refused(&chat.accounts.other, "didn't move to that account");
    *crate::host::chat::AFTER_CARRIED_QUEUE_ARCHIVED
        .lock()
        .unwrap() = None;
    assert!(
        observed.load(std::sync::atomic::Ordering::Acquire),
        "expected archival hook to run before start_successor"
    );
    if let Some(queue_path) = retained_queue_path {
        assert!(
            !queue_path.exists(),
            "release_for_person must clear .final-queue so no duplicate durable copy remains"
        );
    }
    let released = chat
        .read_exited_queue(&original_session)
        .expect("exited_queue_archive holds the single durable copy after release_for_person");
    let released_texts: Vec<_> = released
        .messages
        .into_iter()
        .map(|message| message.text)
        .collect();
    assert_eq!(released_texts, ["P1", "P2", "P3"]);
    assert_eq!(chat.prompt_texts(), ["USAGE_LIMIT LIMIT_ONCE_RELEASED"]);
}

/// A daemon crash between closing the original and starting the successor keeps
/// [P1, P2, P3] durably in `exited_queue_archive` for both the original and a
/// moved session (local actor).
#[test]
fn carried_queue_survives_daemon_loss_between_close_and_successor_ready_local() {
    if isolated(
        "host::agent_execution::continuation::tests::carried_queue_survives_daemon_loss_between_close_and_successor_ready_local",
    )
    .is_some()
    {
        return;
    }
    assert_carried_queue_archived_before_successor_ready(false);
}

/// Same as above through a retained Claude helper: before the successor is
/// ready, `exited_queue_archive` holds [P1, P2, P3] on disk and `.final-queue`
/// is untouched.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn carried_queue_survives_daemon_loss_between_close_and_successor_ready_retained() {
    if isolated_retained() {
        return;
    }
    assert_carried_queue_archived_before_successor_ready(true);
}

/// `P1` stays saved until it is handed over. If the daemon ends after that and
/// before `P2`:
/// - `WaitPhase::Asking` was persisted before `P1`, so a restart/scan never
///   sends `CONTINUE_ON_ACCOUNT` on top of `P1`.
/// - `P1` ran once.
/// - A fresh `Archive::new` loads `[P2, P3]` (without `P1`) readable on `started`.
#[test]
fn carried_queue_survives_daemon_loss_between_submits() {
    if isolated(
        "host::agent_execution::continuation::tests::carried_queue_survives_daemon_loss_between_submits",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::held("1", |accounts, root| {
        std::fs::write(root.join("takes-steers"), "").unwrap();
        accounts.keep(&accounts.other, UsageStatus::Limited, 1.0);
    });
    chat.install_exited_queue_archive();
    let (original, _) = chat.open_claude_limit_turn_with_queue(&["P1", "P2", "P3"]);
    let original_execution = chat
        .host
        .lock()
        .unwrap()
        .chats
        .get(&chat.chat.id)
        .unwrap()
        .execution_instance();
    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    eventually(
        "Account A hitting the usage limit with [P1, P2, P3] held",
        || ran_out(&original) && original.limit_held_queue(),
    );
    chat.settled();
    assert!(chat.wait().is_some());

    // A daemon that ends before the successor has taken P1 still has it saved.
    let before = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&before);
    let (root, boot) = (
        chat.root.clone(),
        chat.host.lock().unwrap().proof().boot_id.clone(),
    );
    *BEFORE_CARRIED_SUBMIT.lock().unwrap() = Some(Box::new(move |started, message, _| {
        let saved = crate::host::chat::queue_transfer::Archive::new(&root, boot.clone())
            .read_for_test(started, None)
            .unwrap()
            .map(|queue| {
                queue
                    .messages
                    .into_iter()
                    .map(|message| message.text)
                    .collect::<Vec<_>>()
            });
        seen.lock()
            .unwrap()
            .get_or_insert((message.text.clone(), saved));
        None
    }));
    // Simulate daemon termination once P1 is handed over.
    *AFTER_CARRIED_SUBMIT.lock().unwrap() = Some(Box::new(|_started, sent_any| sent_any));
    chat.accounts
        .keep(&chat.accounts.other, UsageStatus::Ok, 0.1);
    chat.look_now();
    let successor = chat.assert_moved();
    *AFTER_CARRIED_SUBMIT.lock().unwrap() = None;
    *BEFORE_CARRIED_SUBMIT.lock().unwrap() = None;
    assert_eq!(
        before.lock().unwrap().take(),
        Some((
            "P1".to_owned(),
            Some(["P1", "P2", "P3"].map(str::to_owned).to_vec())
        ))
    );
    let next = chat.handle(successor);
    eventually("P1 running on Account B and settling idle", || {
        chat.prompts().len() == 2 && next.is_idle()
    });
    let saved_wait = chat.wait().expect("WaitPhase::Asking remains persisted");
    assert_eq!(saved_wait.phase, WaitPhase::Asking);
    assert!(saved_wait.unsaid.is_none());

    // Scanning again never sends CONTINUE_ON_ACCOUNT or replays P1.
    for _ in 0..3 {
        chat.scan();
    }
    assert_eq!(
        chat.prompt_texts(),
        ["USAGE_LIMIT LIMIT_ONCE_RELEASED", "P1"]
    );

    // A fresh daemon loading the archive from disk sees only [P2, P3] on `started`.
    let boot = chat.host.lock().unwrap().proof().boot_id.clone();
    let successor_session = chat.session(successor);
    let successor_execution = chat
        .host
        .lock()
        .unwrap()
        .chats
        .get(&successor)
        .unwrap()
        .execution_instance();
    let fresh = crate::host::chat::queue_transfer::Archive::new(&chat.root, boot);
    let remainder = fresh
        .read_for_test(&successor_session, None)
        .unwrap()
        .expect("fresh archive must hold [P2, P3] after crash between submits");
    let texts: Vec<_> = remainder
        .messages
        .into_iter()
        .map(|message| message.text)
        .collect();
    assert_eq!(texts, ["P2", "P3"]);
    assert_eq!(
        fresh.prior_execution_for_test(&successor_session, &successor_session, successor_execution),
        Some(original_execution)
    );
}

fn assert_mid_queue_failure_surfaces_remainder(forced_error: runtime::Rejection) {
    let chat = Limited::held("0", |_, root| {
        std::fs::write(root.join("takes-steers"), "").unwrap();
    });
    chat.install_exited_queue_archive();
    let (original, original_session) = chat.open_claude_limit_turn_with_queue(&["P1", "P2", "P3"]);
    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    eventually(
        "Account A hitting the usage limit with [P1, P2, P3] held",
        || ran_out(&original) && original.limit_held_queue(),
    );
    chat.settled();

    let subscriber = 9_101;
    let announcements = chat.watch_queue_ended(subscriber);
    let host_for_hook = Arc::clone(&chat.host);
    let mut forced = Some(forced_error);
    *BEFORE_CARRIED_SUBMIT.lock().unwrap() = Some(Box::new(move |started, message, sent_any| {
        if !sent_any {
            if let Some(record) = host_for_hook.lock().unwrap().chats.get(&started.id) {
                record.stream().subscribers.insert(subscriber, true);
            }
            return None;
        }
        if message.text == "P2" {
            return Some(Err(forced.take().expect("forced error used once")));
        }
        None
    }));

    assert_eq!(
        chat.continue_on(chat.chat.id, &chat.accounts.other),
        Ok(ChatContinueOnReply::Continued)
    );
    *BEFORE_CARRIED_SUBMIT.lock().unwrap() = None;
    let successor = chat.assert_moved();
    let next = chat.handle(successor);
    eventually("P1 finishing on Account B", || {
        chat.prompts().len() == 2 && next.is_idle()
    });

    let (announced_source, _execution, current) = announcements
        .recv_timeout(Duration::from_secs(5))
        .expect("attached subscriber on started must receive ChatQueueEnded");
    assert_eq!(announced_source.id, successor);
    assert!(!current);

    let successor_session = chat.session(successor);
    let recovered = chat
        .read_exited_queue(&successor_session)
        .expect("ChatReadExitedQueue on started must return [P2, P3]");
    let texts: Vec<_> = recovered
        .messages
        .iter()
        .map(|message| message.text.clone())
        .collect();
    assert_eq!(texts, ["P2", "P3"]);
    let ids: Vec<_> = recovered
        .messages
        .into_iter()
        .map(|message| message.id)
        .collect();

    // Closing the closed original while `[P2, P3]` is uncommitted must succeed
    // without failing `retain_beside` or resurrecting already-sent `P1`.
    assert!(matches!(
        process_request(
            &chat.host,
            WINDOW,
            ClientRequest::ChatClose {
                chat_id: original_session.id,
            },
        )
        .unwrap(),
        (ServerResponse::ChatClosed { .. }, _, _)
    ));
    let still_remainder = chat
        .read_exited_queue(&successor_session)
        .expect("archive must still hold only [P2, P3] after ChatClose on original");
    let still_texts: Vec<_> = still_remainder
        .messages
        .into_iter()
        .map(|message| message.text)
        .collect();
    assert_eq!(still_texts, ["P2", "P3"]);

    chat.commit_exited_queue(&successor_session, ids);
    assert!(chat.read_exited_queue(&successor_session).is_none());
    assert!(chat.read_exited_queue(&original_session).is_none());

    for _ in 0..3 {
        chat.scan();
    }
    assert_eq!(
        chat.prompt_texts(),
        ["USAGE_LIMIT LIMIT_ONCE_RELEASED", "P1"]
    );
}

/// If `P2` is refused after `P1` is accepted, `[P2, P3]` is broadcast live to
/// attached subscribers on `started`, readable and committable via
/// `ChatReadExitedQueue` / `ChatCommitExitedQueue`, with zero auto-retry.
#[test]
fn carried_queue_refused_mid_queue_surfaces_remainder_to_attached_subscriber() {
    if isolated(
        "host::agent_execution::continuation::tests::carried_queue_refused_mid_queue_surfaces_remainder_to_attached_subscriber",
    )
    .is_some()
    {
        return;
    }
    assert_mid_queue_failure_surfaces_remainder(runtime::Rejection::Refused(
        "provider refused P2".into(),
    ));
}

/// If `P2` is unacknowledged after `P1` is accepted, `[P2, P3]` (including
/// `P2`'s exact text) is broadcast to attached subscribers on `started` so the
/// person sees `P2` with Claude's uncertain-delivery warning and no auto-retry.
#[test]
fn carried_queue_unacknowledged_mid_queue_surfaces_exact_message_to_attached_subscriber() {
    if isolated(
        "host::agent_execution::continuation::tests::carried_queue_unacknowledged_mid_queue_surfaces_exact_message_to_attached_subscriber",
    )
    .is_some()
    {
        return;
    }
    assert_mid_queue_failure_surfaces_remainder(runtime::Rejection::Unacknowledged(
        chat::failure::COMMAND_UNACKNOWLEDGED.into(),
    ));
}

/// Through a retained Claude helper (`Owner::Remote`, `.final` + `.final-queue`):
/// - Before `started` is ready, `.final-queue` on `original` is untouched.
/// - On `P1` accepted + `P2` refused on retained `started`, `.final-queue` on
///   `original` is cleared (`ChatReadRetiredQueueAttestation` returns `None`),
///   and `[P2, P3]` are in `exited_queue_archive` and delivered to BOTH
///   attached AND reattaching subscribers on retained `started`.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn retained_carried_queue_mid_failure_clears_retired_receipt_and_surfaces_on_successor() {
    if isolated_retained() {
        return;
    }
    let chat = Limited::held("0", |_, root| {
        std::fs::write(root.join("takes-steers"), "").unwrap();
    });
    chat.install_exited_queue_archive();
    let (original, original_session) = chat.open_claude_limit_turn_with_queue(&["P1", "P2", "P3"]);
    let original_record = original
        .actor_identity()
        .expect("retained actor identity")
        .record;
    let final_queue_path =
        crate::daemon::holder_registry::directory(crate::daemon::holder_registry::Kind::Native)
            .unwrap()
            .join(format!(
                "{}-{}-{}.final-queue",
                original_record.terminal, original_record.holder.pid, original_record.holder.start
            ));
    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    eventually(
        "Account A hitting the usage limit with [P1, P2, P3] held",
        || ran_out(&original) && original.limit_held_queue(),
    );
    chat.settled();

    let untouched_before_ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let untouched_hook = Arc::clone(&untouched_before_ready);
    let queue_path_for_hook = final_queue_path.clone();
    *crate::host::chat::AFTER_CARRIED_QUEUE_ARCHIVED
        .lock()
        .unwrap() = Some(Box::new(move |_handle, _source, _execution| {
        assert!(
            queue_path_for_hook.is_file(),
            ".final-queue must not be deleted before successor is ready"
        );
        untouched_hook.store(true, std::sync::atomic::Ordering::Release);
    }));

    let subscriber = 9_102;
    let live_announcements = chat.watch_queue_ended(subscriber);
    let host_for_hook = Arc::clone(&chat.host);
    let mut refused = Some(runtime::Rejection::Refused("retained P2 refused".into()));
    *BEFORE_CARRIED_SUBMIT.lock().unwrap() = Some(Box::new(move |started, message, sent_any| {
        if !sent_any {
            if let Some(record) = host_for_hook.lock().unwrap().chats.get(&started.id) {
                record.stream().subscribers.insert(subscriber, true);
            }
            return None;
        }
        if message.text == "P2" {
            return Some(Err(refused.take().expect("forced refusal used once")));
        }
        None
    }));

    assert_eq!(
        chat.continue_on(chat.chat.id, &chat.accounts.other),
        Ok(ChatContinueOnReply::Continued)
    );
    *BEFORE_CARRIED_SUBMIT.lock().unwrap() = None;
    *crate::host::chat::AFTER_CARRIED_QUEUE_ARCHIVED
        .lock()
        .unwrap() = None;
    assert!(untouched_before_ready.load(std::sync::atomic::Ordering::Acquire));

    let successor = chat.assert_moved();
    let next = chat.handle(successor);
    assert!(next.actor_identity().is_some(), "successor is retained");
    eventually("P1 finishing on retained Account B", || {
        chat.prompts().len() == 2 && next.is_idle()
    });

    // `.final-queue` on original is cleared as soon as custody moves onto `started`.
    assert!(!final_queue_path.exists());

    // Attached subscriber on retained `started` received `ChatQueueEnded { current: false }`.
    let (live_source, _, live_current) = live_announcements
        .recv_timeout(Duration::from_secs(5))
        .expect("live subscriber on retained started must receive ChatQueueEnded");
    assert_eq!(live_source.id, successor);
    assert!(!live_current);

    // A reattaching subscriber on retained `started` also receives `ChatQueueEnded { current: false }`.
    let reattach_client = 9_103;
    let reattach_announcements = chat.watch_queue_ended(reattach_client);
    let successor_session = chat.session(successor);
    let (ServerResponse::ChatAttached { .. }, _, _) = process_request(
        &chat.host,
        reattach_client,
        ClientRequest::ChatAttach {
            session: successor_session.clone(),
        },
    )
    .unwrap() else {
        panic!("expected ChatAttached on retained successor");
    };
    let (reattach_source, _, reattach_current) = reattach_announcements
        .recv_timeout(Duration::from_secs(5))
        .expect("reattaching subscriber on retained started must receive ChatQueueEnded");
    assert_eq!(reattach_source.id, successor);
    assert!(!reattach_current);

    // Reading and committing on retained `started` returns `[P2, P3]` and clears it.
    let recovered = chat
        .read_exited_queue(&successor_session)
        .expect("retained started must expose [P2, P3]");
    let texts: Vec<_> = recovered
        .messages
        .iter()
        .map(|message| message.text.clone())
        .collect();
    assert_eq!(texts, ["P2", "P3"]);
    let ids: Vec<_> = recovered
        .messages
        .into_iter()
        .map(|message| message.id)
        .collect();
    chat.commit_exited_queue(&successor_session, ids);
    assert!(chat.read_exited_queue(&successor_session).is_none());

    // Only after verifying `started` (closing `original` cascades to its moved
    // successor via `closed_wherever`), close `original` and confirm retired
    // queue attestation returns `None`.
    assert!(matches!(
        process_request(
            &chat.host,
            WINDOW,
            ClientRequest::ChatClose {
                chat_id: original_session.id,
            },
        )
        .unwrap(),
        (ServerResponse::ChatClosed { .. }, _, _)
    ));
    assert!(
        !chat
            .host
            .lock()
            .unwrap()
            .chats
            .contains_key(&original_session.id)
    );
    assert!(
        chat.read_retired_queue_attestation(&original_session)
            .is_none()
    );
}

/// A move left [P3] in the conversation's receipt, and no window has taken it
/// when the conversation's helper ends with [P2] queued. Reopening the chat
/// brings back both: [P2] as it is prepared, and [P3] once it has started,
/// without waiting for a window to attach.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_reopened_chat_gets_its_helpers_queue_beside_an_untaken_receipt() {
    if isolated_retained() {
        return;
    }
    let chat = Limited::held("0", |_, root| {
        std::fs::write(root.join("takes-steers"), "").unwrap();
    });
    chat.install_exited_queue_archive();
    let (ended, _) = chat.open_claude_limit_turn_with_queue(&["P2"]);
    assert!(ended.actor_identity().is_some(), "the chat is retained");
    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    eventually("the usage limit with [P2] held", || {
        ran_out(&ended) && ended.limit_held_queue()
    });
    chat.settled();

    let source = chat.session(chat.chat.id);
    let mut moved_from = source.clone();
    moved_from.id = TerminalId::new();
    chat.host
        .exited_queue_archive()
        .retain_for_test(
            moved_from.clone(),
            moved_from,
            uuid::Uuid::new_v4(),
            chat::ExitedQueue {
                messages: vec![chat::QueuedMessage::new("refused-p3".into(), "P3".into())],
                confirmed_session: source.launch.session_id.clone(),
                account_scope: None,
            },
        )
        .unwrap();
    assert!(matches!(
        process_request(
            &chat.host,
            WINDOW,
            ClientRequest::ChatClose { chat_id: source.id },
        )
        .unwrap(),
        (ServerResponse::ChatClosed { .. }, _, _)
    ));

    let (
        ServerResponse::ChatResumePreparedWithQueue {
            queued, prepared, ..
        },
        _,
        _,
    ) = process_request(
        &chat.host,
        WINDOW,
        ClientRequest::ChatPrepareResumeWithQueue {
            source: source.clone(),
        },
    )
    .unwrap()
    else {
        panic!("expected ChatResumePreparedWithQueue response");
    };
    let texts = |queue: chat::ExitedQueue| {
        queue
            .messages
            .into_iter()
            .map(|message| message.text)
            .collect::<Vec<_>>()
    };
    let queued = queued.expect("the helper's own queue must come back");
    assert_eq!(texts(postcard::from_bytes(&queued.bytes).unwrap()), ["P2"]);

    // The start announces the receipt, which still holds the other one.
    let reopened = 9_201;
    let announced = chat.watch_queue_ended(reopened);
    let (
        ServerResponse::ChatAttached {
            session: started, ..
        },
        _,
        _,
    ) = process_request(
        &chat.host,
        reopened,
        ClientRequest::ChatStart {
            session: prepared.unwrap(),
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap()
    else {
        panic!("expected ChatAttached for the reopened chat");
    };
    let (announced_on, execution, current) = announced
        .recv_timeout(Duration::from_secs(5))
        .expect("the start must announce the untaken receipt");
    assert_eq!(announced_on.id, started.id);
    assert!(!current);

    // A window attaching before it is taken hears of the same receipt, which
    // is what a window tells a repeat by.
    let attach = |client| {
        let heard = chat.watch_queue_ended(client);
        let (ServerResponse::ChatAttached { .. }, _, _) = process_request(
            &chat.host,
            client,
            ClientRequest::ChatAttach {
                session: chat.session(started.id),
            },
        )
        .unwrap() else {
            panic!("expected ChatAttached");
        };
        heard
    };
    let (_, again, _) = attach(9_202)
        .recv_timeout(Duration::from_secs(5))
        .expect("the receipt is still untaken");
    assert_eq!(again, execution);

    let queue = chat
        .read_exited_queue(&announced_on)
        .expect("the receipt can be read as the reopened chat");
    let ids = queue.messages.iter().map(|it| it.id.clone()).collect();
    assert_eq!(texts(queue), ["P3"]);
    chat.commit_exited_queue(&announced_on, ids);
    assert!(chat.read_exited_queue(&announced_on).is_none());
    // Once taken, nothing is announced again.
    assert!(
        attach(9_203)
            .recv_timeout(Duration::from_millis(200))
            .is_err()
    );
}

/// Deleting or corrupting a retained helper's `.final-queue` makes
/// `recover_account` return `Err(AccountSwitchSourceClosed)`, starts zero
/// successors, sends zero `CONTINUE_ON_ACCOUNT`, leaves `.final` untouched, and
/// lets go of the queue, which the windows on the original are told of.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn corrupt_retained_final_queue_stops_account_move_without_starting_successor() {
    if isolated_retained() {
        return;
    }
    let chat = Limited::held("0", |_, root| {
        std::fs::write(root.join("takes-steers"), "").unwrap();
    });
    chat.install_exited_queue_archive();
    let (original, _) = chat.open_claude_limit_turn_with_queue(&["P1", "P2"]);
    let original_record = original
        .actor_identity()
        .expect("retained actor identity")
        .record;
    let native_dir =
        crate::daemon::holder_registry::directory(crate::daemon::holder_registry::Kind::Native)
            .unwrap();
    let stem = format!(
        "{}-{}-{}",
        original_record.terminal, original_record.holder.pid, original_record.holder.start
    );
    let final_path = native_dir.join(format!("{stem}.final"));
    let final_queue_path = native_dir.join(format!("{stem}.final-queue"));
    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    eventually(
        "Account A hitting the usage limit with [P1, P2] held",
        || ran_out(&original) && original.limit_held_queue(),
    );
    chat.settled();

    let subscriber = 9_301;
    let announcements = chat.watch_queue_ended(subscriber);
    let execution = {
        let state = chat.host.lock().unwrap();
        let record = &state.chats[&chat.chat.id];
        record.stream().subscribers.insert(subscriber, true);
        record.execution_instance()
    };
    let source = chat.session(chat.chat.id);
    let generation = original.snapshot(None).unwrap().generation;
    let mut replacement = source.account_successor();
    chat.accounts
        .other
        .bind_launch(&mut replacement.launch.recipe)
        .unwrap();

    *crate::host::chat::BEFORE_CARRIED_QUEUE_READ.lock().unwrap() = Some(Box::new(move |_| {
        assert!(
            final_queue_path.is_file(),
            "retained helper must have published .final-queue before strict read"
        );
        std::fs::write(&final_queue_path, b"corrupted-final-queue-payload").unwrap();
    }));

    let mut carried_queue = None;
    let result = crate::host::chat::recover_account(
        &chat.host,
        WINDOW,
        source,
        replacement,
        Some(crate::host::chat::AutomaticSwitch {
            generation,
            shared: None,
            until: Instant::now() + Duration::from_secs(10),
            withdrawn: &|| false,
            chosen: true,
            keeps_settings: false,
            carried_queue: Some(&mut carried_queue),
        }),
        Default::default(),
    );
    *crate::host::chat::BEFORE_CARRIED_QUEUE_READ.lock().unwrap() = None;

    let error = result.expect_err("corrupt .final-queue must stop the account move");
    assert_eq!(error.code, ProtocolErrorCode::AccountSwitchSourceClosed);
    assert!(carried_queue.is_none());
    let (announced, ended, _) = announcements
        .recv_timeout(Duration::from_secs(5))
        .expect("windows on the original are told that its queue is theirs again");
    assert_eq!((announced.id, ended), (chat.chat.id, execution));
    assert_eq!(
        chat.starts(&chat.accounts.other),
        0,
        "must not start any successor when reading the held queue fails"
    );
    assert_eq!(
        chat.prompt_texts(),
        ["USAGE_LIMIT LIMIT_ONCE_RELEASED"],
        "must not send CONTINUE_ON_ACCOUNT"
    );
    assert!(
        final_path.is_file() || final_path.with_extension("final-spared").is_file(),
        ".final receipt must remain untouched on disk"
    );
}

/// Refusing manual `continue_on` for a signed-out Claude chat with a message
/// waiting tells the person to sign in again or send/remove the waiting
/// messages, and does not tell them to "Try again once it stops".
#[test]
fn sign_in_held_queue_continue_on_refusal_mentions_sign_in_and_waiting_messages() {
    if isolated(
        "host::agent_execution::continuation::tests::sign_in_held_queue_continue_on_refusal_mentions_sign_in_and_waiting_messages",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::held("0", |accounts, root| {
        std::fs::write(root.join("takes-steers"), "").unwrap();
        accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
    });
    let original = chat.handle(chat.chat.id);
    eventually("the provider becoming ready", || original.is_ready());
    let history = chat.history(&chat.accounts.default);
    std::fs::create_dir_all(history.parent().unwrap()).unwrap();
    std::fs::write(history, TOOL_RAN).unwrap();
    chat.prompt(chat.chat.id, "SIGNED_OUT SIGNED_OUT_ONCE_RELEASED");
    eventually("turn 1 open", || chat.root.join("turn-open").is_file());
    eventually("session confirmed", || {
        original.confirmed_session_id().is_some()
    });
    chat.queue_prompt(chat.chat.id, "P1");
    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    eventually(
        "Account A failing authentication with P1 held for sign-in",
        || {
            original.is_idle()
                && super::signed_out(Provider::Claude, &original)
                && !original.limit_held_queue()
                && !original.snapshot(None).unwrap().queued_messages.is_empty()
        },
    );

    let refusal = chat
        .continue_on(chat.chat.id, &chat.accounts.other)
        .expect_err("sign-in held queue must refuse manual account move");
    assert!(refusal.contains("Sign in again"), "{refusal}");
    assert!(
        refusal.contains("send or remove the waiting messages"),
        "{refusal}"
    );
    assert!(
        !refusal.contains("Try again once it stops"),
        "idle held queue refusal must not tell the person to wait for it to stop: {refusal}"
    );
}

impl Limited {
    /// A Claude conversation whose login ran out in its first turn, with "P1"
    /// queued behind it.
    fn signed_out_with_queue() -> (Self, runtime::Handle) {
        let chat = Self::held("0", |accounts, root| {
            std::fs::write(root.join("takes-steers"), "").unwrap();
            accounts.keep(&accounts.default, UsageStatus::Ok, 0.1);
        });
        let handle = chat.handle(chat.chat.id);
        eventually("the provider becoming ready", || handle.is_ready());
        chat.prompt(chat.chat.id, "SIGNED_OUT SIGNED_OUT_ONCE_RELEASED");
        eventually("turn 1 open", || chat.root.join("turn-open").is_file());
        chat.queue_prompt(chat.chat.id, "P1");
        std::fs::write(chat.root.join("limit-release"), "").unwrap();
        eventually("P1 waiting for a sign-in", || {
            handle.is_idle()
                && super::signed_out(Provider::Claude, &handle)
                && chat.queued_texts(&handle) == ["P1"]
        });
        chat.scan();
        (chat, handle)
    }

    fn queued_texts(&self, handle: &runtime::Handle) -> Vec<String> {
        let snapshot = handle.snapshot(None).unwrap();
        let messages = snapshot.queued_messages.iter();
        messages.map(|message| message.text.clone()).collect()
    }

    /// A scan takes the map while it checks logins. Even after the scan we
    /// asked for, another may already have taken it. Wait only for the entry
    /// to be visible, then check the first timestamp we saw.
    #[track_caller]
    fn assert_login_not_rechecked(&self, handle: &runtime::Handle) {
        let courier = self.continuations();
        let since = crate::test_timing::wait_for("the queued chat's sign-in wait", || {
            let state = courier.continuations().state();
            state.signed_out.get(&self.chat.id).map(|wait| wait.since)
        });
        assert_eq!(Some(since), handle.finished_at(), "login rechecked early");
    }
}

/// No window has to show the conversation: the daemon sees the account signed
/// in again, and what waited for that goes once.
#[test]
fn a_queue_held_for_a_sign_in_goes_once_the_account_is_signed_in_again() {
    if isolated(
        "host::agent_execution::continuation::tests::a_queue_held_for_a_sign_in_goes_once_the_account_is_signed_in_again",
    )
    .is_some()
    {
        return;
    }
    let (chat, handle) = Limited::signed_out_with_queue();
    let account = &chat.accounts.default;
    std::fs::write(chat.root.join("signed-in"), "").unwrap();
    // It was last read before the login ran out.
    chat.scan();
    chat.assert_login_not_rechecked(&handle);

    // Someone else signed in there.
    let mut entry = crate::account::cache::Cache::installation()
        .unwrap()
        .load(now())
        .remove(&account.cache_key().unwrap())
        .unwrap();
    entry.identity.as_mut().unwrap().email = Some("someone-else@example.invalid".into());
    entry.snapshot.observed_at = now() + 1;
    crate::account::cache::Cache::installation()
        .unwrap()
        .store_account(account, entry)
        .unwrap();
    chat.scan();
    chat.assert_login_not_rechecked(&handle);
    assert_eq!(chat.queued_texts(&handle), ["P1"]);

    let accounts = &chat.accounts;
    accounts.reported(account, UsageStatus::Ok, 0.1, 0.0, now() + 2);
    chat.scan();
    eventually("P1 going to the provider", || {
        chat.prompt_texts().len() == 2 && handle.takes_courier()
    });
    accounts.reported(account, UsageStatus::Ok, 0.1, 0.0, now() + 3);
    chat.scan();
    chat.scan();
    assert_eq!(
        chat.prompt_texts(),
        ["SIGNED_OUT SIGNED_OUT_ONCE_RELEASED", "P1"]
    );
}

/// The person stopped the conversation, so a sign-in sends nothing of theirs.
#[test]
fn a_queue_stopped_while_it_waited_for_a_sign_in_stays() {
    if isolated(
        "host::agent_execution::continuation::tests::a_queue_stopped_while_it_waited_for_a_sign_in_stays",
    )
    .is_some()
    {
        return;
    }
    let (chat, handle) = Limited::signed_out_with_queue();
    chat.command(chat.chat.id, Command::Interrupt);
    std::fs::write(chat.root.join("signed-in"), "").unwrap();
    let accounts = &chat.accounts;
    accounts.reported(&accounts.default, UsageStatus::Ok, 0.1, 0.0, now() + 1);
    chat.scan();
    eventually("the login being accepted", || handle.failure().is_none());
    chat.scan();
    assert_eq!(chat.queued_texts(&handle), ["P1"]);
    assert_eq!(chat.prompt_texts(), ["SIGNED_OUT SIGNED_OUT_ONCE_RELEASED"]);
}

/// An earlier unreturned archived prompt `[E1]` for the same Claude
/// conversation survives a subsequent carried limit move of `[P1, P2]` without
/// being auto-sent or overwritten, and is released onto `started` once
/// `[P1, P2]` finish submitting.
#[test]
fn earlier_unreturned_archived_prompt_survives_carried_limit_move() {
    if isolated(
        "host::agent_execution::continuation::tests::earlier_unreturned_archived_prompt_survives_carried_limit_move",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::held("0", |_, root| {
        std::fs::write(root.join("takes-steers"), "").unwrap();
    });
    chat.install_exited_queue_archive();
    let (original, original_session) = chat.open_claude_limit_turn_with_queue(&["P1", "P2"]);

    // Seed an earlier unreturned archived prompt `[E1]` for this conversation.
    let earlier_execution = uuid::Uuid::new_v4();
    let earlier_queue = chat::ExitedQueue {
        messages: vec![chat::QueuedMessage {
            id: "earlier-e1".into(),
            text: "E1".into(),
            editable: true,
            delivery: Default::default(),
            attachments: Vec::new(),
        }],
        confirmed_session: original_session.launch.session_id.clone(),
        account_scope: None,
    };
    chat.host
        .exited_queue_archive()
        .retain_for_test(
            original_session.clone(),
            original_session.clone(),
            earlier_execution,
            earlier_queue,
        )
        .unwrap();

    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    eventually(
        "Account A hitting the usage limit with [P1, P2] held",
        || ran_out(&original) && original.limit_held_queue(),
    );
    chat.settled();

    let subscriber = 9_104;
    let announcements = chat.watch_queue_ended(subscriber);
    let host_for_hook = Arc::clone(&chat.host);
    *BEFORE_CARRIED_SUBMIT.lock().unwrap() = Some(Box::new(move |started, _message, sent_any| {
        if !sent_any && let Some(record) = host_for_hook.lock().unwrap().chats.get(&started.id) {
            record.stream().subscribers.insert(subscriber, true);
        }
        None
    }));

    assert_eq!(
        chat.continue_on(chat.chat.id, &chat.accounts.other),
        Ok(ChatContinueOnReply::Continued)
    );
    *BEFORE_CARRIED_SUBMIT.lock().unwrap() = None;
    let successor = chat.assert_moved();
    let next = chat.handle(successor);
    eventually("P1 and P2 running on Account B and settling idle", || {
        chat.prompts().len() == 3 && next.takes_courier()
    });
    for _ in 0..3 {
        chat.scan();
    }
    assert_eq!(
        chat.prompt_texts(),
        ["USAGE_LIMIT LIMIT_ONCE_RELEASED", "P1", "P2"],
        "E1 must never be auto-sent during the carried move"
    );

    let (announced_source, _execution, current) = announcements
        .recv_timeout(Duration::from_secs(5))
        .expect("attached subscriber on started must receive ChatQueueEnded for preserved [E1]");
    assert_eq!(announced_source.id, successor);
    assert!(!current);

    let successor_session = chat.session(successor);
    let recovered = chat
        .read_exited_queue(&successor_session)
        .expect("preserved earlier [E1] must remain readable on started");
    let texts: Vec<_> = recovered
        .messages
        .iter()
        .map(|message| message.text.clone())
        .collect();
    assert_eq!(texts, ["E1"]);

    let boot = chat.host.lock().unwrap().proof().boot_id.clone();
    let fresh = crate::host::chat::queue_transfer::Archive::new(&chat.root, boot);
    let persisted = fresh
        .read_for_test(&successor_session, None)
        .unwrap()
        .expect("preserved earlier [E1] must be durable on disk");
    let persisted_texts: Vec<_> = persisted
        .messages
        .into_iter()
        .map(|message| message.text)
        .collect();
    assert_eq!(persisted_texts, ["E1"]);

    chat.commit_exited_queue(&successor_session, vec!["earlier-e1".into()]);
    assert!(chat.read_exited_queue(&successor_session).is_none());
    assert!(chat.read_exited_queue(&original_session).is_none());
}

/// When a move falls back to the closed original after merging an earlier
/// unreturned prompt `[E1]` ahead of `[P1, P2]` in `exited_queue_archive`,
/// reading by explicit `execution: Some(original_execution)` must return the
/// merged `[E1, P1, P2]` from the archive, and committing stale `[P1, P2]`
/// IDs must not mark the execution returned or hide `[E1]`.
#[test]
fn failed_move_fallback_with_earlier_archived_prompt_returns_merged_queue_by_execution() {
    if isolated(
        "host::agent_execution::continuation::tests::failed_move_fallback_with_earlier_archived_prompt_returns_merged_queue_by_execution",
    )
    .is_some()
    {
        return;
    }
    let chat = Limited::held("0", |accounts, root| {
        std::fs::write(root.join("takes-steers"), "").unwrap();
        let home = accounts.other.resolved_home().unwrap();
        std::fs::write(home.join("refuse-start"), "").unwrap();
    });
    chat.install_exited_queue_archive();
    let (original, original_session) = chat.open_claude_limit_turn_with_queue(&["P1", "P2"]);
    let original_execution = chat
        .host
        .lock()
        .unwrap()
        .chats
        .get(&chat.chat.id)
        .unwrap()
        .execution_instance();

    let earlier_execution = uuid::Uuid::new_v4();
    let earlier_queue = chat::ExitedQueue {
        messages: vec![chat::QueuedMessage {
            id: "earlier-e1".into(),
            text: "E1".into(),
            editable: true,
            delivery: Default::default(),
            attachments: Vec::new(),
        }],
        confirmed_session: original_session.launch.session_id.clone(),
        account_scope: None,
    };
    chat.host
        .exited_queue_archive()
        .retain_for_test(
            original_session.clone(),
            original_session.clone(),
            earlier_execution,
            earlier_queue,
        )
        .unwrap();

    std::fs::write(chat.root.join("limit-release"), "").unwrap();
    eventually(
        "Account A hitting the usage limit with [P1, P2] held",
        || ran_out(&original) && original.limit_held_queue(),
    );
    chat.settled();

    let subscriber = 9_105;
    let announcements = chat.watch_queue_ended(subscriber);
    chat.host
        .lock()
        .unwrap()
        .chats
        .get(&chat.chat.id)
        .unwrap()
        .stream()
        .subscribers
        .insert(subscriber, true);

    chat.assert_refused(&chat.accounts.other, "didn't move to that account");
    let (announced_source, announced_exec, current) = announcements
        .recv_timeout(Duration::from_secs(5))
        .expect("subscriber on completed original must receive ChatQueueEnded");
    assert_eq!(announced_source.id, original_session.id);
    assert_eq!(announced_exec, original_execution);
    assert!(
        current,
        "announcement on completed original must carry current: true"
    );

    let read_by_exec = || {
        let (ServerResponse::ChatExitedQueue { queued, .. }, _, _) = process_request(
            &chat.host,
            WINDOW,
            ClientRequest::ChatReadExitedQueue {
                source: original_session.clone(),
                execution: Some(original_execution),
            },
        )
        .unwrap() else {
            panic!("expected ChatExitedQueue response");
        };
        queued.map(|page| postcard::from_bytes::<chat::ExitedQueue>(&page.bytes).unwrap())
    };
    let merged = read_by_exec().expect("explicit execution read must return merged archive");
    let texts: Vec<_> = merged
        .messages
        .iter()
        .map(|message| message.text.clone())
        .collect();
    assert_eq!(texts, ["E1", "P1", "P2"]);
    let all_ids: Vec<_> = merged
        .messages
        .iter()
        .map(|message| message.id.clone())
        .collect();
    let stale_only_carried_ids = all_ids[1..].to_vec();

    // Committing only `[P1, P2]` must NOT mark `original_execution` returned or hide `[E1]`.
    chat.commit_exited_queue(&original_session, stale_only_carried_ids);
    let still_merged = read_by_exec().expect("mismatched commit must leave merged archive intact");
    let still_texts: Vec<_> = still_merged
        .messages
        .into_iter()
        .map(|message| message.text)
        .collect();
    assert_eq!(still_texts, ["E1", "P1", "P2"]);

    // Committing the exact merged `[E1, P1, P2]` IDs clears it everywhere.
    chat.commit_exited_queue(&original_session, all_ids);
    assert!(read_by_exec().is_none());
    assert!(chat.read_exited_queue(&original_session).is_none());
}
