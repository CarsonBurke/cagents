//! The window's side of a device's histories: a device window asks the
//! device's daemon ([`crate::device`]) rather than reading this computer's.
use crate::account::{
    Account,
    probe::conversations::{Listed, Unlisted},
};
use crate::device_service::{Operation, ReadConnection, ReadFailure, Reply as DeviceReply};
use crate::wire::{Reply, Request};
use std::path::PathBuf;

/// What a device too old to list its conversations is told to do. Without
/// one, the daemon is this computer's, older than this window.
fn outdated(device: Option<&str>) -> String {
    match device {
        Some(device) => format!(
            "{device} runs an older cagents that can't list the conversations kept there. Run \
             `cagents device update {device}`, then open Resume again."
        ),
        None => "This computer's cagents service is older than this window. Restart cagents, \
                 then open Resume again."
            .to_owned(),
    }
}

/// Why a request got no answer, in a sentence for the person.
fn failure(failure: ReadFailure) -> String {
    match failure {
        ReadFailure::Disconnected { device, detail } => {
            tracing::warn!(%detail, "lost the device while listing its conversations");
            format!(
                "Lost the connection to {device} while listing its conversations, so some may be \
                 missing. Open Resume again once {device} is back."
            )
        }
        ReadFailure::Failed(message) => message,
    }
}

/// A connection to ask on; one that can't be made has listed nothing yet.
fn connect() -> Result<ReadConnection, String> {
    ReadConnection::open(crate::terminal_ipc::CONVERSATION_HISTORY_PROTOCOL, outdated).map_err(
        |failure| match failure {
            ReadFailure::Disconnected { device, detail } => {
                tracing::warn!(%detail, "could not reach the device to list its conversations");
                format!(
                    "Couldn't reach {device} to list its conversations. Open Resume again once \
                     {device} is back."
                )
            }
            ReadFailure::Failed(message) => message,
        },
    )
}

fn ask(connection: &mut ReadConnection, request: &Request) -> Result<Reply, String> {
    // The window's own launch settings; only a setting that isn't UTF-8
    // fails, which no device would read the same either.
    let request = serde_json::to_string(request).map_err(|error| {
        tracing::warn!(%error, "a conversation history request could not be written");
        "A launch setting couldn't be sent to the device. Check the account's settings, then \
         open Resume again."
            .to_owned()
    })?;
    match connection
        .request(Operation::ConversationHistory(request))
        .map_err(failure)?
    {
        DeviceReply::ConversationHistory(reply) => serde_json::from_str(&reply).map_err(|error| {
            tracing::warn!(%error, "the device's conversation reply could not be read");
            "The device answered in a way this cagents doesn't understand. Update cagents on \
             both computers, then open Resume again."
                .to_owned()
        }),
        _ => Err(unexpected()),
    }
}

/// Only paths a request can spell: one that isn't UTF-8 can't be asked about.
fn spelled(paths: &mut Vec<PathBuf>) {
    paths.retain(|path| path.to_str().is_some());
    paths.truncate(crate::wire::MAX_PATHS);
}

fn unexpected() -> String {
    "The device answered with something other than what was asked. Update cagents on both \
     computers, then open Resume again."
        .into()
}

/// A listing of the device's transcripts, read page by page on one
/// connection, so a lost connection ends it rather than reading another
/// daemon's listing.
pub struct Listing {
    connection: ReadConnection,
    id: String,
    total: usize,
}

/// What opening a listing answered besides the listing.
pub struct Opened {
    pub listing: Listing,
    /// Which of the directories asked about no longer exist on the device.
    pub missing: Vec<PathBuf>,
    /// Each directory asked to resolve that resolves elsewhere there.
    pub resolved: Vec<(PathBuf, PathBuf)>,
}

impl Listing {
    pub fn open(
        seeds: Vec<crate::chat::Launch>,
        mut check: Vec<PathBuf>,
        mut resolve: Vec<PathBuf>,
    ) -> Result<Opened, String> {
        spelled(&mut check);
        spelled(&mut resolve);
        let mut connection = connect()?;
        match ask(
            &mut connection,
            &Request::Open {
                seeds,
                check,
                resolve,
            },
        )? {
            Reply::Opened {
                listing,
                total,
                missing,
                resolved,
            } => Ok(Opened {
                listing: Self {
                    connection,
                    id: listing,
                    total,
                },
                missing,
                resolved,
            }),
            _ => Err(unexpected()),
        }
    }

    pub fn total(&self) -> usize {
        self.total
    }

    pub fn read(&mut self, from: usize, limit: usize) -> Result<crate::Page, String> {
        let request = Request::Read {
            listing: self.id.clone(),
            from,
            limit,
        };
        match ask(&mut self.connection, &request)? {
            // A page that did not move on would be asked for again forever.
            Reply::Read(page) if page.read > from || from >= self.total => Ok(page),
            Reply::Read(_) => Err(crate::wire::EXPIRED.into()),
            _ => Err(unexpected()),
        }
    }

