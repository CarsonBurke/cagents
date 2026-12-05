//! The window's side of a device's histories: a device window asks the
//! device's daemon ([`crate::device`]) rather than reading this computer's.
use crate::account::{
    Account,
    probe::conversations::{Listed, Unlisted},
};
use crate::device_service::{Operation, ReadConnection, ReadFailure, Reply as DeviceReply};
use crate::wire::{Reply, Request};
use std::path::PathBuf;

/// What a device too old to list its conversations is told to do.
fn outdated(device: &str) -> String {
    format!(
        "{device} runs an older cagents that can't list the conversations kept there. Run \
         `cagents device update {device}`, then open Resume again."
    )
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

fn connect() -> Result<ReadConnection, String> {
    ReadConnection::open(crate::terminal_ipc::CONVERSATION_HISTORY_PROTOCOL, outdated)
        .map_err(failure)
}

fn ask(connection: &mut ReadConnection, request: &Request) -> Result<Reply, String> {
    let request = serde_json::to_string(request).map_err(|error| error.to_string())?;
    match connection
        .request(Operation::ConversationHistory(request))
        .map_err(failure)?
    {
        DeviceReply::ConversationHistory(reply) => serde_json::from_str(&reply).map_err(|error| {
            format!("The device's list of conversations could not be read: {error}")
        }),
        _ => Err("The device answered with something other than its conversations.".into()),
    }
}

fn unexpected() -> String {
    "The device answered with something other than what was asked.".into()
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
        check.truncate(crate::wire::MAX_PATHS);
        resolve.truncate(crate::wire::MAX_PATHS);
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

/// What a device's agent listed of its conversations, which of them
/// something holds, and the directories they ran in that are gone.
pub struct Agent {
    pub listed: Result<Option<Vec<Listed>>, Unlisted>,
    pub held: Vec<String>,
    pub missing: Vec<PathBuf>,
}

/// Asks `account`'s agent on the device for its conversations. A failure to
/// ask is its own error, apart from the agent's.
pub fn agent(account: Account, home: Option<PathBuf>) -> Result<Agent, String> {
    let mut connection = connect()?;
    match ask(&mut connection, &Request::Agent { account, home })? {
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
