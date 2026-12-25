#![cfg(target_os = "linux")]
//! Trying a version, both ways, beside a service in use. The copies name a
//! chat's helper, waiting messages, a schedule and a computer that are real,
//! and none of those may notice.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use super::store_maintenance_contract::{
    WorkspaceDaemon, confirmed_chat, holder_owner, install_claude_fixture, start_managed_chat,
};
use crate::{cli, host_fixture::retained_fixture, user_fixture};
use cagents::{
    agent_execution::{Authority, Destination, Operation, Reply, Submit},
    control::ControlClient,
    daemon::holder_registry,
    instance,
    model::{AgentId, ProjectKind},
    terminal_ipc::{ClientRequest, ServerResponse},
    workspace_model::ModelEdit,
};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(20);

/// Every program through which a service reaches a provider, a repository or
/// another computer.
const REACHING: [&str; 5] = ["claude", "codex", "gh", "git", "ssh"];

/// What `cagentsd` answers about the copies in `copies`, with programs in
/// front of the person's that leave their name in `reached`.
fn try_out(root: &Path, copies: &Path, back: bool) -> Value {
    let path =
        std::env::join_paths([root.join("reaching"), "/usr/bin".into(), "/bin".into()]).unwrap();
    let mut tried = Command::new(cli::cagentsd())
        .arg("--try-out")
        .arg(copies)
        .args(back.then_some("--back"))
        .env("PATH", path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    // It ends with whoever asked.
    let asking = tried.stdin.take();
    let answer = tried.wait_with_output().unwrap();
    drop(asking);
    let answer = String::from_utf8(answer.stdout).unwrap();
    serde_json::from_str(answer.lines().last().unwrap_or_default()).unwrap()
}

fn cagents(arguments: &[&str]) -> Value {
    let Output {
        status,
        stdout,
        stderr,
    } = Command::new(cli::cagents())
        .arg("--json")
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        status.success(),
        "{arguments:?}: {}",
        String::from_utf8_lossy(&stderr)
    );
    serde_json::from_slice::<Value>(&stdout).unwrap()["data"].take()
}

/// An enabled automation that is next due in hours.
fn schedule(root: &Path, project: &Path) -> String {
    let later =
        jiff::Timestamp::now().to_zoned(jiff::tz::TimeZone::UTC) + jiff::Span::new().hours(6);
    let definition = root.join("scheduled.json");
    fs::write(
        &definition,
        serde_json::to_vec(&json!({
            "name": "Due while nobody looks", "prompt": "Return a fixture result",
            "agent": {"provider": "Claude", "account": null,
                "target": {"repository": project, "directory": project, "channel": null},
                "surface": "Chat", "model": null, "permission_mode": null},
            "schedule": {
                "pattern": {"daily": {"hour": later.hour(), "minute": later.minute()}},
                "timezone": "UTC",
            },
            "session_mode": "fresh", "precheck": null
        }))
        .unwrap(),
    )
    .unwrap();
    let definition = definition.to_str().unwrap();
    let created = cagents(&["automation", "create", "--definition", definition]);
    let id = created["automation"]["id"].as_str().unwrap().to_owned();
    let revision = created["automation"]["revision"].to_string();
    let enabled = cagents(&[
        "automation",
        "enable",
        &id,
        "--revision",
        &revision,
        "--confirm",
    ]);
    assert_eq!(enabled["automation"]["enabled"], true);
    id
}

/// Has an agent that exists do something else, or wait to.
fn ask(client: &mut ControlClient, agent: AgentId, prompt: &str) {
    let reply = client
        .request_strict(ClientRequest::Agent {
            authority: Authority::default(),
            operation: Operation::Submit(Submit {
                name: None,
                destination: Destination::Existing(agent),
                prompt: prompt.into(),
                idempotency_key: format!("try-out {prompt}"),
            }),
        })
        .unwrap();
    assert!(
        matches!(reply, ServerResponse::Agent(Reply::Accepted(_))),
        "{reply:?}"
    );
}

