//! What sessions did, as their transcripts tell it, and so who holds a card
//! on a real repository's board.

use super::{
    super::{forge, full_change, scan},
    *,
};
use crate::{
    agent::Provider,
    agent_execution::{Destination, HostedSession, Lineage, Origin, Spec, Submit, Surface, Target},
    chat::runtime::Handle as Chat,
    github::GitHubRepoKey,
    host::{model::Registry, service::test_host},
    model::{LaunchRecipe, ProjectKind, TerminalContinuity, TerminalSession},
    work::{
        ItemKey, Relation, Scope,
        holders::{Contributor, Standing},
    },
    workspace_model::ModelEdit,
};
use serde_json::{Value, json};
use std::{
    io::Write as _,
    os::unix::fs::FileExt as _,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

pub(in crate::host::work) const FIRST: &str = "1f000000-0000-4000-8000-000000000001";
pub(in crate::host::work) const SECOND: &str = "2f000000-0000-4000-8000-000000000002";
const THIRD: &str = "3f000000-0000-4000-8000-000000000003";

/// A daemon with one project open: `app`, whose branch `fix/login` has a
/// worktree and the open pull request #7. Its chats' transcripts are in a
/// home of their own.
pub(in crate::host::work) struct Daemon {
    pub(in crate::host::work) root: PathBuf,
    pub(in crate::host::work) host: SharedHost,
    pub(in crate::host::work) work: Handle,
    observer: Observer,
    _directory: tempfile::TempDir,
}

impl Daemon {
    pub(in crate::host::work) fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let app = root.join("app");
        std::fs::create_dir(&app).unwrap();
        git(&app, &["init", "-q", "-b", "main"]);
        git(&app, &["commit", "-q", "--allow-empty", "-m", "Start"]);
        git(&app, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(
            &app,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        git(
            &app,
            &["worktree", "add", "-q", "-b", "fix/login", "../login"],
        );
        let mut registry = Registry::at(&root.join("registry.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: app.join(".git"),
                name: "app".into(),
                kind: ProjectKind::Git,
            })
            .unwrap();
        let host = test_host();
        host.services().set_execution_registry(Some(Arc::new(
            crate::host::model::RegistryMutex::new("registry", registry),
        )));
        let work = Self::started(&root, &host);
        Self {
            root,
            host,
            work,
            observer: Observer::new(),
            _directory: directory,
        }
    }

    /// The Work service of a daemon that has just started, with its first
    /// scan and poll done.
    fn started(root: &Path, host: &SharedHost) -> Handle {
        let store = store::Store::open(&root.join("work.sqlite3")).unwrap();
        let work = Handle::load(Arc::downgrade(host), Some(store), 7);
        host.services().set_work(Some(work.clone()));
        let ordinal = work.resolve(host, &Scope::All).unwrap()[0].ordinal;
        let repository = root.join("app/.git");
        let mut shared = work.shared();
        let tracked = shared.track(&repository, "app", ordinal, None);
        tracked.local = Some(Arc::new(
            scan::scan(scan::Input {
                id: tracked.id,
                repository: &repository,
                previous: None,
                change: &full_change(),
                full: true,
                in_use: &BTreeSet::new(),
                hints: &scan::ForgeHints::default(),
                now_unix_ms: now_unix_ms(),
                cancellation: &work.0.cancellation,
            })
            .unwrap(),
        ));
        drop(shared);
        list(&work, &repository, vec![unmerged(7, "me", "fix/login")]);
        work
    }

    /// Another daemon takes over with what this one saved.
    pub(in crate::host::work) fn restart(&mut self) {
        self.work = Self::started(&self.root, &self.host);
        self.observer = Observer::new();
    }

    pub(in crate::host::work) fn repository(&self) -> PathBuf {
        self.root.join("app/.git")
    }

    pub(in crate::host::work) fn login(&self) -> PathBuf {
        self.root.join("login")
    }

    /// Opens a chat in the project whose conversation is `conversation`.
    pub(in crate::host::work) fn open(&self, provider: Provider, conversation: &str) -> TerminalId {
        self.open_in(provider, conversation, &self.root.join("app"))
    }

    /// Opens it in `directory`.
    pub(in crate::host::work) fn open_in(
        &self,
        provider: Provider,
        conversation: &str,
        directory: &Path,
    ) -> TerminalId {
        self.host_chat(
            provider,
            conversation,
            directory,
            Chat::fixture_waiting_remote(),
        )
    }

    /// A Claude chat in `conversation` whose helper process a script plays. It
    /// is up and idle, and can be told what cagents itself sends.
    pub(in crate::host::work) fn scripted(
        &self,
        conversation: &str,
    ) -> (Chat, crate::chat::runtime::ScriptedHelper) {
        let source = crate::chat::Session {
            id: TerminalId::new(),
            proof: Some(self.host.proof().clone()),
            terminal: None,
            native_continuity: crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
            owned_codex_listener: None,
            launch: crate::chat::Launch {
                provider: Provider::Claude,
                recipe: LaunchRecipe::shell("/".into()).unwrap(),
                session_id: Some(conversation.to_owned()),
                draft_model: None,
            },
        };
        let (mut chat, helper) =
            Chat::fixture_scripted(&source, Err("fixture has no account".into()));
        chat.fixture_opens_frames();
        {
            let mut script = helper.script.lock().unwrap();
            script.confirmed_session = Some(conversation.to_owned());
            script.session_id = Some(conversation.to_owned());
        }
        chat.refresh_retained_state().unwrap();
        (chat, helper)
    }

    pub(in crate::host::work) fn host_chat(
        &self,
        provider: Provider,
        conversation: &str,
        directory: &Path,
        handle: Chat,
    ) -> TerminalId {
        let id = TerminalId::new();
        let session = crate::chat::Session {
            id,
            proof: None,
            terminal: None,
            native_continuity: Default::default(),
            owned_codex_listener: None,
            launch: crate::chat::Launch {
                provider,
                recipe: LaunchRecipe {
                    program: provider.executable().into(),
                    arguments: Vec::new(),
                    working_directory: directory.to_owned(),
                    environment: [("HOME".to_owned(), self.home().to_str().unwrap().to_owned())]
                        .into(),
                    unset_environment: Default::default(),
                },
                session_id: Some(conversation.to_owned()),
                draft_model: None,
            },
        };
        let record = crate::host::chat::Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: crate::host::chat::presentation::ChatStream::shared(
                handle,
                uuid::Uuid::new_v4(),
                &session,
                Default::default(),
                Default::default(),
            ),
        };
        self.host.lock().unwrap().chats.insert(id, record);
        id
    }

    pub(in crate::host::work) fn close(&self, session: TerminalId) {
        self.host.lock().unwrap().chats.remove(&session).unwrap();
    }

    /// Records that the chat `parent` started `session` as an agent of its.
    pub(in crate::host::work) fn started_by(&self, parent: TerminalId, session: TerminalId) {
        let launch = LaunchRecipe::shell(self.root.join("app")).unwrap();
        let request = Submit {
            name: None,
            destination: Destination::New(Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: self.repository(),
                    directory: self.root.join("app"),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            }),
            prompt: "Fix the login".into(),
            idempotency_key: session.to_string(),
        };
        let origin = Origin::Child {
            parent: Lineage(parent),
        };
        let registry = self.host.services().execution_registry().unwrap();
        let mut registry = registry.lock().unwrap();
        let agent = registry
            .submit_agent(&origin, &request, 1)
            .unwrap()
            .agent
            .id;
        let bound = HostedSession::Terminal(TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: session,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch.clone(),
                last_exit: None,
            },
            launch,
            resume_hint: None,
            transcript_path: None,
        });
        registry.bind_agent(agent, None, bound).unwrap();
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    /// Where Claude keeps `conversation`.
    pub(in crate::host::work) fn claude(&self, conversation: &str) -> PathBuf {
        self.claude_in(&self.root.join("app"), conversation)
    }

    /// Where Claude keeps `conversation`, started in `directory`.
    pub(in crate::host::work) fn claude_in(&self, directory: &Path, conversation: &str) -> PathBuf {
        let project = directory
            .to_str()
            .unwrap()
            .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
        self.home()
            .join(".claude/projects")
            .join(project)
            .join(format!("{conversation}.jsonl"))
    }

    /// Where Codex keeps `thread`.
    fn codex(&self, thread: &str) -> PathBuf {
        self.home()
            .join(".codex/sessions/2026/11/01")
            .join(format!("rollout-2026-11-01T00-00-00-{thread}.jsonl"))
    }

    /// Codex started `thread` at `minute`, with `more` said about it.
    fn thread(&self, minute: u64, thread: &str, more: Value) -> String {
        let mut meta = json!({"id": thread, "cwd": self.root.join("app")});
        meta.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        line(&json!({"timestamp": stamp(minute), "type": "session_meta", "payload": meta}))
    }

    /// `session` ends a turn, and what it wrote is read.
    pub(in crate::host::work) fn turn(&mut self, session: TerminalId) {
        self.work.activity_changed(session);
        self.settle();
    }

    /// As [`Self::turn`], so long after the last that windows are told at once
    /// of what has another holder.
    pub(in crate::host::work) fn later_turn(&mut self, session: TerminalId) {
        self.observer.told = None;
        self.turn(session);
    }

    /// Reads all there is to read, without waiting until it is due.
    fn settle(&mut self) {
        for _ in 0..50 {
            self.observer.step(&self.work, &self.host);
            let now = Instant::now();
            self.observer.rest_until = None;
            self.observer.due.values_mut().for_each(|due| *due = now);
            if self.observer.start_at.is_none()
                && self.observer.due.is_empty()
                && self.observer.backlog.is_empty()
            {
                return;
            }
        }
        panic!("there is always more to read");
    }

    /// `fix/login` was checked out in its worktree at `minute`.
    pub(in crate::host::work) fn checked_out_since(&self, minute: u64) {
        std::fs::File::options()
            .write(true)
            .open(self.repository().join("worktrees/login/HEAD"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_millis(at(minute)))
            .unwrap();
    }

    fn holder_of(&self, branch: &str) -> Option<Contributor> {
        self.work
            .held(&self.host, &Scope::All)
            .unwrap()
            .of(&self.repository(), &ItemKey::Branch(branch.to_owned()))
            .cloned()
    }

    /// Who holds `fix/login`, and so #7.
    fn holder(&self) -> Contributor {
        self.holder_of("fix/login").expect("someone holds #7")
    }

    /// Whether it is beyond doubt who holds #7.
    fn is_surely_held(&self) -> bool {
        let repository = self.repository();
        let (_, known) = self.work.known(&self.host, &Scope::All).unwrap();
        let known = &known[&repository];
        let open: Vec<_> = known
            .listed()
            .filter(|pull_request| pull_request.number == 7)
            .collect();
        let held = self.work.surely_held(&self.host, &repository, known, &open);
        matches!(held.unwrap()[..], [Some(_)])
    }

    /// The sessions that made `fix/login`, its holder first.
    fn makers(&self) -> Vec<TerminalId> {
        let login = ItemKey::Branch("fix/login".to_owned());
        self.work
            .contributors(&self.host, &Scope::All)
            .unwrap()
            .into_iter()
            .filter(|(card, _)| card.key == login)
            .flat_map(|(_, contributors)| contributors)
            .filter(|contributor| contributor.relation.holds())
            .map(|maker| maker.session)
            .collect()
    }
}

