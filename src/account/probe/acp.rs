//! Asking an Agent Client Protocol agent how its sign-in stands, and what
//! it offers, by opening a session and asking nothing of it.
//!
//! `initialize` alone succeeds signed out, so only `session/new` tells: it
//! fails with the protocol's `auth_required` error, or answers with the
//! session's models, reasoning levels and modes. Such a session is saved by
//! the agent like any other, so a provider's probe has to keep it out of the
//! reader's conversations; Antigravity's keeps it in a data directory of its
//! own (see [`probe_antigravity`]).
use std::{
    ffi::{CString, OsStr},
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

use serde_json::{Value, json};
use tokio::process::Command;

use super::{CatalogObservation, Identity, Observed, Probed, Session, UsageSnapshot, UsageStatus};
use crate::{
    account::Account,
    chat::{Model, acp_levels},
    fs_safety::{self, Root},
};

/// ACP's `auth_required` error code.
const AUTH_REQUIRED: i64 = -32000;
const METHOD_NOT_FOUND: i64 = -32601;
/// Where Antigravity keeps the probe's sessions: apart from the conversations
/// `agy` lists, beside the sign-in they share. `agy acp --app-data-dir` takes
/// only a path relative to the account's home, `~/.gemini`.
const ANTIGRAVITY_PROBE_DATA: &str = "antigravity-cli/cagents-probe";

/// What a session opened for the probe said.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Opened {
    pub signed_in: bool,
    pub session: Option<String>,
    pub catalog: Option<CatalogObservation>,
    /// Antigravity's name for the plan the sign-in is on.
    pub tier: Option<String>,
    /// The version the agent's `initialize` reply names it by.
    pub version: Option<String>,
}

