//! The window's side of a device's histories: a device window asks the
//! device's daemon ([`crate::device`]) rather than reading this computer's.
use crate::account::{
    Account,
    probe::conversations::{Listed, Unlisted},
};
use crate::device_service::{
    Operation, ReadConnection, ReadFailure, Reply as DeviceReply, shared_read::SharedReads,
};
use crate::wire::{Reply, Request};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

/// What a device too old to list its conversations is told to do. Without
/// one, the daemon is this computer's, older than this window.
fn outdated(device: Option<&str>) -> String {
    match device {
        Some(device) => format!(
            "{device} runs an older cagents that can't list the conversations kept there. Run \
             `cagents device update {device}`, then open Resume again."
        ),
        None => crate::device_service::device_outdated(None, "can't list saved conversations"),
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
    open_connection().map_err(connection_failure)
}

fn open_connection() -> Result<ReadConnection, ReadFailure> {
    ReadConnection::open(crate::terminal_ipc::CONVERSATION_HISTORY_PROTOCOL, outdated)
}

/// A restore can proceed through its existing fallback if the saved history
/// cannot confirm a held message or resume point promptly.
fn connect_for_history_check() -> Result<ReadConnection, String> {
    const HISTORY_CHECK_BUDGET: Duration = Duration::from_secs(5);
    ReadConnection::open_until(
        crate::terminal_ipc::CONVERSATION_HISTORY_PROTOCOL,
        outdated,
        Instant::now() + HISTORY_CHECK_BUDGET,
    )
    .map_err(connection_failure)
}

fn connection_failure(failure: ReadFailure) -> String {
    match failure {
        ReadFailure::Disconnected { device, detail } => {
            tracing::warn!(%detail, "could not reach the device to list its conversations");
            format!(
                "Couldn't reach {device} to list its conversations. Open Resume again once \
                 {device} is back."
            )
        }
        ReadFailure::Failed(message) => message,
    }
}

fn ask(connection: &mut ReadConnection, request: &Request) -> Result<Reply, String> {
    ask_device(connection, request).map_err(failure)
}

/// The answer to a `request` made for each of the window's drafts at once,
/// asked once for all those that ask the same. To `refresh` is to see what the
/// device says from now on, which an answer already on its way may not.
fn ask_for_draft(request: &Request, refresh: bool) -> Result<Reply, String> {
    static ASKED: SharedReads<String, Result<Reply, String>> = SharedReads::new();
    let question = written(request).map_err(failure)?;
    let read = || ask(&mut connect()?, request);
    if refresh {
        ASKED.ask_afresh(question, read)
    } else {
        ASKED.ask(question, read)
    }
}

fn ask_device(connection: &mut ReadConnection, request: &Request) -> Result<Reply, ReadFailure> {
    match connection.request(Operation::ConversationHistory(written(request)?))? {
        DeviceReply::ConversationHistory(reply) => serde_json::from_str(&reply).map_err(|error| {
            tracing::warn!(%error, "the device's conversation reply could not be read");
            ReadFailure::Failed(
                "The device answered in a way this cagents doesn't understand. Update cagents on \
             both computers, then open Resume again."
                    .to_owned(),
            )
        }),
        _ => Err(ReadFailure::Failed(unexpected())),
    }
}

/// The window's own launch settings; only a setting that isn't UTF-8 fails,
/// which no device would read the same either.
fn written(request: &Request) -> Result<String, ReadFailure> {
    serde_json::to_string(request).map_err(|error| {
        tracing::warn!(%error, "a conversation history request could not be written");
        ReadFailure::Failed(
            "A launch setting couldn't be sent to the device. Check the account's settings, then \
         open Resume again."
                .to_owned(),
        )
    })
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
pub fn opening_name(launch: crate::chat::Launch) -> Result<Option<String>, ReadFailure> {
    match ask_device(&mut open_connection()?, &Request::OpeningName { launch })? {
        Reply::OpeningName(name) => Ok(name),
        _ => Err(ReadFailure::Failed(unexpected())),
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
    match ask(&mut connect_for_history_check()?, &request)? {
        Reply::Delivered(delivered) => Ok(delivered),
        _ => Err(unexpected()),
    }
}

/// For each of `checks`, whether the device's saved history has moved on
/// past the turn, in order. Confirmed batches survive a later refusal or an
/// exhausted deadline. An unanswered check leaves its conversation on offer.
pub fn advanced(
    checks: Vec<(crate::chat::Launch, crate::update::in_flight::ResumePoint)>,
) -> Vec<bool> {
    if checks.is_empty() {
        return Vec::new();
    }
    let mut answers = vec![false; checks.len()];
    let result = connect_for_history_check().and_then(|mut connection| {
        read_advanced_batches(&checks, &mut answers, |request| {
            ask(&mut connection, request)
        })
    });
    if let Err(error) = result {
        tracing::warn!(%error, "the device couldn't say whether some interrupted conversations moved on");
    }
    answers
}

fn read_advanced_batches(
    checks: &[(crate::chat::Launch, crate::update::in_flight::ResumePoint)],
    answers: &mut [bool],
    mut ask: impl FnMut(&Request) -> Result<Reply, String>,
) -> Result<(), String> {
    use crate::wire::MAX_CHECKS;

    for (checks, answers) in checks
        .chunks(MAX_CHECKS)
        .zip(answers.chunks_mut(MAX_CHECKS))
    {
        let request = Request::Advanced {
            checks: checks.to_vec(),
        };
        match ask(&request)? {
            Reply::Advanced(found) if found.len() == checks.len() => {
                answers.copy_from_slice(&found)
            }
            _ => return Err(unexpected()),
        }
    }
    Ok(())
}

/// The permission mode a draft of the device's `launch` starts in, read from
/// the device's provider configuration as
/// [`cagents_project_trust::draft_permission::draft`] reads this computer's. To
/// `refresh` is to ask even while the same is being asked.
pub fn draft_permission(
    launch: crate::chat::Launch,
    refresh: bool,
) -> Result<Option<String>, String> {
    let request = Request::DraftPermission {
        launch,
        remembered: None,
    };
    match ask_for_draft(&request, refresh)? {
        Reply::DraftPermission(mode) => Ok(mode),
        _ => Err(unexpected()),
    }
}

/// The model a draft of the device's `launch` that names none runs on, read
/// from the device's provider settings as
/// [`crate::chat::draft_model::configured`] reads this computer's. A device
/// from before this request answers with an error.
pub fn draft_model(launch: crate::chat::Launch) -> Result<Option<String>, String> {
    match ask_for_draft(&Request::DraftModel { launch }, false)? {
        Reply::DraftModel(model) => Ok(model),
        _ => Err(unexpected()),
    }
}

/// Which conversations had some of `query`'s words said in them, on the
/// computer this window shows, this one included: its daemon keeps what was
/// said.
pub fn messages(query: String) -> Result<crate::wire::Messages, Unheard> {
    let too_old = std::cell::Cell::new(false);
    let connection = ReadConnection::open(
        crate::terminal_ipc::CONVERSATION_HISTORY_PROTOCOL,
        |device| {
            too_old.set(true);
            outdated(device)
        },
    );
    let reply = connection
        .map_err(connection_failure)
        .and_then(|mut daemon| ask(&mut daemon, &Request::Messages { query }));
    match reply {
        Ok(Reply::Messages(messages)) => Ok(messages),
        Err(error) if too_old.get() || error.contains(crate::wire::UNKNOWN) => {
            Err(Unheard::Outdated)
        }
        reply => {
            tracing::warn!(error = ?reply.err(), "what was said in chats was not searched");
            Err(Unheard::Failed)
        }
    }
}

/// Why nobody looked through what was said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unheard {
    /// The daemon is from before it kept what was said.
    Outdated,
    Failed,
}

/// Resolve an inherited permission against policy on the selected device.
/// A daemon that supplies only the ordinary preview has approved no override.
/// To `refresh` is to ask even while the same is being asked.
pub fn remembered_draft_permission(
    launch: crate::chat::Launch,
    remembered: String,
    refresh: bool,
) -> Result<crate::wire::DraftPermissionResolution, String> {
    let provider = launch.provider;
    let request = Request::DraftPermission {
        launch,
        remembered: Some(remembered.clone()),
    };
    let reply = ask_for_draft(&request, refresh)?;
    checked_draft_permission(reply, provider, &remembered)
}

/// An older device answers with the provider's own default where policy
/// forbids `remembered`, so a mode that allows more is dropped.
fn checked_draft_permission(
    reply: Reply,
    provider: crate::agent::Provider,
    remembered: &str,
) -> Result<crate::wire::DraftPermissionResolution, String> {
    use crate::agent_execution::permission::allows_no_more;
    match reply {
        Reply::DraftPermissionResolved(mut resolution) => {
            resolution.mode = resolution
                .mode
                .filter(|mode| allows_no_more(provider, remembered, mode));
            resolution.apply_remembered &= resolution.mode.is_some();
            Ok(resolution)
        }
        Reply::DraftPermission(_) => {
            Err("Update the device to verify a remembered permission mode.".into())
        }
        _ => Err(unexpected()),
    }
}

/// Only a positive answer proves a listed transcript is missing. An older
/// daemon or interrupted read leaves the ordinary resume decision in place.
pub fn transcript_missing(path: PathBuf) -> bool {
    connect_for_history_check().is_ok_and(|mut connection| {
        matches!(
            ask(&mut connection, &Request::TranscriptMissing { path }),
            Ok(Reply::TranscriptMissing(true))
        )
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::MAX_CHECKS;

    #[test]
    fn a_legacy_draft_preview_cannot_authorize_a_launch_mode() {
        use crate::agent::Provider::Claude;
        let legacy = Reply::DraftPermission(Some("bypassPermissions".into()));
        assert!(checked_draft_permission(legacy, Claude, "bypassPermissions").is_err());
        let verified = crate::wire::DraftPermissionResolution {
            mode: Some("acceptEdits".into()),
            apply_remembered: false,
        };
        let answer = Reply::DraftPermissionResolved;
        assert_eq!(
            checked_draft_permission(answer(verified.clone()), Claude, "bypassPermissions"),
            Ok(verified.clone())
        );
        // The provider's default on that device allows more than was chosen.
        assert_eq!(
            checked_draft_permission(answer(verified), Claude, "manual"),
            Ok(crate::wire::DraftPermissionResolution {
                mode: None,
                apply_remembered: false,
            })
        );
    }

    #[test]
    fn answered_advancement_checks_survive_a_failed_later_batch() {
        let launch = crate::chat::Launch {
            provider: crate::agent::Provider::Codex,
            recipe: crate::model::LaunchRecipe {
                program: "codex".into(),
                arguments: Vec::new(),
                working_directory: "/fixture".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some("fixture-thread".into()),
            draft_model: None,
        };
        let point: crate::update::in_flight::ResumePoint =
            serde_json::from_value(serde_json::json!({
                "provider": "Codex",
                "session": "fixture-thread",
                "turn": "fixture-turn",
            }))
            .unwrap();
        let checks = vec![(launch, point); MAX_CHECKS + 2];
        let mut answered = vec![false; checks.len()];
        let mut calls = 0;
        let outcome = read_advanced_batches(&checks, &mut answered, |request| {
            let Request::Advanced { checks } = request else {
                panic!("the read must request advancement");
            };
            calls += 1;
            match calls {
                1 => {
                    assert_eq!(checks.len(), MAX_CHECKS);
                    let mut found = vec![false; MAX_CHECKS];
                    found[0] = true;
                    found[MAX_CHECKS - 1] = true;
                    Ok(Reply::Advanced(found))
                }
                2 => {
                    assert_eq!(checks.len(), 2);
                    Err("the fixture withheld this reply until the deadline".into())
                }
                _ => panic!("a failed batch uses the remaining fallback"),
            }
        });
        assert!(outcome.is_err());
        assert_eq!(calls, 2);
        assert!(answered[0] && answered[MAX_CHECKS - 1]);
        assert_eq!(answered.iter().filter(|&&answer| answer).count(), 2);
        assert_eq!(&answered[MAX_CHECKS..], &[false, false]);
    }
}