/// GitHub lists `pull_requests` for the project at `repository`.
pub(in crate::host::work) fn list(
    work: &Handle,
    repository: &Path,
    pull_requests: Vec<crate::github::PullRequest>,
) {
    let ours = GitHubRepoKey::new("github.com", None, "me", "repo").unwrap();
    let mut shared = work.shared();
    shared.projects.get_mut(repository).unwrap().snapshot = Some(Arc::new(forge::Snapshot {
        repository: ours.clone(),
        remotes: vec![ours],
        pull_requests,
        others: BTreeMap::new(),
        read: None,
        others_read: BTreeMap::new(),
        validator: None,
    }));
}

/// An open pull request from `branch` of `owner`'s repository.
pub(in crate::host::work) fn unmerged(
    number: u64,
    owner: &str,
    branch: &str,
) -> crate::github::PullRequest {
    pull_request(number, owner, branch, json!({"state": "OPEN"}))
}

pub(in crate::host::work) fn pull_request(
    number: u64,
    owner: &str,
    branch: &str,
    more: Value,
) -> crate::github::PullRequest {
    serde_json::from_value(printed(number, owner, branch, more)).unwrap()
}

/// A pull request as `gh` prints it.
pub(in crate::host::work) fn printed(number: u64, owner: &str, branch: &str, more: Value) -> Value {
    let mut fields = json!({
        "number": number,
        "title": format!("Pull request {number}"),
        "isDraft": false,
        "headRefName": branch,
        "headRefOid": "abc",
        "headRepository": {"name": "repo"},
        "headRepositoryOwner": {"login": owner},
        "baseRefName": "main",
        "updatedAt": stamp(0),
        "url": format!("https://github.com/me/repo/pull/{number}"),
    });
    fields
        .as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    fields
}

