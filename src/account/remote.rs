//! Account lifecycle requests, replies and the reservation contract.
use super::AccountId;
use crate::agent::Provider;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Operation {
    Create {
        provider: Provider,
        copy_codex_config: bool,
    },
    Link {
        provider: Provider,
        key: uuid::Uuid,
        path: String,
    },
    Register {
        provider: Provider,
        key: uuid::Uuid,
    },
    Abandon {
        provider: Provider,
        key: uuid::Uuid,
    },
    Remove {
        id: AccountId,
    },
    /// Lists an unregistered managed home again under its original key, once
    /// its provider confirms the login.
    Restore {
        provider: Provider,
        key: uuid::Uuid,
    },
    RemovalPlan {
        id: AccountId,
    },
    Archive {
        id: AccountId,
        move_to: Option<AccountId>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalPlan {
    pub conversations: usize,
}

/// Maximum number of left-out sidecar entries returned in one [`Archived`]
/// reply so the response stays well within frame bounds.
pub const MAX_LEFT_OUT_FILES: usize = 20;

fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// Why a file beside a copied conversation was left out of the copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeftOutReason {
    Unreadable,
    Link,
}

impl LeftOutReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unreadable => "couldn't be read",
            Self::Link => "symbolic link",
        }
    }
}

/// A file beside a copied conversation that was left out of the copy.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LeftOutFile {
    pub name: String,
    pub reason: LeftOutReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Archived {
    pub revision: u64,
    pub moved: usize,
    /// Files beside copied conversations that were left out of the copy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<LeftOutFile>,
    /// Additional left-out files omitted beyond [`MAX_LEFT_OUT_FILES`].
    #[serde(default, skip_serializing_if = "is_zero")]
    pub left_out_more: usize,
}

impl Archived {
    /// A concise sentence naming the sidecar files left out of the copy, or
    /// `None` when nothing was left out.
    pub fn left_out_summary(&self) -> Option<String> {
        const SHOWN: usize = 3;
        let total = self.left_out.len() + self.left_out_more;
        if total == 0 {
            return None;
        }
        if self.left_out.is_empty() {
            return Some(if total == 1 {
                "1 file beside the chats was left out of the copy.".to_owned()
            } else {
                format!("{total} files beside the chats were left out of the copy.")
            });
        }
        let mut items: Vec<String> = self
            .left_out
            .iter()
            .take(SHOWN)
            .map(|entry| format!("{} ({})", entry.name, entry.reason.label()))
            .collect();
        let remaining = total.saturating_sub(items.len());
        if remaining > 0 {
            items.push(format!("and {remaining} more"));
        }
        Some(format!("Left out of the copy: {}.", items.join(", ")))
    }
}

#[cfg(feature = "host")]
mod removal;
#[cfg(feature = "host")]
pub use removal::{archive, archive_accounts, removal_plan};

#[cfg(feature = "host")]
pub mod transactions;

#[cfg(any(feature = "ui", feature = "host"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Created {
    pub key: uuid::Uuid,
    pub home: std::path::PathBuf,
    pub recipe: crate::model::LaunchRecipe,
    /// The names of the settings the home's were copied without; see
    /// [`left_out`](super::home::left_out).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<String>,
}

#[cfg(any(feature = "ui", feature = "host"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Settled {
    Registered {
        registry: super::registry::Registry,
        identity: Option<super::Identity>,
        snapshot: Option<Box<super::UsageSnapshot>>,
    },
    Duplicate {
        existing: AccountId,
        registry: Option<super::registry::Registry>,
    },
    Abandoned(Option<super::registry::Registry>),
}

/// Another process held one of the account list's locks when the daemon
/// asked for it without waiting. Nothing was read or changed, so the same
/// request can be made again; [`patiently`](super::registry::patiently) does so for a moment first.
///
/// Carried as the source of an [`std::io::ErrorKind::WouldBlock`] error, so a
/// caller that only reports the error still shows this sentence rather than
/// the operating system's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ListHeld {
    /// The registry lock: another window, or another account operation of
    /// the daemon, is writing the list.
    #[error("Another window is saving the account list. Try again in a moment.")]
    Registry,
    /// The account lifecycle lock. Account changes hold it, and so does every
    /// start of an agent or terminal on an account cagents manages, for as
    /// long as its process takes to start.
    #[error(
        "Another window is changing accounts, or an agent is starting on one. Try again in a moment."
    )]
    Lifecycle,
}

