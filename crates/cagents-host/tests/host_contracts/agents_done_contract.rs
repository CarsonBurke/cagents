//! A chat that started agents is told once when they end, whether the daemon
//! ran then or not, and not at all after the person stopped or closed it,
//! until they write to it again. `tests/fixtures/agents-done.py` plays that
//! with this build's executables and reads the daemon's own records.
#![cfg(target_os = "linux")]

use crate::{agent_console_contract::ChatWire, cli};
use cagents::{
    chat::{Command as Chat, PromptMode, Session},
    terminal::ipc::{ChatCloseOutcome, ClientRequest, ServerResponse},
};
use std::{
    env, fs,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

#[test]
fn a_chat_is_told_once_when_its_agents_end() {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/agents-done.py"
    );
    let window = format!(
        "'{}' --exact agents_done_contract::acts_as_the_window --nocapture",
        env::current_exe().unwrap().display()
    );
    // A message takes up to seven seconds once the last agent has ended, so
    // one that comes twice shows within these twelve.
    let output = Command::new("/usr/bin/python3")
        .args(["-I", "-B", script, "run", "--quiet", "12"])
        .args(["--scene", "down", "--scene", "stop"])
        .args(["--scene", "send-now", "--scene", "reopen"])
        .args(["--window", &window, "--binaries"])
        .arg(cli::cagents().parent().unwrap())
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The script's `--window`: does one thing in a chat as the person's window
/// does. A test only so that the script can run it; on its own it does nothing.
#[test]
fn acts_as_the_window() {
    let Ok(action) = env::var("AGENTS_DONE_ACTION") else {
        return;
    };
    let setting = |name| env::var(name).unwrap();
    let kept = setting("AGENTS_DONE_SESSION");
    let kept = Path::new(&kept);
    let mut wire = ChatWire::connect(Path::new(&setting("AGENTS_DONE_SOCKET")));
    if action == "reopen" {
        reopen(&mut wire, kept);
        return;
    }
    let ServerResponse::ChatListed { sessions } = wire.request(ClientRequest::ChatList) else {
        panic!("the daemon lists its chats");
    };
    let chat = setting("AGENTS_DONE_CHAT");
    let session = sessions
        .into_iter()
        .find(|session| session.id.to_string() == chat)
        .unwrap();
    if action == "close" {
        fs::write(kept, serde_json::to_vec(&session).unwrap()).unwrap();
        close(&mut wire, session);
        return;
    }
    let prompt = |mode| Chat::Prompt {
        text: setting("AGENTS_DONE_TEXT"),
        mode,
        attachments: Vec::new(),
    };
    let command = match action.as_str() {
        "queue" => prompt(PromptMode::Queue),
        "write" => prompt(PromptMode::Send),
        "stop" => Chat::Interrupt,
        "send-now" => Chat::SendQueuedNow,
        _ => panic!("no window does {action}"),
    };
    let chat_id = session.id;
    wire.attach_visible(session);
    wire.request(ClientRequest::ChatCommand { chat_id, command });
}

/// The person closes the chat's pane.
fn close(wire: &mut ChatWire, session: Session) {
    let receipt = uuid::Uuid::new_v4();
    wire.request(ClientRequest::BeginChatClose { receipt, session });
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match wire.request(ClientRequest::ReadChatClose { receipt }) {
            ServerResponse::ChatCloseOutcome(ChatCloseOutcome::Finished(closed)) => {
                return closed.unwrap();
            }
            _ => assert!(Instant::now() < deadline, "the chat closes"),
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// The person opens it again, as the window that kept its pane does.
fn reopen(wire: &mut ChatWire, kept: &Path) {
    let source: Session = serde_json::from_slice(&fs::read(kept).unwrap()).unwrap();
    let ServerResponse::ChatResumePrepared { mut session } =
        wire.request(ClientRequest::ChatPrepareResume { source })
    else {
        panic!("the daemon prepares the chat's next process");
    };
    session.proof = wire.proof.clone();
    fs::write(kept, serde_json::to_vec(&session).unwrap()).unwrap();
    wire.request(ClientRequest::ChatStart {
        session,
        source: None,
        terminate_source: false,
        execution_environment: Default::default(),
    });
}