pub(in crate::host::work) fn git(directory: &Path, arguments: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(["-c", "user.name=Test"])
        .args(["-c", "user.email=test@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        // Which a commit starts, and which prunes and locks here on its own.
        .args(["-c", "maintenance.auto=false"])
        .args(arguments)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {arguments:?}: {output:?}");
}

pub(in crate::host::work) fn append(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::File::options()
        .create(true)
        .append(true)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

/// A minute of the day on which all of this happens.
pub(in crate::host::work) fn at(minute: u64) -> u64 {
    1_793_491_200_000 + minute * 60_000
}

pub(in crate::host::work) fn stamp(minute: u64) -> String {
    jiff::Timestamp::from_millisecond(i64::try_from(at(minute)).unwrap())
        .unwrap()
        .to_string()
}

fn line(value: &Value) -> String {
    format!("{value}\n")
}

/// Claude says something that is not work.
fn said(minute: u64) -> String {
    line(&json!({
        "type": "assistant",
        "timestamp": stamp(minute),
        "message": {"content": [{"type": "text", "text": "Look at #7. ".repeat(40)}]},
    }))
}

/// Claude runs `script` in `directory`, which prints `printed`.
pub(in crate::host::work) fn ran(
    minute: u64,
    directory: &Path,
    script: &str,
    printed: &str,
) -> String {
    called(
        minute,
        directory,
        "Bash",
        json!({"command": script}),
        json!({"content": printed, "is_error": false}),
    )
}

/// Claude calls `tool` in `directory`, which ends in `result`.
pub(in crate::host::work) fn called(
    minute: u64,
    directory: &Path,
    tool: &str,
    input: Value,
    mut result: Value,
) -> String {
    let id = format!("toolu_{}", uuid::Uuid::new_v4().simple());
    let message = |kind: &str, block: Value| {
        line(&json!({
            "type": kind,
            "timestamp": stamp(minute),
            "cwd": directory,
            "message": {"content": [block]},
        }))
    };
    result["type"] = json!("tool_result");
    result["tool_use_id"] = json!(id);
    message(
        "assistant",
        json!({"type": "tool_use", "id": id, "name": tool, "input": input}),
    ) + &message("user", result)
}

/// What Git prints when `branch` is pushed to `owner`'s repository.
pub(in crate::host::work) fn sent(owner: &str, branch: &str) -> String {
    format!("To github.com:{owner}/repo.git\n   1111111..2222222  {branch} -> {branch}\n")
}

/// Claude pushes `fix/login`.
pub(in crate::host::work) fn pushed(minute: u64) -> String {
    ran(
        minute,
        Path::new("/gone"),
        "git push",
        &sent("me", "fix/login"),
    )
}

/// Codex completes `item`.
fn completed(minute: u64, item: Value) -> String {
    line(&json!({
        "timestamp": stamp(minute),
        "type": "event_msg",
        "payload": {"type": "item_completed", "item": item},
    }))
}

/// Codex pushes `branch`.
fn codex_pushed(minute: u64, branch: &str) -> String {
    completed(
        minute,
        json!({
            "type": "CommandExecution",
            "command": ["/bin/bash", "-lc", "git push"],
            "cwd": "file:///gone",
            "aggregated_output": sent("me", branch),
            "exit_code": 0,
        }),
    )
}

#[test]
fn whoever_pushed_last_holds_a_pull_request() {
    let mut daemon = Daemon::new();
    let first = daemon.open(Provider::Claude, FIRST);
    let second = daemon.open(Provider::Claude, SECOND);
    append(
        &daemon.claude(FIRST),
        &ran(
            1,
            &daemon.login(),
            "gh pr create --fill",
            "https://github.com/me/repo/pull/7\n",
        ),
    );
    daemon.turn(first);
    let holder = daemon.holder();
    assert_eq!(
        (holder.session, holder.relation),
        (first, Relation::Created)
    );
    assert_eq!(
        (holder.first_at_unix_ms, holder.last_at_unix_ms),
        (at(1), at(1))
    );
    assert_eq!(holder.provider, Some(Provider::Claude));
    assert_eq!(holder.state, Standing::Waiting);
    assert!(holder.takes_messages() && !holder.by_subagent && !holder.moved_on);

    append(&daemon.claude(SECOND), &pushed(5));
    daemon.turn(second);
    assert_eq!(daemon.makers(), [second, first]);
    append(&daemon.claude(FIRST), &pushed(9));
    daemon.turn(first);
    assert_eq!(daemon.makers(), [first, second]);
    let holder = daemon.holder();
    assert_eq!((holder.session, holder.relation), (first, Relation::Pushed));
    assert_eq!(
        (holder.first_at_unix_ms, holder.last_at_unix_ms),
        (at(1), at(9))
    );
}

#[test]
fn reviewing_or_merging_a_pull_request_does_not_take_it() {
    let mut daemon = Daemon::new();
    let reviewer = daemon.open(Provider::Claude, SECOND);
    let looked = [
        ("gh pr checkout 7", "Switched to branch 'fix/login'\n"),
        ("gh pr diff 7", "diff --git a/a b/a\n"),
        ("gh pr review 7 --approve", ""),
        ("gh pr merge 7 --squash", ""),
    ]
    .map(|(script, printed)| ran(5, &daemon.login(), script, printed));
    append(&daemon.claude(SECOND), &(looked.concat() + &said(6)));
    daemon.turn(reviewer);
    assert_eq!(daemon.holder_of("fix/login"), None);
    assert!(daemon.makers().is_empty());

    let maker = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &pushed(1));
    daemon.turn(maker);
    assert_eq!(daemon.makers(), [maker]);
}

#[test]
fn a_subagents_push_is_its_root_sessions() {
    let mut daemon = Daemon::new();
    let claude = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &said(1));
    let subagents = daemon.claude(FIRST).with_extension("").join("subagents");
    append(&subagents.join("workflows/w1/agent-1.jsonl"), &pushed(2));
    daemon.turn(claude);
    let holder = daemon.holder();
    assert_eq!((holder.session, holder.by_subagent), (claude, true));

    let codex = daemon.open(Provider::Codex, SECOND);
    let started = json!({"type": "SubAgentActivity", "agent_thread_id": THIRD});
    append(
        &daemon.codex(SECOND),
        &(daemon.thread(3, SECOND, json!({})) + &completed(3, started)),
    );
    let of = json!({"parent_thread_id": SECOND});
    append(
        &daemon.codex(THIRD),
        &(daemon.thread(3, THIRD, of) + &codex_pushed(4, "fix/login")),
    );
    daemon.turn(codex);
    assert_eq!(daemon.makers(), [codex, claude]);
    assert!(daemon.holder().by_subagent);
    // The child is followed from then on, though it is not named again.
    append(&daemon.codex(THIRD), &codex_pushed(5, "fix/login"));
    daemon.turn(codex);
    assert_eq!(daemon.holder().last_at_unix_ms, at(5));

    append(&daemon.codex(SECOND), &codex_pushed(6, "fix/login"));
    daemon.turn(codex);
    assert!(!daemon.holder().by_subagent);
}

#[test]
fn what_a_fork_copied_stays_its_originals_work() {
    let mut daemon = Daemon::new();
    let original = daemon.open(Provider::Codex, FIRST);
    append(
        &daemon.codex(FIRST),
        &(daemon.thread(0, FIRST, json!({})) + &codex_pushed(1, "fix/login")),
    );
    let fork = daemon.open(Provider::Codex, SECOND);
    append(
        &daemon.codex(SECOND),
        &(daemon.thread(3, SECOND, json!({"forked_from_id": FIRST}))
            + &codex_pushed(3, "fix/login")),
    );
    let branched = daemon.open(Provider::Claude, THIRD);
    let copied = pushed(4)
        .lines()
        .map(|text| {
            let mut value = serde_json::from_str::<Value>(text).unwrap();
            value["forkedFrom"] = json!({"sessionId": FIRST});
            line(&value)
        })
        .collect::<String>();
    append(&daemon.claude(THIRD), &copied);
    for session in [original, fork, branched] {
        daemon.turn(session);
    }
    assert_eq!(daemon.makers(), [original]);

    append(&daemon.codex(SECOND), &codex_pushed(5, "fix/login"));
    append(&daemon.claude(THIRD), &pushed(6));
    daemon.turn(fork);
    daemon.turn(branched);
    assert_eq!(daemon.makers(), [branched, fork, original]);
}

#[test]
fn what_sessions_did_before_the_daemon_started_is_read_once_it_runs() {
    let mut daemon = Daemon::new();
    let exited = daemon.host_chat(
        Provider::Claude,
        FIRST,
        &daemon.root.join("app"),
        Chat::fixture_ended_remote(),
    );
    append(&daemon.claude(FIRST), &pushed(1));
    assert!(daemon.work.held(&daemon.host, &Scope::All).unwrap().reading);
    daemon.settle();
    assert!(!daemon.work.held(&daemon.host, &Scope::All).unwrap().reading);
    let holder = daemon.holder();
    assert_eq!((holder.session, holder.state), (exited, Standing::Exited));
    assert!(!holder.takes_messages());
}

#[test]
fn a_restarted_daemon_reads_on_from_where_the_last_one_stopped() {
    let mut daemon = Daemon::new();
    let session = daemon.open(Provider::Claude, FIRST);
    let transcript = daemon.claude(FIRST);
    append(&transcript, &(pushed(1) + &said(2)));
    daemon.turn(session);
    // Were this read again, the first push would be a minute earlier.
    std::fs::File::options()
        .write(true)
        .open(&transcript)
        .unwrap()
        .write_all_at(pushed(0).as_bytes(), 0)
        .unwrap();
    append(&transcript, &pushed(9));
    daemon.restart();
    daemon.settle();
    let holder = daemon.holder();
    assert_eq!(
        (
            holder.session,
            holder.first_at_unix_ms,
            holder.last_at_unix_ms
        ),
        (session, at(1), at(9))
    );
}

/// The daemon stopped before it read an agent's last push, and the agent is
/// in no session when the next one starts.
#[test]
fn what_an_agent_did_last_is_read_though_no_session_is_in_its_conversation() {
    let mut daemon = Daemon::new();
    let session = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &pushed(1));
    daemon.turn(session);
    append(&daemon.claude(FIRST), &pushed(9));
    daemon.close(session);
    daemon.restart();
    daemon.settle();
    let holder = daemon.holder();
    assert_eq!((holder.session, holder.last_at_unix_ms), (session, at(9)));

    // All of it was read, so the next one has nothing to do.
    daemon.restart();
    let host = daemon.host.clone();
    daemon.observer.start(&daemon.work, &host).unwrap();
    assert!(daemon.observer.backlog.is_empty());
}

