//! The conversations an Agent Client Protocol agent keeps, as it lists them
//! with `session/list`, and whether something holds one of them now.
//!
//! Listing starts the agent's ACP server for a moment, as the account probe
//! does, and asks for nothing but the list: no session is opened, so nothing
//! is added to the conversations it lists. Antigravity 1.5.13 answers
//! `{"sessions": [{"sessionId", "cwd", "title", "updatedAt"}]}` in one page,
//! unordered; the protocol allows more pages through `nextCursor`.
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{Value, json};

use super::{Session, command_with_path, find_executable};
use crate::{account::Account, agent::Provider};

/// ACP's `auth_required` error code.
const AUTH_REQUIRED: i64 = -32000;
const METHOD_NOT_FOUND: i64 = -32601;

/// How long a listing may take, every page included.
const TIMEOUT: Duration = Duration::from_secs(20);
/// Pages asked for at most; an agent that keeps offering more is cut off.
const MAX_PAGES: usize = 64;
/// Conversations kept from one listing at most, the newest.
pub const MAX_CONVERSATIONS: usize = 5_000;
const MAX_ID: usize = 256;
/// Titles longer than this are cut before anything else reads them.
const MAX_TITLE_BYTES: usize = 4096;
/// Session directories looked at when finding a Muse conversation's lock.
const MUSE_ENTRY_LIMIT: usize = 100_000;

/// One conversation as the agent lists it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Listed {
    pub id: String,
    /// The directory the conversation works in.
    pub directory: PathBuf,
    /// What the agent or the person called it, or a short form of its first
    /// request where the agent keeps no title of its own.
    pub title: Option<String>,
    pub updated_at_unix_ms: Option<i64>,
}

/// Why an agent's conversations could not be listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Unlisted {
    /// It needs its sign-in first.
    SignedOut,
    /// It failed, stopped or did not answer in time. What went wrong is
    /// logged, not shown.
    Failed,
}

/// The conversations `account`'s agent lists, newest first and at most
/// [`MAX_CONVERSATIONS`]. `Ok(None)` when it is not installed or does not list
/// its conversations.
pub async fn list(
    account: &Account,
    search_path: Option<&OsStr>,
) -> Result<Option<Vec<Listed>>, Unlisted> {
    let provider = account.provider;
    let label = super::cli_name(provider);
    let arguments: &[&str] = match provider {
        // Telemetry stays off for cagents' ACP sessions.
        Provider::Antigravity => &["acp", "--disable-telemetry"],
        // So does contributor mode, as in Muse's native chat.
        Provider::Muse => &["acp", "--contributor-mode", "off"],
        Provider::Claude | Provider::Codex | Provider::Omp => return Ok(None),
    };
    let Some(program) = find_executable(provider.executable(), search_path) else {
        return Ok(None);
    };
    // Muse's own executable is a wrapper; its upstream one serves ACP.
    let program = match program.to_str() {
        Some(found) => PathBuf::from(provider.subcommand_program(
            found,
            Path::new("/"),
            search_path.and_then(OsStr::to_str).unwrap_or_default(),
        )),
        None => program,
    };
    let mut data = None;
    let listed = tokio::time::timeout(TIMEOUT, async {
        let mut command = if provider == Provider::Antigravity {
            if !account.is_system() {
                super::require_antigravity_account_home(&program, search_path)
                    .await
                    .map_err(Asked::Failed)?;
            }
            super::antigravity_command(account, &program, search_path).map_err(Asked::Failed)?
        } else {
            command_with_path(account, &program, search_path)
        };
        if provider == Provider::Muse {
            data = muse_data(&command);
        }
        command.args(arguments);
        let mut session = Session::spawn(command).await.map_err(Asked::Failed)?;
        let listed = ask(&mut session).await;
        // The answer is in; the agent's exit is not waited on for it.
        tokio::spawn(session.close());
        listed
    })
    .await
    .unwrap_or_else(|_| Err(Asked::Failed("it did not answer in time".into())));
    let listed = match listed {
        Ok(Some(mut listed)) if provider == Provider::Muse => {
            let read = tokio::task::spawn_blocking(move || {
                title_muse(data.as_deref(), &mut listed);
                listed
            });
            Ok(Some(read.await.unwrap_or_default()))
        }
        listed => listed,
    };
    listed.map_err(|asked| match asked {
        Asked::SignedOut => Unlisted::SignedOut,
        Asked::Failed(error) => {
            tracing::info!(%error, "{label} could not list its conversations");
            Unlisted::Failed
        }
    })
}