impl ListHeld {
    /// `error` from a non-blocking `flock` of this lock, as this refusal
    /// when the lock was held; any other failure as it stands.
    pub(crate) fn flock_error(self, error: std::io::Error) -> std::io::Error {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            std::io::Error::new(std::io::ErrorKind::WouldBlock, self)
        } else {
            error
        }
    }

    /// This refusal, if `error` is one.
    #[cfg(feature = "host")]
    pub fn of(error: &std::io::Error) -> Option<Self> {
        error.get_ref()?.downcast_ref().copied()
    }
}

/// What restoring an unregistered home recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Restored {
    /// The home is listed again under its original key.
    Listed,
    /// Its login is the one this account already uses, so the home was
    /// recorded archived: hidden from new work, but its saved conversations
    /// still resume.
    Archived { duplicate_of: AccountId },
    /// The registry already knows this home. It may be listed under a
    /// linked account's key or recorded as a pending sign-in.
    AlreadyRegistered,
}

/// The reply to [`Operation::Restore`].
#[cfg(any(feature = "ui", feature = "host"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoredHome {
    pub registry: super::registry::Registry,
    pub restored: Restored,
}

#[cfg(feature = "host")]
pub(crate) fn execute(_operation: Operation) -> Result<serde_json::Value, String> {
    Err("Account lifecycle requires the selected daemon's scoped admission reservation".into())
}