#[test]
fn a_transcript_that_shrank_or_was_replaced_is_read_again() {
    let mut daemon = Daemon::new();
    let session = daemon.open(Provider::Claude, FIRST);
    let transcript = daemon.claude(FIRST);
    append(&transcript, &(pushed(1) + &said(2)));
    daemon.turn(session);
    std::fs::write(&transcript, pushed(5)).unwrap();
    daemon.turn(session);
    assert_eq!(daemon.holder().last_at_unix_ms, at(5));
    std::fs::write(&transcript, said(0) + &pushed(7) + &said(8)).unwrap();
    daemon.turn(session);
    let holder = daemon.holder();
    assert_eq!(
        (holder.first_at_unix_ms, holder.last_at_unix_ms),
        (at(1), at(7))
    );
}

#[test]
fn a_push_counts_once_its_result_is_written() {
    let mut daemon = Daemon::new();
    let session = daemon.open(Provider::Claude, FIRST);
    let transcript = daemon.claude(FIRST);
    let text = pushed(1);
    let (call, result) = text.split_at(text.find('\n').unwrap() + 1);
    let (begun, rest) = result.split_at(result.len() / 2);
    for part in [call, begun] {
        append(&transcript, part);
        daemon.turn(session);
        assert_eq!(daemon.holder_of("fix/login"), None);
    }
    append(&transcript, rest);
    daemon.turn(session);
    assert_eq!(daemon.holder().session, session);
}

