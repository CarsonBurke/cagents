//! What a chat nobody is reading costs the daemon while its agent works.
use super::tests::{completion_wake_host, completion_wake_record, direct_completion_actor};
use super::*;
use crate::chat::Command;
use crate::host::agent_execution::EXECUTION_CLIENT;

/// The daemon subscribes to every chat it starts. That subscription has no
/// connection to deliver to, so nothing ever marks it notified; were it
/// counted as waiting, each update would ask the agent's process for the
/// next one, all day, with no window open.
#[test]
fn the_daemons_own_subscription_does_not_follow_an_agents_output() {
    assert_eq!(observed(None), 1, "{UPDATES} updates");
}

/// A close whose outcome is unknown is settled by output from after it. An
/// update already on its way when the close was recorded can use up the
/// request for the next one, so the daemon keeps asking until it is settled.
#[test]
fn an_unsettled_close_follows_an_agents_output() {
    // The last update's own observation follows the activity that ends the
    // count.
    assert_eq!(observed(Some(u64::MAX)), UPDATES - 1, "{UPDATES} updates");
}

const UPDATES: usize = 5;

/// How many observations arrive before the last of [`UPDATES`] ends, with only its own
/// subscription and, when given, a close recorded at that generation.
fn observed(unsettled_close: Option<u64>) -> usize {
    let directory = tempfile::tempdir().unwrap();
    let host = completion_wake_host();
    let chat = TerminalId::new();
    let weak = Arc::downgrade(&host);
    let (sent, received) = crossbeam_channel::unbounded();
    let (handle, launch) =
        direct_completion_actor("exec /bin/cat", directory.path(), move |update| {
            let kind = match update {
                Update::Observed { .. } => Some(true),
                Update::Activity { .. } => Some(false),
                _ => None,
            };
            changed(&weak, chat, update);
            if let Some(kind) = kind {
                let _ = sent.send(kind);
            }
        });
    completion_wake_record(&host, chat, uuid::Uuid::new_v4(), handle.clone(), launch);
    {
        let mut state = host.lock().unwrap();
        if let Some(generation) = unsettled_close {
            let instance = state.chats[&chat].execution_instance();
            state
                .unconfirmed_deliberate_closes
                .insert(chat, (instance, generation));
        }
        let mut stream = state.chats[&chat].stream();
        stream.subscribers.insert(EXECUTION_CLIENT, false);
        stream
            .observations
            .insert(EXECUTION_CLIENT, Observation::default());
    }
    // A start arms the first update for the client that asked for it.
    handle.observe_next_update();
    let mut observed = 0;
    for _ in 0..UPDATES {
        handle.command(Command::Interrupt).unwrap();
        while received.recv_timeout(Duration::from_secs(5)).unwrap() {
            observed += 1;
        }
    }
    // The actor reports activity before the observation that follows it, so
    // the last activity is received after every earlier update's observation.
    handle.close().unwrap();
    observed
}