/// How often the provider was started, and what it was asked.
fn provider(root: &Path) -> [String; 2] {
    ["spawns", "order"].map(|told| fs::read_to_string(root.join(told)).unwrap())
}

#[test]
fn a_try_out_reaches_nothing_that_the_copies_name() {
    if !user_fixture::enter()
        || retained_fixture::run_isolated_with_timeout(Duration::from_secs(80))
    {
        return;
    }
    let root = std::env::current_dir().unwrap();
    let reached = root.join("reached");
    fs::create_dir(root.join("reaching")).unwrap();
    for program in REACHING {
        let path = root.join("reaching").join(program);
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' {program} >> '{}'\nexit 1\n",
            reached.display()
        );
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let dirs = instance::project_dirs().unwrap();
    fs::create_dir_all(dirs.config_dir()).unwrap();
    fs::write(
        dirs.config_dir().join("devices.json"),
        r#"{"devices":[{"name":"elsewhere","host":"offline"}]}"#,
    )
    .unwrap();

    install_claude_fixture(&root);
    let (_daemon, mut client) = WorkspaceDaemon::start(None, false, None);
    let project = root.join("project");
    fs::create_dir(&project).unwrap();
    client
        .edit_workspace_model(ModelEdit::OpenProject {
            repository: project.clone(),
            name: "In use".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    // A chat in the middle of a turn, with a message waiting for its end.
    let agent = start_managed_chat(&mut client, &project);
    ask(&mut client, agent.id, "HOLD_FOR_UPDATE");
    let deadline = Instant::now() + WAIT;
    while !root.join("turn-open").exists() {
        assert!(Instant::now() < deadline, "the turn never began");
        thread::sleep(Duration::from_millis(20));
    }
    ask(&mut client, agent.id, "QUEUE_ORDER_2");
    let automation = schedule(&root, &project);

    let chat = confirmed_chat(&mut client);
    let helper = holder_owner(chat.id, holder_registry::Kind::Native).unwrap();
    assert!(helper.is_some());
    let asked = provider(&root);
    let copies = root.join("try");
    fs::create_dir(&copies).unwrap();
    fs::set_permissions(&copies, fs::Permissions::from_mode(0o700)).unwrap();

    let answer = try_out(&root, &copies, false);
    assert_eq!(answer["ok"], true, "{answer}");
    // It goes without a start when the path of its socket is too long.
    let socket = copies.join("run/cagentsd.sock");
    fs::remove_file(&socket).unwrap();

    // Only the copy is due, since the service in use would start it too.
    let copy = rusqlite::Connection::open(copies.join("data/workspace-model.sqlite3")).unwrap();
    let due = 60_000;
    let next = json!({"due_ms": due, "local": "1970-01-01T00:01"}).to_string();
    let changed = copy
        .execute(
            "UPDATE automations SET next_due_ms=?2, record=json_set(record,'$.next',json(?3)),
                 summary=json_set(summary,'$.next',json(?3)) WHERE id=?1",
            rusqlite::params![automation, due, next],
        )
        .unwrap();
    assert_eq!(changed, 1);
    drop(copy);

    let answer = try_out(&root, &copies, true);
    assert_eq!(answer["ok"], true, "{answer}");
    assert!(socket.exists(), "no service was started on the copies");

    let copy = rusqlite::Connection::open(copies.join("data/workspace-model.sqlite3")).unwrap();
    let left: (Option<i64>, Option<String>) = copy
        .query_row(
            "SELECT next_due_ms, active_firing FROM automations WHERE id=?1",
            [&automation],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(left, (Some(due), None));
    assert_eq!(
        fs::read_to_string(&reached).unwrap_or_default(),
        "",
        "a program outside of the copies was run"
    );
    assert_eq!(provider(&root), asked);
    assert_eq!(
        holder_owner(chat.id, holder_registry::Kind::Native).unwrap(),
        helper
    );
    assert_eq!(confirmed_chat(&mut client), chat);
    // The turn ends once it is told to, and the service with it.
    fs::write(root.join("interrupt-release"), "").unwrap();
}