#[test]
fn neither_a_huge_line_nor_a_call_without_a_result_ends_the_reading() {
    let mut daemon = Daemon::new();
    let session = daemon.open(Provider::Claude, FIRST);
    let transcript = daemon.claude(FIRST);
    let lost = ran(1, Path::new("/gone"), "git push", "");
    append(&transcript, lost.lines().next().unwrap());
    append(&transcript, "\n");
    append(
        &transcript,
        &line(&json!("x".repeat(reading::STEP + reading::STEP / 8))),
    );
    append(&transcript, &pushed(3));
    daemon.turn(session);
    assert_eq!(daemon.holder().last_at_unix_ms, at(3));
}

/// What follows an unanswered call is read again each time, which must leave
/// room for the rest.
#[test]
fn many_calls_without_a_result_do_not_hold_up_the_reading() {
    let mut daemon = Daemon::new();
    let session = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &said(1));
    let subagents = daemon.claude(FIRST).with_extension("").join("subagents");
    let lost = ran(1, Path::new("/gone"), "git push", "");
    let call = lost.lines().next().unwrap();
    let rest = line(&json!("x".repeat(reading::STEP * 7 / 16)));
    for agent in 1..=4 {
        append(
            &subagents.join(format!("agent-{agent}.jsonl")),
            &format!("{call}\n{rest}"),
        );
    }
    append(&subagents.join("agent-5.jsonl"), &pushed(3));
    daemon.turn(session);
    assert_eq!(daemon.holder().session, session);
}

#[test]
fn a_session_that_started_another_conversation_has_moved_on() {
    use crate::agent_execution::directory::Warmth;

    let mut daemon = Daemon::new();
    let chat = Chat::fixture_waiting_remote();
    let session = daemon.host_chat(
        Provider::Claude,
        FIRST,
        &daemon.root.join("app"),
        chat.clone(),
    );
    append(&daemon.claude(FIRST), &pushed(1));
    daemon.turn(session);
    assert!(!daemon.holder().moved_on);

    chat.fixture_confirm_session(SECOND.to_owned());
    let holder = daemon.holder();
    assert_eq!((holder.session, holder.moved_on), (session, true));
    assert_eq!(holder.warmth(now_unix_ms()), Warmth::Cold);
    // It is read in its new conversation, and the old one's work stays.
    append(&daemon.claude(SECOND), &said(2));
    daemon.turn(session);
    assert!(daemon.holder().moved_on);
    append(&daemon.claude(SECOND), &pushed(3));
    daemon.turn(session);
    let holder = daemon.holder();
    assert_eq!((holder.moved_on, holder.last_at_unix_ms), (false, at(3)));
    assert_eq!(daemon.makers(), [session]);
}

/// Its provider reports a chat idle before it has come up and after it failed
/// all the same.
#[test]
fn a_holder_is_idle_only_when_nothing_says_otherwise() {
    let mut daemon = Daemon::new();
    let (chat, helper) = daemon.scripted(FIRST);
    let reports = |starting, failure: Option<&str>| {
        let mut script = helper.script.lock().unwrap();
        script.starting = starting;
        script.failure = failure.map(str::to_owned);
        drop(script);
        chat.refresh_retained_state().unwrap();
    };
    let session = daemon.host_chat(
        Provider::Claude,
        FIRST,
        &daemon.root.join("app"),
        chat.clone(),
    );
    append(&daemon.claude(FIRST), &pushed(1));
    daemon.turn(session);
    assert_eq!(daemon.holder().state, Standing::Idle);
    reports(true, None);
    assert_eq!(daemon.holder().state, Standing::Starting);
    reports(false, Some("The provider refused the request"));
    assert_eq!(daemon.holder().state, Standing::Failed);
}

#[test]
fn a_closed_sessions_work_goes_with_its_conversation() {
    let mut daemon = Daemon::new();
    let first = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &pushed(1));
    daemon.turn(first);
    // Another session resumes its conversation once it closed, and before
    // its last turn was read.
    append(&daemon.claude(FIRST), &pushed(2));
    daemon.close(first);
    let second = daemon.open(Provider::Claude, FIRST);
    daemon.turn(second);
    daemon.turn(first);
    let holder = daemon.holder();
    assert_eq!((holder.session, holder.state), (second, Standing::Waiting));
    assert_eq!(holder.last_at_unix_ms, at(2));
    assert_eq!(daemon.makers(), [second]);

    append(&daemon.claude(FIRST), &pushed(3));
    daemon.close(second);
    daemon.turn(second);
    let holder = daemon.holder();
    assert_eq!((holder.session, holder.state), (second, Standing::Closed));
    assert_eq!(holder.last_at_unix_ms, at(3));
}