/// Muse's data folder, as `command` will find it.
fn muse_data(command: &tokio::process::Command) -> Option<PathBuf> {
    let command = command.as_std();
    let set = |name: &str| {
        match command.get_envs().find(|(key, _)| *key == name) {
            Some((_, value)) => value.map(OsStr::to_owned),
            None => std::env::var_os(name),
        }
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    };
    set("XDG_DATA_HOME")
        .or_else(|| Some(set("HOME")?.join(".local/share")))
        .map(|data| data.join("muse"))
}

/// Replaces the random names Muse lists its conversations by with what each
/// was first asked, keeping the names the person chose.
fn title_muse(data: Option<&Path>, listed: &mut [Listed]) {
    let mut openings = data.map_or_else(HashMap::new, |data| {
        let ids = listed.iter().map(|entry| entry.id.as_str()).collect();
        crate::agent::muse::Opening::read_all(data, &ids)
            .into_iter()
            .collect::<HashMap<_, _>>()
    });
    for entry in listed {
        let opening = openings.remove(&entry.id).unwrap_or_default();
        entry.title = entry
            .title
            .take()
            .filter(|title| opening.is_chosen(title))
            .or_else(|| crate::workspace_model::request_title(opening.request.as_deref()?));
    }
}

/// How asking went wrong.
enum Asked {
    SignedOut,
    Failed(String),
}

impl From<String> for Asked {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

/// `initialize`, then `session/list` page by page.
async fn ask(session: &mut Session) -> Result<Option<Vec<Listed>>, Asked> {
    session
        .send(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": 1,
            "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
            "clientInfo": {"name": "cagents", "title": "cagents", "version": env!("CARGO_PKG_VERSION")},
        }}))
        .await?;
    let initialized = reply(session, 1).await?.map_err(|error| refusal(&error))?;
    if !initialized["agentCapabilities"]["sessionCapabilities"]["list"].is_object() {
        return Ok(None);
    }
    let mut listed = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor: Option<String> = None;
    for page in 0..MAX_PAGES {
        let id = 2 + page as u64;
        let params = match &cursor {
            Some(cursor) => json!({"cursor": cursor}),
            None => json!({}),
        };
        session
            .send(&json!({"jsonrpc": "2.0", "id": id, "method": "session/list", "params": params}))
            .await?;
        let result = match reply(session, id).await? {
            Ok(result) => result,
            Err(error) if error["code"].as_i64() == Some(METHOD_NOT_FOUND) => {
                return Ok(None);
            }
            Err(error) => return Err(refusal(&error)),
        };
        for entry in result["sessions"].as_array().into_iter().flatten() {
            if let Some(conversation) = conversation(entry)
                && seen.insert(conversation.id.clone())
            {
                listed.push(conversation);
            }
        }
        match result["nextCursor"].as_str() {
            Some(next) if !next.is_empty() && cursor.as_deref() != Some(next) => {
                cursor = Some(next.to_owned());
            }
            _ => break,
        }
    }
    // Agents list in no promised order, so only the whole list tells which
    // conversations are the newest.
    listed.sort_by_key(|conversation| std::cmp::Reverse(conversation.updated_at_unix_ms));
    listed.truncate(MAX_CONVERSATIONS);
    Ok(Some(listed))
}

/// One listed conversation, or `None` for an entry cagents could not
/// resume: one without an identifier it can name or an absolute directory.
fn conversation(entry: &Value) -> Option<Listed> {
    let id = entry["sessionId"].as_str()?;
    if id.is_empty() || id.len() > MAX_ID || id.contains(char::is_control) {
        return None;
    }
    let directory = PathBuf::from(entry["cwd"].as_str()?);
    if !directory.is_absolute() {
        return None;
    }
    let title = entry["title"]
        .as_str()
        .map(|title| title[..title.floor_char_boundary(title.len().min(MAX_TITLE_BYTES))].trim())
        .filter(|title| !title.is_empty())
        .map(str::to_owned);
    Some(Listed {
        id: id.to_owned(),
        directory,
        title,
        updated_at_unix_ms: entry["updatedAt"]
            .as_str()
            .and_then(crate::account::parse_rfc3339)
            .and_then(|seconds| seconds.checked_mul(1000)),
    })
}