/// Probes the system Antigravity sign-in.
pub(super) async fn probe_antigravity(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<Probed, String> {
    let home = account
        .resolved_home()
        .filter(|home| home.is_absolute())
        .ok_or("Antigravity's data directory could not be found")?;
    let data = home.join(ANTIGRAVITY_PROBE_DATA);
    let mut command = super::command_with_path(account, program, search_path);
    command
        .args(["acp", "--disable-telemetry", "--app-data-dir"])
        .arg(ANTIGRAVITY_PROBE_DATA);
    let probed = probe_antigravity_in(data, command).await;
    // A probe follows every sign-in, so the sign-in it made is private by
    // the time anyone is told it worked.
    let _ = tokio::task::spawn_blocking(move || keep_sign_in_private(&home)).await;
    probed
}

/// Keeps the sign-in Antigravity holds in `home`, its `~/.gemini`, for the
/// agents cagents starts readable by its owner alone, as Claude Code's and
/// Codex's are, whatever mode `agy` gave it. Only the file's mode changes:
/// it is never read, and a link or a file someone else owns is left alone.
fn keep_sign_in_private(home: &Path) {
    use std::os::unix::fs::MetadataExt;
    let path = super::inputs::antigravity_sign_in(home);
    if std::fs::symlink_metadata(&path)
        .is_ok_and(|metadata| metadata.file_type().is_file() && metadata.mode() & 0o077 != 0)
    {
        // Opened without following a link, its owner checked, then its mode
        // set through that descriptor.
        let _ = crate::secure_file::open_existing_private_file(&path);
    }
}

/// Has the probe's data directory, `data`, read the sign-in the agents
/// cagents starts read. Antigravity looks for its file sign-in only in the
/// data directory it runs with, so without this a probe reports signed out
/// while every conversation is signed in. The sign-in is a link to theirs,
/// `../antigravity-oauth-token`, never a copy: cagents doesn't read or move
/// credentials. Anything else in its place, such as a file `agy` saved over
/// the link when it renewed the sign-in, is replaced by the link again; a
/// directory there is left alone.
fn share_sign_in(data: &Root) -> io::Result<()> {
    let link = OsStr::new(super::inputs::ANTIGRAVITY_SIGN_IN);
    let target = Path::new("..").join(super::inputs::ANTIGRAVITY_SIGN_IN);
    if fs_safety::read_link_beneath(data, Path::new(link)).is_ok_and(|found| found == target) {
        return Ok(());
    }
    let staged = c".cagents-probe-sign-in";
    let staged_name = OsStr::from_bytes(staged.to_bytes());
    if let Err(error) = fs_safety::unlink_within(data, staged_name)
        && !error.is_not_found()
    {
        return Err(io::Error::other(error));
    }
    let target = CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: the descriptor is retained and both C strings are alive. Only
    // one new directory entry is created relative to the open scratch root.
    if unsafe { libc::symlinkat(target.as_ptr(), data.descriptor(), staged.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let published = fs_safety::rename_within(data, staged_name, link).map_err(io::Error::other);
    if published.is_err() {
        let _ = fs_safety::unlink_within(data, staged_name);
    }
    published
}

/// Probes with `command`, an `agy acp` keeping its data in `data`.
///
/// One probe of `data` runs at a time, so none removes another's session
/// while it is open. Whatever the agent saved of a probe's session is
/// removed afterwards, whether the probe finished, failed or was abandoned by
/// its timeout, and again before the next probe, for anything a probe cut
/// short at a moment no cleanup could follow: nothing in `data` is anyone's
/// conversation.
async fn probe_antigravity_in(data: PathBuf, command: Command) -> Result<Probed, String> {
    let opened = open_antigravity_in(data, command).await?;
    Ok(probed("Antigravity", opened.value, opened.observed_at))
}

async fn open_antigravity_in(
    data: PathBuf,
    mut command: Command,
) -> Result<Observed<Opened>, String> {
    // Waited for without blocking a thread, so a probe abandoned by its
    // timeout stops waiting as well, whatever holds the lock.
    let claimed = loop {
        let data = data.clone();
        let attempt = tokio::task::spawn_blocking(move || {
            // The reader's home and Antigravity's own data directory may be
            // links. The cagents-owned scratch child itself must be real.
            let (parent, name) = data
                .parent()
                .zip(data.file_name())
                .ok_or_else(|| io::Error::other("Antigravity's probe directory has no parent"))?;
            std::fs::create_dir_all(parent)?;
            let data = parent.canonicalize()?.join(name);
            crate::secure_file::prepare_private_directory(&data)?;
            let lock =
                crate::instance::owned_lock(&data.join(PROBE_LOCK), libc::LOCK_EX | libc::LOCK_NB)?;
            let root = Root::open_local(&data)?;
            crate::secure_file::prepare_private_directory(&data.join("workspace"))?;
            forget(&root)?;
            share_sign_in(&root)?;
            Ok::<_, io::Error>((root, lock))
        })
        .await
        .map_err(|error| error.to_string())?;
        match attempt {
            Ok(claimed) => break claimed,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(_) => return Err("Antigravity's probe directory could not be prepared".to_owned()),
        }
    };
    let workspace = claimed.0.path().join("workspace");
    command.current_dir(&workspace);
    // Declared before the session, so it is dropped after the session's
    // process group is killed.
    let mut claim = Claim(Some(claimed));
    let mut session = Session::spawn(command).await?;
    let result = open(&mut session, &workspace).await;
    let result = super::after_close(result, session.close()).await;
    if let Some(claimed) = claim.0.take() {
        tokio::task::spawn_blocking(move || {
            let unchanged = same_probe_directory(&claimed.0, &data);
            unchanged.and(release(claimed))
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|_| "Antigravity's probe directory could not be cleaned")?;
    }
    result
}

fn same_probe_directory(root: &Root, path: &Path) -> io::Result<()> {
    let held = root.metadata()?;
    let reached = Root::open_local(path)?.metadata()?;
    if (held.dev(), held.ino()) != (reached.dev(), reached.ino()) {
        return Err(io::Error::other("Antigravity's probe directory changed"));
    }
    Ok(())
}

/// Asks the same executable and file sign-in as the running actor to open a
/// scratch session. Its caller provides an already resolved executable and
/// the actor's effective environment, with no daemon or reader authority.
#[cfg(feature = "host")]
pub(crate) async fn verify_antigravity_sign_in(
    program: &Path,
    environment: &std::collections::BTreeMap<String, String>,
    running_version: &str,
) -> Result<(), String> {
    use crate::agent::antigravity::{FILE_TOKEN_STORAGE, FILE_TOKEN_STORAGE_ON};
    if environment.get(FILE_TOKEN_STORAGE).map(String::as_str) != Some(FILE_TOKEN_STORAGE_ON) {
        return Err("The running Antigravity file sign-in could not be verified".into());
    }
    let home = environment
        .get("HOME")
        .map(Path::new)
        .filter(|home| home.is_absolute())
        .ok_or("Antigravity's sign-in directory could not be verified")?;
    let mut command = Command::new(program);
    command
        .env_clear()
        .envs(environment)
        .args([
            "acp",
            "--disable-telemetry",
            "--app-data-dir",
            ANTIGRAVITY_PROBE_DATA,
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
    let data = home.join(".gemini").join(ANTIGRAVITY_PROBE_DATA);
    let opened = tokio::time::timeout(super::TIMEOUT, open_antigravity_in(data, command))
        .await
        .map_err(|_| "Antigravity did not answer the sign-in check")??
        .value;
    if !opened.signed_in {
        return Err(
            "Antigravity sign-in is still unavailable; finish signing in before resuming".into(),
        );
    }
    if opened.version.as_deref() != Some(running_version) {
        return Err("The sign-in check reached a different Antigravity version".into());
    }
    Ok(())
}

/// The lock a probe of a data directory holds there from before it starts
/// the agent until its session is forgotten.
const PROBE_LOCK: &str = ".cagents-probe.lock";

/// The session stores of a probe's data directory, in which Antigravity
/// names every entry after its session: `conversations/<id>.db`,
/// `brain/<id>/`, `annotations/<id>.pbtxt` and `implicit/<id>.pb`.
const SESSION_STORES: [&str; 4] = ["conversations", "brain", "annotations", "implicit"];

/// Removes what the agent saved of any probe's session from the probe's own
/// data directory: nothing anyone will open again. Only entries named after
/// a session are touched, and a link is removed rather than followed.
fn forget(data: &Root) -> io::Result<()> {
    let mut stores = Vec::with_capacity(SESSION_STORES.len());
    for store in SESSION_STORES {
        match fs_safety::open_directory_beneath(data, Path::new(store)) {
            Ok(directory) => stores.push(directory),
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(io::Error::other(error)),
        }
    }
    for store in stores {
        for name in probe_entries(&store)? {
            let Some(stem) = name
                .to_str()
                .map(|name| name.split('.').next().unwrap_or(name))
            else {
                continue;
            };
            if stem.len() != 36 || uuid::Uuid::parse_str(stem).is_err() {
                continue;
            }
            remove_probe_entry(&store, &name, 64)?;
        }
    }
    Ok(())
}

fn probe_entries(directory: &Root) -> io::Result<Vec<std::ffi::OsString>> {
    fs_safety::directory_entries_beneath(directory, Path::new(""), 4096).map_err(io::Error::other)
}

fn remove_probe_entry(parent: &Root, name: &OsStr, depth: usize) -> io::Result<()> {
    let Ok(directory) = fs_safety::open_directory_beneath(parent, Path::new(name)) else {
        return fs_safety::unlink_within(parent, name).map_err(io::Error::other);
    };
    if depth == 0 {
        return Err(io::Error::other(
            "Antigravity's probe entry is nested too deeply",
        ));
    }
    for entry in probe_entries(&directory)? {
        remove_probe_entry(&directory, &entry, depth - 1)?;
    }
    fs_safety::remove_directory_within(parent, name).map_err(io::Error::other)
}

/// A probe's hold on its data directory: its sessions are forgotten, then
/// the directory is left to the next probe.
type Claimed = (Root, crate::instance::OwnedLock);

fn release((data, lock): Claimed) -> io::Result<()> {
    let result = forget(&data);
    drop(lock);
    result
}

/// Releases a probe's data directory when the probe is dropped before it
/// could: abandoned by its timeout. The removal runs on a blocking thread,
/// since a drop cannot wait for it; without a runtime, the next probe's
/// own sweep removes it.
struct Claim(Option<Claimed>);

impl Drop for Claim {
    fn drop(&mut self) {
        if let Some(claimed) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn_blocking(move || {
                if let Err(error) = release(claimed) {
                    tracing::debug!(%error, "Antigravity probe cleanup did not complete");
                }
            });
        }
    }
}

/// The account as a probe's opened session describes it.
fn probed(label: &str, opened: Opened, observed_at: u64) -> Probed {
    if !opened.signed_in {
        return Probed::state(
            UsageStatus::NeedsLogin,
            &format!(
                "Signed out of {label}. {}",
                crate::agent::antigravity::sign_in_advice(opened.version.as_deref())
            ),
            observed_at,
            None,
        );
    }
    // A working sign-in with no limits to report: the account is there to
    // use, so it is listed, and its chip says it reports no limits. An
    // `Unavailable` system account is one that isn't set up, and isn't shown.
    let mut snapshot = UsageSnapshot::state(
        UsageStatus::Ok,
        format!("{label} does not report usage limits"),
        observed_at,
    );
    snapshot.plan_display_name = opened.tier.clone();
    Probed {
        // A session opened, so the sign-in works, whoever it belongs to.
        identity: Some(Identity {
            email: None,
            organization: None,
            plan: opened.tier,
            disputed_by: None,
        }),
        snapshot,
        plan_metadata: Default::default(),
        catalog: opened.catalog,
    }
}

/// `initialize`, then `session/new` in `cwd`, then `session/close` where the
/// agent offers it.
async fn open(session: &mut Session, cwd: &Path) -> Result<Observed<Opened>, String> {
    let cwd = cwd
        .to_str()
        .ok_or("The probe's directory is not text")?
        .to_owned();
    session
        .send(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": 1,
            "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
            "clientInfo": {"name": "cagents", "title": "cagents", "version": env!("CARGO_PKG_VERSION")},
        }}))
        .await?;
    let initialized = response(session, 1).await?;
    let (capabilities, version) = match initialized.value {
        Ok(result) => (
            result["agentCapabilities"].clone(),
            result["agentInfo"]["version"]
                .as_str()
                .filter(|version| version.len() <= 64)
                .map(str::to_owned),
        ),
        Err(error) if error["code"].as_i64() == Some(AUTH_REQUIRED) => {
            return Ok(Observed {
                value: Opened::default(),
                observed_at: initialized.observed_at,
            });
        }
        Err(_) => return Err("The agent refused to start".into()),
    };
    session
        .send(
            &json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {
                "cwd": cwd, "mcpServers": [],
            }}),
        )
        .await?;
    let created = response(session, 2).await?;
    let opened = match created.value {
        Ok(result) => opened(&result, created.observed_at)?,
        Err(error) if error["code"].as_i64() == Some(AUTH_REQUIRED) => Opened::default(),
        Err(_) => return Err("The agent could not open a session".into()),
    };
    let opened = Opened { version, ..opened };
    if let Some(id) = &opened.session
        && capabilities["sessionCapabilities"]["close"].is_object()
    {
        session
            .send(
                &json!({"jsonrpc": "2.0", "id": 3, "method": "session/close", "params": {
                    "sessionId": id,
                }}),
            )
            .await?;
        let _ = response(session, 3).await;
    }
    Ok(Observed {
        value: opened,
        observed_at: created.observed_at,
    })
}