#[test]
fn a_branch_used_again_belongs_to_who_works_on_it_now() {
    let mut daemon = Daemon::new();
    list(
        &daemon.work,
        &daemon.repository(),
        vec![
            unmerged(7, "me", "fix/login"),
            pull_request(
                3,
                "me",
                "fix/login",
                json!({"state": "MERGED", "mergedAt": stamp(10)}),
            ),
        ],
    );
    let earlier = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &pushed(9));
    daemon.turn(earlier);
    assert_eq!(daemon.holder_of("fix/login"), None);
    let now = daemon.open(Provider::Claude, SECOND);
    append(&daemon.claude(SECOND), &pushed(11));
    daemon.turn(now);
    assert_eq!(daemon.makers(), [now]);
}

#[test]
fn reused_branch_matches_head_repository_case_insensitively() {
    let mut daemon = Daemon::new();
    list(
        &daemon.work,
        &daemon.repository(),
        vec![
            pull_request(
                8,
                "Owner",
                "patch-1",
                json!({
                    "state": "OPEN",
                    "headRepository": {"name": "Repo"},
                }),
            ),
            pull_request(
                3,
                "owner",
                "patch-1",
                json!({"state": "MERGED", "mergedAt": stamp(10)}),
            ),
        ],
    );
    let here = daemon.root.join("app");
    let earlier = daemon.open(Provider::Claude, FIRST);
    append(
        &daemon.claude(FIRST),
        &ran(9, &here, "git push fork", &sent("owner", "patch-1")),
    );
    daemon.turn(earlier);
    assert_eq!(daemon.holder_of("patch-1"), None);

    let now = daemon.open(Provider::Claude, SECOND);
    let mixed = sent("Owner", "patch-1").replace("/repo.git", "/Repo.git");
    append(
        &daemon.claude(SECOND),
        &ran(11, &here, "git push fork", &mixed),
    );
    daemon.turn(now);
    assert_eq!(
        daemon.holder_of("patch-1").map(|holder| holder.session),
        Some(now)
    );
}

/// GitHub can't always reopen a pull request, so another is opened from the
/// branch, with the commits it had.
#[test]
fn a_pull_request_opened_again_belongs_to_who_pushed_its_branch() {
    let mut daemon = Daemon::new();
    list(
        &daemon.work,
        &daemon.repository(),
        vec![
            unmerged(7, "me", "fix/login"),
            pull_request(
                3,
                "me",
                "fix/login",
                json!({"state": "CLOSED", "closedAt": stamp(10)}),
            ),
        ],
    );
    let session = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &pushed(9));
    daemon.turn(session);
    assert_eq!(daemon.holder().session, session);
    assert!(daemon.is_surely_held());
}

/// Someone cagents doesn't follow uses the branch again, on top of what the
/// agent pushed or not: that isn't the agent's to finish.
#[test]
fn a_pull_request_with_other_commits_is_not_held_by_who_worked_on_a_closed_one() {
    let mut daemon = Daemon::new();
    let session = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &pushed(9));
    daemon.turn(session);
    let opened_with = |head: &str| {
        let closed = json!({"state": "CLOSED", "closedAt": stamp(10), "headRefOid": "abc"});
        let open = json!({"state": "OPEN", "headRefOid": head});
        list(
            &daemon.work,
            &daemon.repository(),
            vec![
                pull_request(7, "me", "fix/login", open),
                pull_request(3, "me", "fix/login", closed),
            ],
        );
    };
    opened_with("def");
    assert_eq!(daemon.holder_of("fix/login"), None);
    assert!(!daemon.is_surely_held());
    opened_with("abc");
    assert!(daemon.is_surely_held());
}

#[test]
fn neither_the_default_branch_nor_a_forks_is_taken_for_a_cards() {
    let mut daemon = Daemon::new();
    list(
        &daemon.work,
        &daemon.repository(),
        vec![unmerged(8, "them", "patch-1")],
    );
    let ours = daemon.open(Provider::Claude, FIRST);
    let here = daemon.root.join("app");
    append(
        &daemon.claude(FIRST),
        &(ran(1, &here, "git push", &sent("me", "main"))
            + &ran(1, &here, "git push", &sent("me", "patch-1"))),
    );
    daemon.turn(ours);
    let board = daemon.work.held(&daemon.host, &Scope::All).unwrap();
    assert_eq!(board.cards, []);

    let theirs = daemon.open(Provider::Claude, SECOND);
    append(
        &daemon.claude(SECOND),
        &ran(2, &here, "git push fork", &sent("them", "patch-1")),
    );
    daemon.turn(theirs);
    assert_eq!(
        daemon.holder_of("patch-1").map(|holder| holder.session),
        Some(theirs)
    );
}

#[test]
fn an_edit_is_work_on_the_branch_checked_out_then() {
    let mut daemon = Daemon::new();
    daemon.checked_out_since(10);
    let edited = |minute: u64, failed: bool| {
        called(
            minute,
            &daemon.root.join("app"),
            "Edit",
            json!({"file_path": daemon.login().join("login.rs")}),
            json!({"content": "", "is_error": failed}),
        )
    };
    let (before, refused, after) = (edited(9, false), edited(11, true), edited(12, false));
    let session = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &before);
    daemon.turn(session);
    assert_eq!(daemon.holder_of("fix/login"), None);
    append(&daemon.claude(FIRST), &refused);
    daemon.turn(session);
    assert_eq!(daemon.holder_of("fix/login"), None);
    append(&daemon.claude(FIRST), &after);
    daemon.turn(session);
    assert_eq!(daemon.holder().relation, Relation::Edited);
}