fn refusal(error: &Value) -> Asked {
    if error["code"].as_i64() == Some(AUTH_REQUIRED) {
        return Asked::SignedOut;
    }
    Asked::Failed(
        error["message"]
            .as_str()
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map_or_else(
                || "it refused".into(),
                |message| message[..message.floor_char_boundary(message.len().min(240))].to_owned(),
            ),
    )
}

/// The reply to request `id`, refusing any request of the agent's own and
/// passing over its notifications.
async fn reply(session: &mut Session, id: u64) -> Result<Result<Value, Value>, String> {
    loop {
        let frame = session.next().await?;
        if frame.get("method").is_some() {
            if let Some(request) = frame.get("id") {
                session
                    .send(&json!({"jsonrpc": "2.0", "id": request, "error": {
                        "code": METHOD_NOT_FOUND, "message": "cagents is only listing conversations",
                    }}))
                    .await?;
            }
            continue;
        }
        if frame["id"].as_u64() != Some(id) {
            continue;
        }
        return Ok(match frame.get("error") {
            Some(error) => Err(error.clone()),
            None => Ok(frame["result"].clone()),
        });
    }
}

/// Which of `ids`, conversations `provider` keeps under `root`, a running
/// process holds now, by the lock the agent takes on a conversation while
/// it runs it:
///
/// - Antigravity: `presence/ID.lock`, which stays behind after it exits.
/// - Muse: `sessions/YEAR/MONTH/DAY/ID/.session.lock` (not yet checked
///   against a running Muse).
///
/// A conversation whose lock is missing or not held is not held.
pub fn held<'a>(
    provider: Provider,
    root: &Path,
    ids: impl IntoIterator<Item = &'a str>,
) -> HashSet<String> {
    let ids = ids
        .into_iter()
        .filter(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
        .collect::<HashSet<_>>();
    let locks: Vec<(String, PathBuf)> = match provider {
        Provider::Antigravity => ids
            .iter()
            .map(|id| {
                (
                    (*id).to_owned(),
                    root.join("presence").join(format!("{id}.lock")),
                )
            })
            .collect(),
        Provider::Muse => muse_session_locks(&root.join("sessions"), &ids),
        Provider::Claude | Provider::Codex | Provider::Omp => Vec::new(),
    };
    #[cfg(target_os = "linux")]
    return held_linux(locks, Path::new("/proc"), || {
        std::fs::read_to_string("/proc/locks")
    });
    #[cfg(target_os = "macos")]
    locks
        .into_iter()
        .filter(|(_, lock)| is_locked(lock))
        .map(|(id, _)| id)
        .collect()
}

#[cfg(target_os = "linux")]
type FileIdentity = (u64, u64);

#[cfg(target_os = "linux")]
fn file_identity(metadata: &std::fs::Metadata) -> Option<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    metadata.is_file().then(|| (metadata.dev(), metadata.ino()))
}

#[cfg(target_os = "linux")]
fn named_lock(path: &Path) -> Option<FileIdentity> {
    file_identity(&std::fs::symlink_metadata(path).ok()?)
}

#[cfg(target_os = "linux")]
fn held_linux(
    locks: Vec<(String, PathBuf)>,
    proc_root: &Path,
    mut read_index: impl FnMut() -> std::io::Result<String>,
) -> HashSet<String> {
    let mut pending: Vec<_> = locks
        .into_iter()
        .filter_map(|(id, path)| Some((id, named_lock(&path)?, path)))
        .collect();
    if pending.is_empty() {
        return HashSet::new();
    }
    let wanted = pending.iter().map(|(_, identity, _)| *identity).collect();
    // The mounted procfs may number us differently from getpid(). Inspect
    // our own descriptions via self, independently of the global index.
    let own = descriptor_locks(&proc_root.join("self"), &wanted);
    let mut held: HashSet<_> = pending
        .extract_if(.., |(_, identity, path)| {
            own.contains(identity) && named_lock(path) == Some(*identity)
        })
        .map(|(id, _, _)| id)
        .collect();
    // The kernel can skip a row when unrelated locks change between pages.
    // Keep proven results and read again only while some remain unproven.
    for _ in 0..crate::flock::INDEX_READS {
        if pending.is_empty() {
            break;
        }
        let Ok(table) = read_index() else {
            continue;
        };
        let indexed = locked_inodes(&table);
        let mut confirmed = HashMap::new();
        held.extend(
            pending
                .extract_if(.., |(_, identity, path)| {
                    indexed.get(&identity.1).is_some_and(|owners| {
                        owners.iter().copied().any(|pid| {
                            confirmed
                                .entry(pid)
                                .or_insert_with(|| {
                                    descriptor_locks(&proc_root.join(pid.to_string()), &wanted)
                                })
                                .contains(identity)
                        })
                    }) && named_lock(path) == Some(*identity)
                })
                .map(|(id, _, _)| id),
        );
    }
    held
}