/// The daemon's hold on the accounts and homes one lifecycle operation
/// changes. While it is held no other operation can change them, and each
/// step checks that it still is before it writes anything.
#[cfg(feature = "host")]
pub trait Reservation {
    /// Checks that the reservation still holds, waiting out an account list
    /// another process holds for a moment.
    fn verify(&self) -> std::io::Result<()>;
    /// Checks that the reserved homes and registrations are still as
    /// `registry` records them.
    fn verify_registry(&self, registry: &super::registry::Registry) -> Result<(), String>;
    /// Links the reserved home for `provider`'s account `key` at `operand`,
    /// returning where it now is.
    fn link_home(
        &self,
        provider: crate::agent::Provider,
        key: uuid::Uuid,
        operand: &std::path::Path,
    ) -> Result<std::path::PathBuf, String>;
    /// Creates a home for a new account of `provider` and registers it as
    /// pending, under this reservation.
    fn create_pending_home(
        &self,
        store: &super::registry::Store,
        homes: &super::home::Homes,
        provider: crate::agent::Provider,
        started_at: u64,
        system: Option<&std::path::Path>,
        config: super::home::CodexConfig,
    ) -> std::io::Result<(uuid::Uuid, std::path::PathBuf)>;
    /// Makes `attempt` again while another process holds the account list,
    /// for as long as the daemon is patient.
    fn patiently<T>(&self, attempt: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T>;
    /// Saves the pending sign-out and advances the reservation's registry basis.
    fn record_sign_out_pending(
        &self,
        store: &super::registry::Store,
        key: uuid::Uuid,
    ) -> Result<(), LifecycleError>;
    /// Runs `effect` once the reservation is verified, as one patient attempt.
    fn commit<T>(&self, effect: impl FnMut() -> std::io::Result<T>) -> Result<T, LifecycleError>;
}

/// Why an account lifecycle operation did not complete.
#[cfg(feature = "host")]
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum LifecycleError {
    /// The daemon stayed too busy to admit the change. Nothing changed, so
    /// the same request can be sent again.
    #[error("{}", crate::terminal_ipc::DAEMON_BUSY)]
    Busy,
    /// Another process held the account list's lock past the daemon's
    /// patience. Nothing changed, so the same request can be sent again.
    #[error(transparent)]
    ListHeld(ListHeld),
    #[error("{0}")]
    Failed(String),
}

#[cfg(feature = "host")]
impl From<std::io::Error> for LifecycleError {
    fn from(error: std::io::Error) -> Self {
        match ListHeld::of(&error) {
            Some(held) => Self::ListHeld(held),
            None => Self::Failed(error.to_string()),
        }
    }
}

#[cfg(feature = "host")]
impl From<String> for LifecycleError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

#[cfg(feature = "host")]
impl From<&str> for LifecycleError {
    fn from(message: &str) -> Self {
        Self::Failed(message.into())
    }
}

#[cfg(feature = "host")]
#[cfg(any(test, feature = "test-support"))]
pub fn login_recipe(
    account: &super::Account,
    program: std::path::PathBuf,
) -> Result<crate::model::LaunchRecipe, String> {
    login_recipe_with_path(
        account,
        program,
        super::probe::current_search_path().as_deref(),
    )
}

#[cfg(feature = "host")]
pub fn login_recipe_with_path(
    account: &super::Account,
    program: std::path::PathBuf,
    search_path: Option<&std::ffi::OsStr>,
) -> Result<crate::model::LaunchRecipe, String> {
    let mut environment = std::collections::BTreeMap::new();
    if let Some(path) = search_path.and_then(|path| path.to_str()) {
        environment.insert("PATH".into(), path.into());
    }
    let program = program.to_str().ok_or("Provider path is not UTF-8")?;
    let path = search_path
        .and_then(|path| path.to_str())
        .unwrap_or_default();
    let mut recipe = crate::model::LaunchRecipe {
        // Muse's `muse` may be a wrapper that cannot run `login`.
        program: account
            .provider
            .subcommand_program(program, std::path::Path::new("/"), path),
        arguments: match account.provider {
            Provider::Claude => vec!["auth".into(), "login".into(), "--claudeai".into()],
            Provider::Codex => vec!["login".into(), "--device-auth".into()],
            Provider::Antigravity => ["acp", "--login", "--disable-telemetry"]
                .map(str::to_owned)
                .into(),
            Provider::Muse => vec!["login".into()],
            Provider::Omp => {
                return Err(format!(
                    "{} manages its own sign-in",
                    account.provider.label()
                ));
            }
        },
        working_directory: std::env::var_os("HOME")
            .ok_or("Remote HOME is unavailable")?
            .into(),
        environment,
        unset_environment: account
            .credential_overrides()
            .iter()
            .map(|name| (*name).into())
            .collect(),
    };
    account.bind_home(&mut recipe)?;
    Ok(recipe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archived_json_defaults_and_left_out_summary() {
        let legacy: Archived = serde_json::from_str(r#"{"revision":4,"moved":2}"#).unwrap();
        assert_eq!(
            legacy,
            Archived {
                revision: 4,
                moved: 2,
                left_out: Vec::new(),
                left_out_more: 0,
            }
        );
        assert_eq!(legacy.left_out_summary(), None);
        assert_eq!(
            serde_json::to_value(&legacy).unwrap(),
            serde_json::json!({"revision": 4, "moved": 2})
        );

        let partial = Archived {
            revision: 5,
            moved: 1,
            left_out: vec![
                LeftOutFile {
                    name: "tool-results/output.txt".into(),
                    reason: LeftOutReason::Unreadable,
                },
                LeftOutFile {
                    name: "subagents/agent-link.jsonl".into(),
                    reason: LeftOutReason::Link,
                },
            ],
            left_out_more: 0,
        };
        assert_eq!(
            partial.left_out_summary().as_deref(),
            Some(
                "Left out of the copy: tool-results/output.txt (couldn't be read), subagents/agent-link.jsonl (symbolic link)."
            )
        );
        let roundtrip: Archived =
            serde_json::from_value(serde_json::to_value(&partial).unwrap()).unwrap();
        assert_eq!(roundtrip, partial);

        let truncated = Archived {
            revision: 6,
            moved: 1,
            left_out: vec![
                LeftOutFile {
                    name: "a".into(),
                    reason: LeftOutReason::Unreadable,
                },
                LeftOutFile {
                    name: "b".into(),
                    reason: LeftOutReason::Link,
                },
                LeftOutFile {
                    name: "c".into(),
                    reason: LeftOutReason::Unreadable,
                },
                LeftOutFile {
                    name: "d".into(),
                    reason: LeftOutReason::Link,
                },
            ],
            left_out_more: 2,
        };
        assert_eq!(
            truncated.left_out_summary().as_deref(),
            Some(
                "Left out of the copy: a (couldn't be read), b (symbolic link), c (couldn't be read), and 3 more."
            )
        );
    }
}