#[test]
fn a_commit_is_work_on_the_branch_checked_out_then() {
    let mut daemon = Daemon::new();
    daemon.checked_out_since(1);
    let session = daemon.open(Provider::Claude, FIRST);
    append(
        &daemon.claude(FIRST),
        &ran(
            2,
            &daemon.root.join("app"),
            "cd ../login && git commit -qam 'Fix it'",
            "",
        ),
    );
    daemon.turn(session);
    let holder = daemon.holder();
    assert_eq!(
        (holder.session, holder.relation),
        (session, Relation::Edited)
    );
}

/// Claude writes `file`.
fn wrote(minute: u64, file: &Path) -> String {
    called(
        minute,
        file.parent().unwrap(),
        "Write",
        json!({"file_path": file}),
        json!({"content": "", "is_error": false}),
    )
}

/// A daemon where one chat pushed `fix/login` and a reviewer then wrote `file`
/// there, in a project that ignores `*.notes`.
fn pushed_then_wrote(file: &str, prepare: impl FnOnce(&Daemon)) -> (Daemon, [TerminalId; 2]) {
    let mut daemon = Daemon::new();
    append(&daemon.repository().join("info/exclude"), "*.notes\n");
    prepare(&daemon);
    daemon.checked_out_since(1);
    let maker = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &pushed(2));
    daemon.turn(maker);
    let reviewer = daemon.open(Provider::Claude, SECOND);
    append(
        &daemon.claude(SECOND),
        &wrote(5, &daemon.login().join(file)),
    );
    daemon.turn(reviewer);
    (daemon, [maker, reviewer])
}

#[test]
fn an_ignored_file_does_not_take_the_pull_request() {
    let (daemon, [maker, _]) = pushed_then_wrote("review.notes", |_| ());
    assert_eq!(daemon.makers(), [maker]);
    assert!(daemon.is_surely_held());
}

#[test]
fn a_reviewer_who_edits_a_real_file_holds_it() {
    let (daemon, [maker, reviewer]) = pushed_then_wrote("login.rs", |_| ());
    assert_eq!(daemon.makers(), [reviewer, maker]);
    assert!(!daemon.is_surely_held());
}

#[test]
fn a_tracked_file_matching_an_ignore_rule_still_counts() {
    let (daemon, [maker, reviewer]) = pushed_then_wrote("release.notes", |daemon| {
        append(&daemon.login().join("release.notes"), "First\n");
        git(&daemon.login(), &["add", "-f", "release.notes"]);
    });
    assert_eq!(daemon.makers(), [reviewer, maker]);
}

#[test]
fn an_edit_counts_when_git_cannot_say_what_is_ignored() {
    let (daemon, [maker, reviewer]) = pushed_then_wrote("review.notes", |daemon| {
        let index = daemon.repository().join("worktrees/login/index");
        std::fs::write(index, "damaged").unwrap();
    });
    assert_eq!(daemon.makers(), [reviewer, maker]);
}

/// Git refuses to say anything of a file beyond a symlink, or of what it was
/// asked about after it.
#[test]
fn an_edit_through_a_symlink_does_not_make_ignored_ones_count() {
    let (daemon, [_, reviewer]) = pushed_then_wrote("review.notes", |daemon| {
        let elsewhere = daemon.root.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let linked = daemon.login().join("linked");
        std::os::unix::fs::symlink(elsewhere, &linked).unwrap();
        append(&daemon.claude(SECOND), &wrote(3, &linked.join("login.rs")));
    });
    let holder = daemon.holder();
    assert_eq!((holder.session, holder.last_at_unix_ms), (reviewer, at(3)));
}

/// Git, stopped with the daemon, doesn't say what is ignored.
#[test]
fn what_a_stopping_daemon_reads_is_left_to_the_next() {
    let (mut daemon, [maker, _]) = pushed_then_wrote("review.notes", |daemon| {
        daemon.work.0.cancellation.cancel();
    });
    assert!(daemon.makers().is_empty());
    daemon.restart();
    daemon.settle();
    assert_eq!(daemon.makers(), [maker]);
}

#[test]
fn an_ignored_and_a_real_file_changed_together_count() {
    let mut daemon = Daemon::new();
    append(&daemon.repository().join("info/exclude"), "*.notes\n");
    daemon.checked_out_since(1);
    let session = daemon.open(Provider::Codex, FIRST);
    let changed = |minute: u64, names: &[&str]| {
        let changes = names
            .iter()
            .map(|name| {
                let path = daemon.login().join(name);
                (path.to_str().unwrap().to_owned(), json!({}))
            })
            .collect::<serde_json::Map<_, _>>();
        completed(
            minute,
            json!({"type": "FileChange", "status": "completed", "changes": changes}),
        )
    };
    let (ignored, both) = (
        changed(2, &["review.notes"]),
        changed(3, &["login.rs", "review.notes"]),
    );
    append(
        &daemon.codex(FIRST),
        &(daemon.thread(0, FIRST, json!({})) + &ignored),
    );
    daemon.turn(session);
    assert_eq!(daemon.holder_of("fix/login"), None);
    append(&daemon.codex(FIRST), &both);
    daemon.turn(session);
    assert_eq!(daemon.holder().last_at_unix_ms, at(3));
}

/// Without the line that says where a push went, it is the repository its
/// command ran in that counts, not the conversation's.
#[test]
fn a_push_in_another_repository_is_not_the_cards() {
    let mut daemon = Daemon::new();
    let other = daemon.root.join("other");
    std::fs::create_dir(&other).unwrap();
    git(&other, &["init", "-q", "-b", "fix/login"]);
    let session = daemon.open(Provider::Claude, FIRST);
    let app = daemon.root.join("app");
    append(
        &daemon.claude(FIRST),
        &ran(1, &app, "cd ../other && git push -q origin fix/login", ""),
    );
    daemon.turn(session);
    assert_eq!(daemon.holder_of("fix/login"), None);
    append(
        &daemon.claude(FIRST),
        &ran(2, &app, "cd ../login && git push -q origin fix/login", ""),
    );
    daemon.turn(session);
    assert_eq!(daemon.holder().session, session);
}

