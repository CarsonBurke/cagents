//! Whether a chat's last agent has ended where no record here settles it.
//!
//! An agent runs in a helper whose record is written before it takes any
//! input, and collected once it ended and no pane here names it. So a chat can
//! outlast its record: one closed in a window on another computer, whose saved
//! chats this daemon doesn't see; one a daemon with another state folder, or an
//! earlier copy of this registry, started. Its processes then tell.
//!
//! An agent whose start failed before its provider confirmed the conversation
//! has a record, but only of its end: it says nothing of the conversation. Such
//! a chat comes here too, once that record shows the agent ended. Its failed
//! start can still be retried as it was, beside the resume prepared here. Both
//! are only allocations: admission lets one process at a time on a
//! conversation, whichever starts first.
use super::*;
use crate::daemon::{
    holder_registry::{self, Kind},
    lost_processes::{self, Survivor, Unrecorded},
};
use std::time::{Duration, Instant};

/// What is left of a chat's last agent.
pub(super) enum Left {
    Nothing,
    /// This process may be it.
    Process {
        pid: i32,
        name: String,
    },
    /// Some processes couldn't be read.
    Unread,
    /// Processes don't tell of this chat.
    Untraceable,
}

/// How long processes that can't be read, as they start or end, get to settle.
const SETTLES: Duration = Duration::from_secs(2);

/// Looks for what is left of the agent that last ran `source`, which no record
/// ties to its conversation. Only processes of this user count: no other's can write to the
/// conversation. One started elsewhere with the same account home, on another
/// computer or in a container of its own, can't be seen from here.
///
/// # Errors
///
/// Another process recorded for this conversation hasn't ended.
pub(super) fn left_of(
    host: &SharedHost,
    source: &Session,
) -> Result<Left, chat::protocol::SetupError> {
    let conversation = source
        .launch
        .session_id
        .as_deref()
        .and_then(|id| uuid::Uuid::parse_str(id).ok());
    // A terminal opened on the chat could write to it as well.
    let (Some(conversation), None) = (conversation, &source.terminal) else {
        return Ok(Left::Untraceable);
    };
    let Ok(folder) = source.launch.recipe.working_directory.canonicalize() else {
        return Ok(Left::Untraceable);
    };
    // No start of it can begin while this looks.
    let Ok(_fence) = reserve_unhosted_allocation(host, source, None) else {
        // Another window's start or close has it.
        return Err(chat::protocol::SetupError::Unavailable(
            retained_resume::UNSETTLED_ADMISSION.into(),
        ));
    };
    retained_resume::require_owners_ended(host, source)?;
    let until = Instant::now() + SETTLES;
    loop {
        match look(host, source, conversation, &folder) {
            Ok(None) => return Ok(Left::Nothing),
            Ok(Some((pid, name))) => return Ok(Left::Process { pid, name }),
            Err(_) if Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            Err(error) => {
                tracing::warn!(chat = %source.id, %error, "cannot tell what is left of a chat's last agent");
                return Ok(Left::Unread);
            }
        }
    }
}

fn look(
    host: &SharedHost,
    source: &Session,
    conversation: uuid::Uuid,
    folder: &std::path::Path,
) -> Result<Option<(i32, String)>, String> {
    let helper = holder_registry::holding_process(source.id, Kind::Native)
        .map_err(|error| error.to_string())?;
    if let Some(pid) = helper {
        return Ok(Some((pid, "cagentsd".into())));
    }
    let given = super::super::agent_execution::registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .authorities_given()?;
    let own = given
        .iter()
        .find_map(|(given, session)| (*session == source.id).then_some(given.as_str()));
    let writer = lost_processes::writer_of(&Unrecorded {
        provider: source.launch.provider,
        conversation,
        folder,
        authority: own,
        given_elsewhere: &|it| given.get(it).is_some_and(|session| *session != source.id),
    })?;
    Ok(writer.map(|Survivor { pid, name, .. }| (pid, name)))
}