/// The reply to request `id`, refusing any request of the agent's own,
/// which a probe offers nothing for, and passing over its notifications.
async fn response(
    session: &mut Session,
    id: u64,
) -> Result<Observed<Result<Value, Value>>, String> {
    loop {
        let frame = session.next().await?;
        if frame.get("method").is_some() {
            if let Some(request) = frame.get("id") {
                session
                    .send(&json!({"jsonrpc": "2.0", "id": request, "error": {
                        "code": METHOD_NOT_FOUND, "message": "cagents is only probing",
                    }}))
                    .await?;
            }
            continue;
        }
        if frame["id"].as_u64() != Some(id) {
            continue;
        }
        let observed_at = super::now_ms();
        let value = match frame.get("error") {
            Some(error) => Err(error.clone()),
            None => Ok(frame["result"].clone()),
        };
        return Ok(Observed { value, observed_at });
    }
}

/// What a `session/new` reply offers: its config options' models, each with
/// its own reasoning levels, and the defaults it opened with.
fn opened(result: &Value, observed_at: u64) -> Result<Opened, String> {
    let session = result["sessionId"]
        .as_str()
        .filter(|id| !id.trim().is_empty() && crate::chat::valid_acp_session_id(id))
        .ok_or("The agent did not confirm a session for the sign-in check")?;
    let options = result["configOptions"].as_array();
    let select = |category: &str| {
        options
            .into_iter()
            .flatten()
            .find(|option| option["category"] == category && option["type"] == "select")
    };
    let values = |option: &Value| -> Vec<(String, String)> {
        option["options"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|entry| match entry["options"].as_array() {
                Some(grouped) => grouped.iter().collect::<Vec<_>>(),
                None => vec![entry],
            })
            .filter_map(|choice| {
                let value = choice["value"].as_str()?;
                Some((
                    value.to_owned(),
                    choice["name"].as_str().unwrap_or(value).to_owned(),
                ))
            })
            .take(256)
            .collect()
    };
    let reasoning = select("thought_level");
    let levels: Vec<String> = reasoning
        .map(|option| values(option).into_iter().map(|(value, _)| value).collect())
        .unwrap_or_default();
    // agy's combined identifiers, which name every model's own levels.
    let combined: Vec<String> = result["models"]["availableModels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| model["modelId"].as_str().map(str::to_owned))
        .take(256)
        .collect();
    let catalog = select("model").and_then(|option| {
        let current = option["currentValue"].as_str().unwrap_or_default();
        let offered = values(option);
        let named = acp_levels::names_levels(&combined, &levels, |model| {
            offered.iter().any(|(id, _)| id == model)
        });
        // As a conversation reads them: where the combined identifiers do
        // not name a model's levels, only the current model's are known.
        let models = offered
            .into_iter()
            .map(|(id, label)| Model {
                reasoning: if named {
                    acp_levels::joined(&id, &levels, &combined)
                } else if id == current {
                    levels.clone()
                } else {
                    Vec::new()
                },
                id,
                label,
            })
            .collect::<Vec<_>>();
        let mut catalog = super::observed_catalog(models, observed_at)?;
        catalog.catalog.default_model = option["currentValue"].as_str().map(str::to_owned);
        catalog.reasoning_observed_at = Some(
            catalog
                .models
                .iter()
                .filter(|model| named || model.id == current)
                .map(|model| (model.id.clone(), catalog.observed_at))
                .collect::<std::collections::BTreeMap<_, _>>()
                .into(),
        );
        // A model runs at a level only if it offers one.
        if let (Some(model), Some(level)) = (
            catalog.default_model.clone(),
            reasoning.and_then(|option| option["currentValue"].as_str()),
        ) && catalog.models.iter().any(|offered| {
            offered.id == model && offered.reasoning.iter().any(|known| known == level)
        }) {
            catalog
                .catalog
                .reasoning_defaults
                .insert(model, level.to_owned());
        }
        Some(catalog)
    });
    Ok(Opened {
        signed_in: true,
        session: Some(session.to_owned()),
        catalog,
        tier: result["_meta"]["antigravity"]["tier"]["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
        version: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_lists_its_models_levels_defaults_and_tier() {
        let opened = opened(
            &json!({
                "sessionId": "5eb802bd-a4cd-45e4-95df-8a58b97d9c8c",
                "configOptions": [
                    {"id": "model", "category": "model", "type": "select", "currentValue": "gemini-4-neon",
                     "options": [{"value": "gemini-4-neon", "name": "Gemini 4 Neon"},
                                 {"value": "gemini-3.8-flash", "name": "Gemini 3.8 Flash"}]},
                    {"id": "thought_level", "category": "thought_level", "type": "select", "currentValue": "high",
                     "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]},
                    {"id": "mode", "category": "mode", "type": "select", "currentValue": "default",
                     "options": [{"value": "default", "name": "Default"}]}],
                "models": {"currentModelId": "gemini-4-neon-high", "availableModels": [
                    {"modelId": "gemini-4-neon-low"}, {"modelId": "gemini-4-neon-high"},
                    {"modelId": "gemini-3.8-flash-low"}, {"modelId": "gpt-oss-120b-medium"}]},
                "_meta": {"antigravity": {"tier": {"name": "Google AI Pro", "id": "g1-pro-tier"}}},
            }),
            42,
        )
        .unwrap();
        assert!(opened.signed_in);
        assert_eq!(
            opened.session.as_deref(),
            Some("5eb802bd-a4cd-45e4-95df-8a58b97d9c8c")
        );
        assert_eq!(opened.tier.as_deref(), Some("Google AI Pro"));
        let catalog = opened.catalog.unwrap();
        assert_eq!(
            catalog
                .models
                .iter()
                .map(|model| (model.id.as_str(), model.label.as_str()))
                .collect::<Vec<_>>(),
            [
                ("gemini-4-neon", "Gemini 4 Neon"),
                ("gemini-3.8-flash", "Gemini 3.8 Flash")
            ]
        );
        // Each model has its own levels, not the current model's.
        assert_eq!(catalog.models[0].reasoning, ["low", "high"]);
        assert_eq!(catalog.models[1].reasoning, ["low"]);
        assert_eq!(catalog.default_model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(catalog.default_effort(None), Some("high"));
        assert_eq!(
            *catalog.reasoning_observed_at.unwrap(),
            std::collections::BTreeMap::from([
                ("gemini-3.8-flash".into(), 42),
                ("gemini-4-neon".into(), 42),
            ])
        );
    }

    #[test]
    fn antigravity_s_file_sign_in_is_kept_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        // No sign-in yet: nothing to do, and nothing made.
        keep_sign_in_private(home.path());
        let path = super::super::inputs::antigravity_sign_in(home.path());
        assert!(!path.exists());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        keep_sign_in_private(home.path());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
        // A link in its place is not followed.
        let target = home.path().join("elsewhere");
        std::fs::write(&target, b"").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        keep_sign_in_private(home.path());
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
    }

    #[test]
    fn the_probe_reads_the_sign_in_its_agents_read() {
        let home = tempfile::tempdir().unwrap();
        let data = home.path().join(ANTIGRAVITY_PROBE_DATA);
        std::fs::create_dir_all(&data).unwrap();
        let root = Root::open_local(&data).unwrap();
        let sign_in = super::super::inputs::antigravity_sign_in(home.path());
        let shared = data.join(super::super::inputs::ANTIGRAVITY_SIGN_IN);
        let reads = |expected: &[u8]| {
            assert!(std::fs::symlink_metadata(&shared).unwrap().is_symlink());
            assert_eq!(std::fs::read(&shared).unwrap(), expected);
        };
        // Before any sign-in, it is linked to where one will be.
        share_sign_in(&root).unwrap();
        assert!(!shared.exists());
        std::fs::write(&sign_in, b"first").unwrap();
        reads(b"first");
        // A sign-in renewed later is the one it reads.
        std::fs::write(&sign_in, b"renewed").unwrap();
        share_sign_in(&root).unwrap();
        reads(b"renewed");
        // One the agent saved over the link is replaced by the link again,
        // and the agents' own sign-in is left as it was.
        std::fs::remove_file(&shared).unwrap();
        std::fs::write(&shared, b"saved by the probe").unwrap();
        share_sign_in(&root).unwrap();
        reads(b"renewed");
        // So is a link that leads elsewhere.
        std::fs::remove_file(&shared).unwrap();
        std::os::unix::fs::symlink(home.path().join("elsewhere"), &shared).unwrap();
        share_sign_in(&root).unwrap();
        reads(b"renewed");
        // A directory in its place is not anyone's sign-in to remove.
        std::fs::remove_file(&shared).unwrap();
        std::fs::create_dir(&shared).unwrap();
        assert!(share_sign_in(&root).is_err());
        assert!(shared.is_dir());
    }

    #[test]
    fn a_session_reply_without_an_id_cannot_prove_sign_in() {
        for result in [
            Value::Null,
            json!({}),
            json!({"sessionId": " "}),
            json!({"sessionId": "\n"}),
            json!({"sessionId": "x".repeat(257)}),
        ] {
            assert!(opened(&result, 0).is_err());
        }
    }

    #[test]
    fn a_signed_out_agent_asks_for_sign_in_and_a_signed_in_one_reports_its_plan() {
        let signed_out = probed("Antigravity", Opened::default(), 7);
        assert_eq!(signed_out.snapshot.status, UsageStatus::NeedsLogin);
        assert!(signed_out.identity.is_none());
        // The sign-in it asks for is the one its agents read, apart from
        // the desktop keyring, unless the agent is too old to keep it so.
        let detail = signed_out.snapshot.detail.unwrap();
        assert!(
            detail.starts_with("Signed out of Antigravity. "),
            "{detail}"
        );
        assert!(detail.contains("not the desktop keyring"), "{detail}");
        let outdated = probed(
            "Antigravity",
            Opened {
                version: Some("1.5.15".into()),
                ..Opened::default()
            },
            7,
        );
        let detail = outdated.snapshot.detail.unwrap();
        assert!(detail.contains("agy update"), "{detail}");
        let signed_in = probed(
            "Antigravity",
            Opened {
                signed_in: true,
                tier: Some("Google AI Pro".into()),
                ..Opened::default()
            },
            7,
        );
        assert_eq!(signed_in.snapshot.status, UsageStatus::Ok);
        assert!(signed_in.snapshot.windows.is_empty());
        assert_eq!(
            signed_in.snapshot.plan_display_name.as_deref(),
            Some("Google AI Pro")
        );
        assert!(super::super::confirms_login(
            signed_in.identity.as_ref(),
            signed_in.snapshot.status
        ));
    }

    #[test]
    fn only_the_probe_s_session_files_are_forgotten() {
        let data = tempfile::tempdir().unwrap();
        let id = "5eb802bd-a4cd-45e4-95df-8a58b97d9c8c";
        let at = |path: &str| data.path().join(path);
        for directory in ["conversations", "annotations", "implicit", "workspace"] {
            std::fs::create_dir_all(at(directory)).unwrap();
        }
        std::fs::create_dir_all(at(&format!("brain/{id}/nested"))).unwrap();
        for file in [
            format!("conversations/{id}.db"),
            format!("conversations/{id}.db-wal"),
            format!("annotations/{id}.pbtxt"),
            format!("implicit/{id}.pb"),
            "conversations/other.db".into(),
            "workspace/note".into(),
            "settings.json".into(),
        ] {
            std::fs::write(at(&file), b"").unwrap();
        }
        // A link named like a session is removed, not followed.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("kept"), b"").unwrap();
        std::os::unix::fs::symlink(
            outside.path(),
            at("brain/0ab4e7b5-91eb-4a02-981a-0190827ccaa1"),
        )
        .unwrap();
        forget(&Root::open_local(data.path()).unwrap()).unwrap();
        let left = |directory: &str| {
            let mut names = std::fs::read_dir(at(directory))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        assert_eq!(left("conversations"), ["other.db"]);
        assert!(left("brain").is_empty());
        assert!(left("annotations").is_empty());
        assert!(left("implicit").is_empty());
        assert_eq!(left("workspace"), ["note"]);
        assert!(at("settings.json").exists());
        assert!(outside.path().join("kept").exists());
    }

    /// The fake ACP agent, as `agy`, with its own home and state.
    struct Agent {
        directory: tempfile::TempDir,
        program: PathBuf,
    }

    impl Agent {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            std::fs::write(root.join(".cagents-fixture-root"), "").unwrap();
            std::fs::create_dir(root.join("scripts")).unwrap();
            std::fs::write(
                root.join("scripts/fixture_home.py"),
                include_str!("../../../scripts/fixture_home.py"),
            )
            .unwrap();
            let program = directory.path().join("agy");
            std::fs::write(
                &program,
                include_str!("../../../tests/fixtures/fake-acp-agent.py"),
            )
            .unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::create_dir_all(directory.path().join("state")).unwrap();
            Self { directory, program }
        }

        fn data(&self) -> PathBuf {
            self.directory
                .path()
                .join(".gemini")
                .join(ANTIGRAVITY_PROBE_DATA)
        }

        fn mark(&self, name: &str) {
            std::fs::write(self.directory.path().join("state").join(name), b"").unwrap();
        }

        fn command(&self) -> Command {
            let mut command = Command::new(&self.program);
            command
                .args(["acp", "--disable-telemetry", "--app-data-dir"])
                .arg(ANTIGRAVITY_PROBE_DATA)
                .env("HOME", self.directory.path())
                .env("FAKE_ACP_SHAPE", "agy")
                .env("FAKE_ACP_STATE", self.directory.path().join("state"))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .process_group(0);
            command
        }

        /// The session files left in the probe's data directory.
        fn sessions(&self) -> Vec<PathBuf> {
            SESSION_STORES
                .iter()
                .filter_map(|store| std::fs::read_dir(self.data().join(store)).ok())
                .flatten()
                .map(|entry| entry.unwrap().path())
                .collect()
        }
    }

    #[tokio::test]
    async fn a_probe_refuses_links_to_existing_conversation_stores() {
        for link_at_root in [true, false] {
            let agent = Agent::new();
            let data = agent.data();
            let live = data.parent().unwrap();
            let conversations = live.join("conversations");
            std::fs::create_dir_all(&conversations).unwrap();
            let saved = conversations.join("ce4a61b6-2644-41e6-8061-de0593f49d89.db");
            std::fs::write(&saved, b"existing conversation").unwrap();
            if link_at_root {
                std::os::unix::fs::symlink(live, &data).unwrap();
            } else {
                std::fs::create_dir(&data).unwrap();
                std::os::unix::fs::symlink(&conversations, data.join("conversations")).unwrap();
            }
            assert!(probe_antigravity_in(data, agent.command()).await.is_err());
            assert_eq!(std::fs::read(&saved).unwrap(), b"existing conversation");
        }
    }

    #[tokio::test]
    async fn a_probe_accepts_an_antigravity_home_with_a_linked_parent() {
        let agent = Agent::new();
        let data = agent.data();
        let parent = data.parent().unwrap();
        let target = agent.directory.path().join("antigravity-storage");
        std::fs::create_dir_all(parent.parent().unwrap()).unwrap();
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, parent).unwrap();
        assert_eq!(
            probe_antigravity_in(data, agent.command())
                .await
                .unwrap()
                .snapshot
                .status,
            UsageStatus::Ok
        );
        assert!(agent.sessions().is_empty());
    }

    #[tokio::test]
    async fn a_probe_reads_each_model_s_levels_and_leaves_no_session_behind() {
        let agent = Agent::new();
        // What an earlier probe, cut short, left.
        let stale = agent
            .data()
            .join("conversations/16a9c3a8-8d41-4d2e-9a1c-8b8e2b0f7c11.db");
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        std::fs::write(&stale, b"").unwrap();
        let stale_brain = agent
            .data()
            .join("brain/16a9c3a8-8d41-4d2e-9a1c-8b8e2b0f7c11");
        std::fs::create_dir_all(&stale_brain).unwrap();
        let live_file = agent.directory.path().join("keep");
        std::fs::write(&live_file, b"existing conversation").unwrap();
        std::os::unix::fs::symlink(&live_file, stale_brain.join("reference")).unwrap();
        let probed = probe_antigravity_in(agent.data(), agent.command())
            .await
            .unwrap();
        assert_eq!(probed.snapshot.status, UsageStatus::Ok);
        assert_eq!(
            probed.snapshot.plan_display_name.as_deref(),
            Some("Google AI Pro")
        );
        // Each model with its own levels, as the fixture's agy offers them.
        let catalog = probed.catalog.unwrap();
        let levels = catalog
            .models
            .iter()
            .map(|model| (model.id.as_str(), model.reasoning.join(" ")))
            .collect::<Vec<_>>();
        assert_eq!(
            levels,
            [
                ("gemini-3.8-flash", "low medium high".to_owned()),
                ("gemini-4-neon", "low medium high xhigh".to_owned()),
                ("gemini-pro-orchestrator-neon", String::new()),
                ("gpt-oss-120b-medium", String::new()),
            ]
        );
        assert_eq!(agent.sessions(), Vec::<PathBuf>::new());
        assert_eq!(std::fs::read(live_file).unwrap(), b"existing conversation");

        agent.mark("signed-out");
        let signed_out = probe_antigravity_in(agent.data(), agent.command())
            .await
            .unwrap();
        assert_eq!(signed_out.snapshot.status, UsageStatus::NeedsLogin);
    }

    #[tokio::test]
    async fn a_probe_abandoned_by_its_timeout_leaves_no_session_behind() {
        let agent = Agent::new();
        agent.mark("hang-probe");
        let mut probe = Box::pin(probe_antigravity_in(agent.data(), agent.command()));
        // Abandon it once the agent has saved all four entries of the
        // session it will not answer for.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while agent.sessions().len() < SESSION_STORES.len() {
            assert!(
                std::time::Instant::now() < deadline,
                "the agent saved no session"
            );
            tokio::select! {
                result = &mut probe => panic!("the hung probe answered: {:?}", result.err()),
                () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
        }
        drop(probe);
        // The removal runs on a blocking thread once the probe is dropped.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !agent.sessions().is_empty() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(agent.sessions(), Vec::<PathBuf>::new());
    }

    /// A second probe, such as a sign-in's check beside the account's own,
    /// waits for the first rather than sweeping away its open session.
    #[tokio::test]
    async fn a_probe_waits_for_another_rather_than_removing_its_session() {
        let agent = Agent::new();
        agent.mark("hang-probe");
        let mut first = Box::pin(probe_antigravity_in(agent.data(), agent.command()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while agent.sessions().len() < SESSION_STORES.len() {
            assert!(
                std::time::Instant::now() < deadline,
                "the agent saved no session"
            );
            tokio::select! {
                result = &mut first => panic!("the hung probe answered: {:?}", result.err()),
                () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
        }
        let mut second = tokio::spawn(probe_antigravity_in(agent.data(), agent.command()));
        tokio::select! {
            _ = &mut second => panic!("the second probe did not wait"),
            () = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
        }
        assert_eq!(agent.sessions().len(), SESSION_STORES.len());
        // The first gives up; the second then runs, and leaves nothing.
        std::fs::remove_file(agent.directory.path().join("state/hang-probe")).unwrap();
        drop(first);
        let probed = tokio::time::timeout(std::time::Duration::from_secs(10), second)
            .await
            .expect("the second probe finished")
            .unwrap()
            .unwrap();
        assert_eq!(probed.snapshot.status, UsageStatus::Ok);
        assert_eq!(agent.sessions(), Vec::<PathBuf>::new());
    }
}