/// A remote reached through an alias in the SSH configuration is the project's
/// all the same.
#[test]
fn a_push_through_an_ssh_alias_counts() {
    let mut daemon = Daemon::new();
    let alias = GitHubRepoKey::new("github-work", None, "me", "repo").unwrap();
    {
        let mut shared = daemon.work.shared();
        let tracked = shared.projects.get_mut(&daemon.repository()).unwrap();
        let mut snapshot = tracked.snapshot.as_deref().unwrap().clone();
        snapshot.remotes = vec![alias];
        tracked.snapshot = Some(Arc::new(snapshot));
    }
    let session = daemon.open(Provider::Claude, FIRST);
    let printed = sent("me", "fix/login").replace("github.com", "github-work");
    append(
        &daemon.claude(FIRST),
        &ran(1, Path::new("/gone"), "git push", &printed),
    );
    daemon.turn(session);
    assert_eq!(daemon.holder().session, session);
}

#[test]
fn work_the_daemon_recorded_itself_counts_too() {
    let mut daemon = Daemon::new();
    let session = daemon.open(Provider::Muse, "recorded");
    let found = [Found {
        signal: crate::pull_request_signals::Signal {
            reference: crate::pull_request_signals::Reference::Branch {
                repository: None,
                name: "fix/login".to_owned(),
            },
            relation: Relation::Pushed,
            directory: None,
        },
        by_subagent: false,
        origin: super::super::transcript::Origin {
            at_unix_ms: Some(at(1)),
            ..Default::default()
        },
    }];
    // Stopping, it leaves this to the next one, which finds it again.
    daemon.work.0.cancellation.cancel();
    daemon.work.save_recorded(&daemon.host, session, &found);
    assert_eq!(daemon.holder_of("fix/login"), None);
    daemon.restart();
    daemon.work.save_recorded(&daemon.host, session, &found);
    assert_eq!(daemon.holder().session, session);
}

#[test]
fn windows_hear_of_a_new_holder_and_of_what_one_they_asked_about_does() {
    let mut daemon = Daemon::new();
    let heard = |daemon: &mut Daemon, session: TerminalId| {
        let before = daemon.work.0.holders.revision();
        daemon.later_turn(session);
        daemon.work.0.holders.revision() - before
    };
    let session = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &said(0));
    // Reading everything there was before is news in itself.
    assert_eq!(heard(&mut daemon, session), 1);
    assert_eq!(heard(&mut daemon, session), 0);
    append(&daemon.claude(FIRST), &pushed(1));
    assert_eq!(heard(&mut daemon, session), 1);
    append(&daemon.claude(FIRST), &pushed(2));
    assert_eq!(heard(&mut daemon, session), 0, "it holds #7 already");
    daemon.holder();
    assert_eq!(heard(&mut daemon, session), 1, "it was asked about");
    assert_eq!(heard(&mut daemon, session), 0);

    // They were told just now, so they are told again only after a while.
    daemon.observer.told = Some(Instant::now());
    let before = daemon.work.0.holders.revision();
    daemon.holder();
    daemon.turn(session);
    assert_eq!(daemon.work.0.holders.revision(), before);
    assert!(daemon.work.0.holders.changed.load(Ordering::Acquire));
}

#[test]
fn another_holder_has_the_board_sent_again() {
    use crate::host::delivery::DeliveryQueue;

    let mut daemon = Daemon::new();
    let window = Arc::new(DeliveryQueue::new(1, 16));
    daemon
        .work
        .publication()
        .watchers
        .insert(1, Arc::downgrade(&window));
    let sent = |daemon: &Daemon| {
        daemon.work.republish(&daemon.host);
        daemon.work.publication().revision
    };
    let session = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &said(0));
    daemon.turn(session);
    let first = sent(&daemon);
    assert_eq!(sent(&daemon), first);
    append(&daemon.claude(FIRST), &pushed(1));
    daemon.later_turn(session);
    assert_eq!(sent(&daemon), first + 1);
    assert_eq!(sent(&daemon), first + 1);
}

/// Nothing else may change on the board until then.
#[test]
fn the_board_is_looked_at_again_when_a_size_may_be_tried_again() {
    use super::super::{own, sizes::Measured};
    use crate::host::delivery::DeliveryQueue;

    let daemon = Daemon::new();
    let window = Arc::new(DeliveryQueue::new(1, 16));
    let watcher = (1, Arc::downgrade(&window));
    daemon.work.publication().watchers.extend([watcher]);
    daemon.work.republish(&daemon.host);
    let within = Duration::from_secs(10 * 60);
    assert!(daemon.work.republish(&daemon.host) > within);

    let span = own::Span {
        forks: vec!["base".into()],
        head: "large".into(),
    };
    let given_up = Measured::Unfinished(Instant::now());
    Arc::make_mut(&mut daemon.work.shared().sizes).insert(Arc::new(span), given_up);
    assert!(daemon.work.republish(&daemon.host) <= within);
}

#[test]
fn a_client_asks_who_holds_the_boards_cards() {
    use crate::{control::ControlClient, host::client};
    use std::{os::unix::net::UnixStream, thread};

    let mut daemon = Daemon::new();
    let session = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &pushed(1));
    daemon.turn(session);
    let (stream, peer) = UnixStream::pair().unwrap();
    let host = Arc::clone(&daemon.host);
    let server = thread::spawn(move || client::serve_fixture_user(peer, 9, host));
    let mut client = ControlClient::from_stream(stream).unwrap();
    let held = client.work_holders(Scope::All).unwrap().unwrap();
    assert_eq!(held, daemon.work.held(&daemon.host, &Scope::All).unwrap());
    assert_eq!(held.cards[0].holder.session, session);
    let project = Scope::Project(daemon.repository());
    assert_eq!(client.work_holders(project).unwrap(), Some(held));
    let elsewhere = Scope::Project(daemon.root.join("elsewhere/.git"));
    assert!(client.work_holders(elsewhere).is_err());
    drop(client);
    server.join().unwrap();
}