#[cfg(target_os = "macos")]
fn is_locked(lock: &Path) -> bool {
    use std::os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    };
    let Ok(named) = std::fs::symlink_metadata(lock) else {
        return false;
    };
    if !named.is_file() {
        return false;
    }
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(lock)
    else {
        return false;
    };
    if !file.metadata().is_ok_and(|metadata| {
        metadata.is_file() && metadata.dev() == named.dev() && metadata.ino() == named.ino()
    }) {
        return false;
    }
    // XNU tests both flock and record locks against this range. A conflicting
    // lock is sufficient here; we do not need to identify or signal its owner.
    let mut query = libc::flock {
        l_start: 0,
        l_len: 0,
        l_pid: 0,
        l_type: libc::F_WRLCK as libc::c_short,
        l_whence: libc::SEEK_SET as libc::c_short,
    };
    // SAFETY: file retains the descriptor and query is initialized writable
    // storage. F_GETLK queries a conflict without taking or changing a lock.
    (unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut query) } == 0)
        && query.l_type != libc::F_UNLCK as libc::c_short
}

/// Requested files this process has locked, authenticated against its descriptors.
#[cfg(target_os = "linux")]
fn descriptor_locks(process: &Path, wanted: &HashSet<FileIdentity>) -> HashSet<FileIdentity> {
    let Ok(descriptors) = std::fs::read_dir(process.join("fdinfo")) else {
        return HashSet::new();
    };
    let fd = process.join("fd");
    descriptors
        .flatten()
        .filter_map(|entry| {
            let descriptor = fd.join(entry.file_name());
            let expected = file_identity(&std::fs::metadata(&descriptor).ok()?)?;
            if !wanted.contains(&expected) {
                return None;
            }
            let info = std::fs::read_to_string(entry.path()).ok()?;
            if !info
                .lines()
                .filter_map(|line| line.strip_prefix("lock:"))
                .filter_map(lock_record)
                .any(|(_, inode)| inode == expected.1)
            {
                return None;
            }
            // A descriptor number can be reused while its fdinfo is read.
            let after = file_identity(&std::fs::metadata(descriptor).ok()?)?;
            (after == expected).then_some(expected)
        })
        .collect()
}

/// The `.session.lock` of each of `ids` Muse keeps under `sessions`, by its
/// date directories.
fn muse_session_locks(sessions: &Path, ids: &HashSet<&str>) -> Vec<(String, PathBuf)> {
    let mut budget = MUSE_ENTRY_LIMIT;
    let mut found = Vec::new();
    let mut directories = vec![(sessions.to_path_buf(), 0)];
    while let Some((directory, depth)) = directories.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            if budget == 0 {
                return found;
            }
            budget -= 1;
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let path = entry.path();
            if depth < 3 {
                directories.push((path, depth + 1));
            } else if let Some(id) = entry.file_name().to_str()
                && ids.contains(id)
            {
                found.push((id.to_owned(), path.join(".session.lock")));
            }
        }
    }
    found
}

/// The inode index finds candidate owners. The device in the lock table can
/// differ from the device a Btrfs subvolume reports, so descriptors prove
/// the complete identity separately.
#[cfg(any(target_os = "linux", test))]
fn locked_inodes(table: &str) -> HashMap<u64, Vec<u32>> {
    let mut locked = HashMap::<_, Vec<_>>::new();
    for (pid, inode) in table.lines().filter_map(lock_record) {
        // An open file description's lock names no process (-1).
        if pid > 0 {
            locked.entry(inode).or_default().push(pid as u32);
        }
    }
    locked
}