    /// Lets the device drop the listing now rather than once it is idle.
    pub fn close(mut self) {
        let request = Request::Close {
            listing: std::mem::take(&mut self.id),
        };
        if let Err(error) = ask(&mut self.connection, &request) {
            tracing::debug!(%error, "the device's conversation listing was not closed");
        }
    }
}

/// The channel name the device's conversation `launch` resumes opens with,
/// read there as [`crate::opening_name`] reads it here.
pub fn opening_name(launch: crate::chat::Launch) -> Result<Option<String>, String> {
    match ask(&mut connect()?, &Request::OpeningName { launch })? {
        Reply::OpeningName(name) => Ok(name),
        _ => Err(unexpected()),
    }
}

/// Whether the device's saved history of `session` shows `prompt` already
/// sent after each of `anchors`, as
/// [`crate::update::held_prompt_history::delivered`] reads it here.
pub fn delivered(
    session: crate::chat::Session,
    anchors: Vec<crate::model::HeldPromptAnchor>,
    prompt: String,
) -> Result<bool, String> {
    let request = Request::Delivered {
        session: Box::new(session),
        anchors,
        prompt,
    };
    match ask(&mut connect()?, &request)? {
        Reply::Delivered(delivered) => Ok(delivered),
        _ => Err(unexpected()),
    }
}

/// For each of `checks`, whether the device's saved history has moved on
/// past the turn, in order, asked at most [`crate::wire::MAX_CHECKS`] at a
/// time on one connection.
pub fn advanced(
    checks: Vec<(crate::chat::Launch, crate::update::in_flight::ResumePoint)>,
) -> Result<Vec<bool>, String> {
    let mut connection = connect()?;
    let mut answers = Vec::with_capacity(checks.len());
    for chunk in checks.chunks(crate::wire::MAX_CHECKS) {
        let request = Request::Advanced {
            checks: chunk.to_vec(),
        };
        match ask(&mut connection, &request)? {
            Reply::Advanced(found) if found.len() == chunk.len() => answers.extend(found),
            _ => return Err(unexpected()),
        }
    }
    Ok(answers)
}

/// The permission mode a draft of the device's `launch` starts in, read from
/// the device's provider configuration as
/// [`crate::chat::draft_permission::draft`] reads this computer's.
pub fn draft_permission(launch: crate::chat::Launch) -> Result<Option<String>, String> {
    match ask(
        &mut connect()?,
        &Request::DraftPermission {
            launch,
            remembered: None,
        },
    )? {
        Reply::DraftPermission(mode) => Ok(mode),
        _ => Err(unexpected()),
    }
}

/// Resolve an inherited permission against policy on the selected device.
/// A daemon that supplies only the ordinary preview has approved no override.
pub fn remembered_draft_permission(
    launch: crate::chat::Launch,
    remembered: String,
) -> Result<crate::wire::DraftPermissionResolution, String> {
    let reply = ask(
        &mut connect()?,
        &Request::DraftPermission {
            launch,
            remembered: Some(remembered),
        },
    )?;
    checked_draft_permission(reply)
}

fn checked_draft_permission(
    reply: Reply,
) -> Result<crate::wire::DraftPermissionResolution, String> {
    match reply {
        Reply::DraftPermissionResolved(resolution) => Ok(resolution),
        Reply::DraftPermission(_) => {
            Err("Update the device to verify a remembered permission mode.".into())
        }
        _ => Err(unexpected()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_legacy_draft_preview_cannot_authorize_a_launch_mode() {
        let legacy = Reply::DraftPermission(Some("bypassPermissions".into()));
        assert!(checked_draft_permission(legacy).is_err());
        let verified = crate::wire::DraftPermissionResolution {
            mode: Some("acceptEdits".into()),
            apply_remembered: false,
        };
        assert_eq!(
            checked_draft_permission(Reply::DraftPermissionResolved(verified.clone())),
            Ok(verified)
        );
    }
}

/// What a device's agent listed of its conversations, if it was asked to,
/// which of them something holds, and the directories they ran in that are
/// gone.
pub struct Agent {
    pub listed: Option<Result<Option<Vec<Listed>>, Unlisted>>,
    pub held: Vec<String>,
    pub missing: Vec<PathBuf>,
}

/// Asks the device which of `account`'s conversations something holds and
/// which ran in directories that are gone, listing them afresh from its
/// agent when `list`, or else going by `known`. A failure to ask the device
/// is its own error, apart from the agent's.
pub fn agent(
    account: Account,
    home: Option<PathBuf>,
    list: bool,
    mut known: Vec<(String, PathBuf)>,
) -> Result<Agent, String> {
    known.retain(|(_, directory)| directory.to_str().is_some());
    known.truncate(crate::wire::MAX_PATHS);
    let mut connection = connect()?;
    let request = Request::Agent {
        account,
        home,
        list,
        known,
    };
    match ask(&mut connection, &request)? {
        Reply::Agent {
            listed,
            held,
            missing,
        } => Ok(Agent {
            listed,
            held,
            missing,
        }),
        _ => Err(unexpected()),
    }
}