/// An active file lock in the kernel index or a descriptor's fdinfo.
#[cfg(any(target_os = "linux", test))]
fn lock_record(line: &str) -> Option<(i32, u64)> {
    let mut fields = line.split_whitespace();
    fields.next()?;
    if !matches!(fields.next()?, "FLOCK" | "POSIX" | "OFDLCK") {
        // A waiter has `->` where a holder has its lock type.
        return None;
    }
    fields.next()?;
    if !matches!(fields.next()?, "READ" | "WRITE") {
        return None;
    }
    let pid = fields.next()?.parse().ok()?;
    let mut identity = fields.next()?.split(':');
    let (major, minor, inode) = (identity.next()?, identity.next()?, identity.next()?);
    if identity.next().is_some()
        || [major, minor]
            .iter()
            .any(|part| u32::from_str_radix(part, 16).is_err())
    {
        return None;
    }
    Some((pid, inode.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of executables: the offline ACP agent installed as
    /// `name`, keeping its conversations in `state` and answering as
    /// `environment` says.
    fn installed(name: &str, state: &Path, environment: &[(&str, &str)]) -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let bin = tempfile::tempdir().unwrap();
        std::fs::write(state.join(".cagents-fixture-root"), "").unwrap();
        std::fs::create_dir(bin.path().join("scripts")).unwrap();
        std::fs::write(
            bin.path().join("scripts/fixture_home.py"),
            include_str!("../../../scripts/fixture_home.py"),
        )
        .unwrap();
        let agent = bin.path().join("fake-acp-agent.py");
        std::fs::write(
            &agent,
            include_str!("../../../tests/fixtures/fake-acp-agent.py"),
        )
        .unwrap();
        let mut script = format!(
            "#!/bin/sh\nexport HOME='{0}' FAKE_ACP_STATE='{0}'\n",
            state.display()
        );
        for (name, value) in environment {
            script.push_str(&format!("export {name}='{value}'\n"));
        }
        // By the interpreter its own first line names: the agent runs with
        // only `bin` on its search path.
        script.push_str(&format!(
            "exec /usr/bin/python3 '{}' \"$@\"\n",
            agent.display()
        ));
        let program = bin.path().join(name);
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        bin
    }

    fn remember(state: &Path, conversations: serde_json::Value) {
        std::fs::create_dir_all(state).unwrap();
        std::fs::write(state.join("index.json"), conversations.to_string()).unwrap();
    }

    /// Every page the agent offers is read, newest first, and an entry
    /// cagents could not resume is left out.
    #[tokio::test]
    async fn an_agent_lists_every_page_of_its_conversations() {
        let state = tempfile::tempdir().unwrap();
        remember(
            state.path(),
            json!({
                "older": {"cwd": "/work/api", "title": "Older", "updatedAt": "2026-11-17T09:00:00Z"},
                "newest": {"cwd": "/work/web", "title": null, "updatedAt": "2026-11-19T09:00:00Z"},
                "middle": {"cwd": "/work/api", "title": "Middle", "updatedAt": "2026-11-18T09:00:00Z"},
                "nowhere": {"cwd": "relative", "title": "Nowhere", "updatedAt": "2026-11-16T09:00:00Z"},
            }),
        );
        let bin = installed(
            "agy",
            state.path(),
            &[("FAKE_ACP_SHAPE", "agy"), ("FAKE_ACP_LIST_PAGE", "2")],
        );
        let listed = list(
            &Account::system(Provider::Antigravity),
            Some(bin.path().as_os_str()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|conversation| (conversation.id.as_str(), conversation.title.as_deref()))
                .collect::<Vec<_>>(),
            [
                ("newest", None),
                ("middle", Some("Middle")),
                ("older", Some("Older"))
            ]
        );
        assert_eq!(listed[0].directory, Path::new("/work/web"));
    }

    /// An agent may list its newest conversation last, on one page or on a
    /// page after the limit is reached.
    #[tokio::test]
    async fn the_newest_conversations_are_kept_from_a_list_over_the_limit() {
        let state = tempfile::tempdir().unwrap();
        let conversations: serde_json::Map<_, _> = (0..=MAX_CONVERSATIONS)
            .map(|index| {
                let updated = format!(
                    "2026-11-{:02}T{:02}:{:02}:00Z",
                    1 + index / 1440,
                    index / 60 % 24,
                    index % 60
                );
                (
                    format!("c{index}"),
                    json!({"cwd": "/work", "title": null, "updatedAt": updated}),
                )
            })
            .collect();
        remember(state.path(), conversations.into());
        let page = MAX_CONVERSATIONS.to_string();
        for page in ["0", page.as_str()] {
            let bin = installed(
                "agy",
                state.path(),
                &[
                    ("FAKE_ACP_SHAPE", "agy"),
                    ("FAKE_ACP_LIST_ORDER", "oldest"),
                    ("FAKE_ACP_LIST_PAGE", page),
                ],
            );
            let listed = list(
                &Account::system(Provider::Antigravity),
                Some(bin.path().as_os_str()),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(listed.len(), MAX_CONVERSATIONS, "page {page}");
            assert_eq!(listed[0].id, format!("c{MAX_CONVERSATIONS}"), "page {page}");
            assert_eq!(listed.last().unwrap().id, "c1", "page {page}");
        }
    }

    /// Muse is asked through its upstream executable, which serves ACP, and
    /// a refusal says what to do.
    #[tokio::test]
    async fn muse_is_asked_through_its_upstream_executable() {
        let state = tempfile::tempdir().unwrap();
        remember(
            state.path(),
            json!({"01a1f13f": {"cwd": "/work", "title": "cyan-wezen", "updatedAt": "2026-11-19T09:00:00Z"}}),
        );
        // The wrapper Muse installs as `muse` serves no ACP.
        use std::os::unix::fs::PermissionsExt;
        let muse = |environment: &[(&str, &str)]| {
            let bin = installed("muse-upstream", state.path(), environment);
            let wrapper = bin.path().join("muse");
            std::fs::write(&wrapper, "#!/bin/sh\nexit 3\n").unwrap();
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
            bin
        };
        let bin = muse(&[("FAKE_ACP_SHAPE", "muse")]);
        let account = Account::system(Provider::Muse);
        let listed = list(&account, Some(bin.path().as_os_str()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(listed.len(), 1);
        // Nothing says the person chose that name.
        assert_eq!(listed[0].title, None);

        let refusing = muse(&[("FAKE_ACP_SHAPE", "muse"), ("FAKE_ACP_AUTH", "list")]);
        let error = list(&account, Some(refusing.path().as_os_str()))
            .await
            .unwrap_err();
        assert_eq!(error, Unlisted::SignedOut);

        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            list(&account, Some(empty.path().as_os_str())).await,
            Ok(None)
        );
        assert_eq!(
            list(
                &Account::system(Provider::Claude),
                Some(bin.path().as_os_str())
            )
            .await,
            Ok(None)
        );
    }

    /// Muse gives every conversation two random words, which its log tells
    /// from a name the person chose.
    #[test]
    fn muse_conversations_are_called_what_was_asked_or_what_the_person_said() {
        let data = tempfile::tempdir().unwrap();
        let entry = |id: &str, title: &str| Listed {
            id: id.into(),
            directory: "/work".into(),
            title: Some(title.into()),
            updated_at_unix_ms: None,
        };
        let asked = "01a1f13f-6107-4eeb-9f69-bd7ce741ea0d";
        let renamed = "01a1f13f-6107-4eeb-9f69-bd7ce741ea0e";
        let missing = "01a1f13f-6107-4eeb-9f69-bd7ce741ea0f";
        for (id, day) in [(asked, "19"), (renamed, "20")] {
            let folder = data.path().join("sessions/2026/11").join(day).join(id);
            std::fs::create_dir_all(&folder).unwrap();
            let record = |payload_type: &str, payload: serde_json::Value| {
                json!({
                    "record_type": "event",
                    "stream": {"kind": "session", "id": id},
                    "payload_type": payload_type,
                    "payload": payload,
                })
            };
            let log = [
                record(
                    "session.name.changed",
                    json!({"source": "automatic", "new_name": "cyan-wezen"}),
                ),
                record(
                    "runtime.session",
                    json!({"kind": "run", "event": {
                        "kind": "started", "prompt": "Please fix history paging",
                    }}),
                ),
                record(
                    "session.name.changed",
                    json!({"source": "user", "new_name": "Paging"}),
                ),
            ]
            .map(|record| format!("{record}\n"))
            .concat();
            std::fs::write(folder.join("session.jsonl"), log).unwrap();
        }
        let mut listed = [
            entry(asked, "cyan-wezen"),
            entry(renamed, "Paging"),
            entry(missing, "quiet-heron"),
        ];
        title_muse(Some(data.path()), &mut listed);
        assert_eq!(
            listed.map(|entry| entry.title),
            [
                Some("Fix history paging".to_owned()),
                Some("Paging".into()),
                None
            ]
        );
    }

    #[test]
    fn a_listed_conversation_needs_an_id_and_an_absolute_directory() {
        let listed = conversation(&json!({
            "sessionId": "61d4342c-6107-4eeb-9f69-bd7ce741ea0d",
            "cwd": "/work/api",
            "title": "  Filter Environment Variables  ",
            "updatedAt": "2026-11-19T01:11:46Z",
        }))
        .unwrap();
        assert_eq!(listed.directory, Path::new("/work/api"));
        assert_eq!(
            listed.title.as_deref(),
            Some("Filter Environment Variables")
        );
        assert_eq!(listed.updated_at_unix_ms, Some(1_795_050_706_000));
        let untitled = conversation(&json!({"sessionId": "a", "cwd": "/w", "title": " "})).unwrap();
        assert_eq!((untitled.title, untitled.updated_at_unix_ms), (None, None));
        for entry in [
            json!({"cwd": "/w"}),
            json!({"sessionId": "", "cwd": "/w"}),
            json!({"sessionId": "a\nb", "cwd": "/w"}),
            json!({"sessionId": "a", "cwd": "relative"}),
            json!({"sessionId": "a"}),
        ] {
            assert_eq!(conversation(&entry), None, "{entry}");
        }
    }

    #[test]
    fn the_lock_table_names_each_locked_inode() {
        let table = "\
266: FLOCK  ADVISORY  WRITE 2436558 00:1e:598782030 0 EOF
267: POSIX  ADVISORY  READ 12 fd:01:42 1073741826 1073742335
267: -> POSIX  ADVISORY  WRITE 13 fd:01:43 0 EOF
268: OFDLCK ADVISORY WRITE -1 fd:01:44 0 EOF
";
        assert_eq!(
            locked_inodes(table),
            HashMap::from([(598_782_030, vec![2_436_558]), (42, vec![12])])
        );
        assert!(locked_inodes("garbage 1:2 x:y:z\n").is_empty());
    }

    #[cfg(target_os = "linux")]
    fn proc_descriptor(process: &Path, path: &Path, record: Option<&str>) {
        std::fs::create_dir_all(process.join("fd")).unwrap();
        std::fs::create_dir(process.join("fdinfo")).unwrap();
        std::os::unix::fs::symlink(path, process.join("fd/7")).unwrap();
        let info = record.map_or_else(|| "pos: 0\n".into(), |line| format!("lock: {line}\n"));
        std::fs::write(process.join("fdinfo/7"), info).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn self_descriptors_are_found_without_the_index() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("own.lock");
        std::fs::File::create(&path).unwrap();
        let (_, inode) = named_lock(&path).unwrap();
        let proc_root = directory.path().join("proc");
        // Only self resolves here, regardless of the caller's local PID.
        proc_descriptor(
            &proc_root.join("self"),
            &path,
            Some(&format!("1: FLOCK ADVISORY WRITE 7 0:1:{inode} 0 EOF")),
        );
        assert_eq!(
            held_linux(vec![("own".into(), path)], &proc_root, || {
                panic!("a self-held lock does not need the index")
            }),
            HashSet::from(["own".into()]),
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_skipped_lock_row_is_rechecked_without_losing_prior_proofs() {
        let directory = tempfile::tempdir().unwrap();
        let proc_root = directory.path().join("proc");
        let first = directory.path().join("first.lock");
        let second = directory.path().join("second.lock");
        let _first = std::fs::File::create(&first).unwrap();
        let _second = std::fs::File::create(&second).unwrap();
        let (_, first_inode) = named_lock(&first).unwrap();
        let (_, second_inode) = named_lock(&second).unwrap();
        // The index can use our local PID number for a different process.
        let first_pid = std::process::id();
        let second_pid = first_pid + 1;
        let stale_pid = first_pid + 2;
        let first_page = format!(
            "1: FLOCK ADVISORY WRITE {first_pid} 0:1:{first_inode} 0 EOF\n2: POSIX ADVISORY WRITE {stale_pid} 0:1:{second_inode} 0 EOF\n"
        );
        let second_page =
            format!("1: POSIX ADVISORY WRITE {second_pid} 0:1:{second_inode} 0 EOF\n");
        for (pid, path, record) in [
            (first_pid, &first, first_page.lines().next()),
            (second_pid, &second, second_page.lines().next()),
            (stale_pid, &second, None),
        ] {
            proc_descriptor(&proc_root.join(pid.to_string()), path, record);
        }
        let mut snapshots = [first_page, second_page].into_iter();
        let held = held_linux(
            vec![("first".into(), first), ("second".into(), second)],
            &proc_root,
            || Ok(snapshots.next().expect("stop once both files are proven")),
        );
        assert_eq!(held, HashSet::from(["first".into(), "second".into()]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn inspecting_a_posix_lock_leaves_the_provider_description_locked() {
        use std::os::fd::AsRawFd;

        let root = tempfile::tempdir().unwrap();
        let presence = root.path().join("presence");
        std::fs::create_dir(&presence).unwrap();
        let path = presence.join("running.lock");
        let file = std::fs::File::create(&path).unwrap();
        let lock = libc::flock {
            l_type: libc::F_WRLCK as libc::c_short,
            l_whence: libc::SEEK_SET as libc::c_short,
            l_start: 0,
            l_len: 0,
            l_pid: 0,
        };
        // SAFETY: the live descriptor belongs to this fixture; the lock
        // range is initialized and F_SETLK does not wait.
        assert_eq!(
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) },
            0
        );
        assert_eq!(
            held(Provider::Antigravity, root.path(), ["running"]),
            HashSet::from(["running".into()])
        );
        assert_eq!(
            held_linux(
                vec![("running".into(), path.clone())],
                Path::new("/proc"),
                || panic!("a self-held lock does not need the index"),
            ),
            HashSet::from(["running".into()]),
        );
        let (device, inode) = named_lock(&path).unwrap();
        assert!(
            descriptor_locks(
                Path::new("/proc/self"),
                &HashSet::from([(device ^ 1, inode)])
            )
            .is_empty()
        );
        drop(file);
        assert!(held(Provider::Antigravity, root.path(), ["running"]).is_empty());
    }

    /// Only a conversation whose lock a process holds is held; a lock left
    /// behind, a missing one, and an identifier that would leave the
    /// directory are not.
    #[test]
    fn a_conversation_is_held_while_its_lock_is() {
        use std::os::fd::AsRawFd;
        let root = tempfile::tempdir().unwrap();
        let presence = root.path().join("presence");
        std::fs::create_dir_all(&presence).unwrap();
        let held_lock = std::fs::File::create(presence.join("running.lock")).unwrap();
        std::fs::File::create(presence.join("stopped.lock")).unwrap();
        // SAFETY: an advisory lock on a file this test owns.
        assert_eq!(
            unsafe { libc::flock(held_lock.as_raw_fd(), libc::LOCK_EX) },
            0
        );
        let ids = ["running", "stopped", "missing", "../presence/running"];
        assert_eq!(
            held(Provider::Antigravity, root.path(), ids),
            HashSet::from(["running".to_owned()])
        );
        drop(held_lock);
        assert!(held(Provider::Antigravity, root.path(), ids).is_empty());

        let session = root.path().join("sessions/2026/11/18/01a1f13f");
        std::fs::create_dir_all(&session).unwrap();
        let muse_lock = std::fs::File::create(session.join(".session.lock")).unwrap();
        // SAFETY: as above.
        assert_eq!(
            unsafe { libc::flock(muse_lock.as_raw_fd(), libc::LOCK_EX) },
            0
        );
        assert_eq!(
            held(Provider::Muse, root.path(), ["01a1f13f", "01a1f140"]),
            HashSet::from(["01a1f13f".to_owned()])
        );
        assert!(held(Provider::Claude, root.path(), ["01a1f13f"]).is_empty());
    }
}
