//! Reading which models an account can choose from.
//!
//! What an account is offered, and which model is its default, changes when
//! its CLI is replaced or its provider decides so, not as the account is
//! used. So this read has its own freshness and asks nothing about usage: a
//! provider that will not report figures just now still lists its models,
//! and choosing a model spends none of the account's usage requests.

use super::*;
use crate::digest::sha256_hex;

/// How long to wait before looking again for a reader holding the account.
const BUSY_POLL: Duration = Duration::from_millis(250);

/// The models `account` can choose from: the list its installed CLI gave
/// recently, else the one it gives now, which is cached for every window.
pub async fn read_models(
    account: Account,
    cache: Option<Cache>,
) -> Result<CatalogObservation, String> {
    let search_path = search_path().await;
    tokio::time::timeout(TIMEOUT, read(&account, cache, search_path))
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "{} did not list its models in time",
                cli_name(account.provider)
            ))
        })
}

pub(super) enum Setup {
    Listed(CatalogObservation),
    /// Another reader is asking the account for the same list.
    Busy,
    Read(Read),
}

pub(super) struct Read {
    program: PathBuf,
    key: Option<String>,
    /// The CLI about to run, identified before it does, so that replacing
    /// it meanwhile makes the next read ask again.
    ran: Option<String>,
    _lock: Option<crate::instance::OwnedLock>,
}

pub(super) fn prepare(
    account: &Account,
    cache: Option<&Cache>,
    now: u64,
    search_path: Option<&OsStr>,
) -> Result<Setup, String> {
    let name = cli_name(account.provider);
    let program = find_executable(account.provider.executable(), search_path)
        .ok_or_else(|| format!("{name} is not installed"))?;
    if !account.models_home().is_some_and(|home| home.is_dir()) {
        return Err(format!("{name} has not been set up"));
    }
    let ran = program_fingerprint(&program);
    let key = account.models_key();
    let mut lock = None;
    if let Some(cache) = cache {
        let current = || cache.current_models(key.as_deref()?, ran.as_deref()?, now, STALE_AFTER);
        if let Some(catalog) = current() {
            return Ok(Setup::Listed(catalog));
        }
        // Without a lock directory the read still runs; it only loses the
        // guarantee that another window is not running the same one.
        let name = format!("models-{}", sha256_hex(key.as_deref().unwrap_or_default()));
        lock = match cache.try_probe_lock(&name) {
            Ok(None) => return Ok(Setup::Busy),
            Ok(lock) => lock,
            Err(_) => None,
        };
        // A usage probe under way brings the list too. One due later is not
        // kept waiting: this read leaves the account's own lock free.
        if matches!(
            cache.try_account_probe_lock(account, key.as_deref()),
            Ok(None)
        ) {
            return Ok(Setup::Busy);
        }
        // Whoever read it last may have cached the list since.
        if let Some(catalog) = current() {
            return Ok(Setup::Listed(catalog));
        }
    }
    Ok(Setup::Read(Read {
        program,
        key,
        ran,
        _lock: lock,
    }))
}

async fn read(
    account: &Account,
    cache: Option<Cache>,
    search_path: Option<OsString>,
) -> Result<CatalogObservation, String> {
    let read = loop {
        let setup = {
            let (account, cache) = (account.clone(), cache.clone());
            let search_path = search_path.clone();
            tokio::task::spawn_blocking(move || {
                prepare(&account, cache.as_ref(), now_ms(), search_path.as_deref())
            })
            .await
            .map_err(|_| "The model list could not be read".to_owned())??
        };
        match setup {
            Setup::Listed(catalog) => return Ok(catalog),
            Setup::Busy => tokio::time::sleep(BUSY_POLL).await,
            Setup::Read(read) => break read,
        }
    };
    let catalog = list(account, &read.program, search_path.as_deref())
        .await?
        .ok_or_else(|| format!("{} did not list its models", cli_name(account.provider)))?;
    let provider = account.provider;
    tokio::task::spawn_blocking(move || {
        if let (Some(cache), Some(key)) = (cache, &read.key) {
            let stored =
                cache.store_account_catalog(key, provider, read.ran.as_deref(), catalog.clone());
            if let Err(error) = stored {
                tracing::debug!(%error, "account model list not cached");
            }
        }
        // Released only now, so a reader waiting for it finds the list.
        drop(read);
        catalog
    })
    .await
    .map_err(|_| "The model list could not be read".to_owned())
}

async fn list(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<Option<CatalogObservation>, String> {
    match account.provider {
        Provider::Claude => claude(account, program, search_path).await,
        Provider::Codex => {
            let mut session = Session::spawn_codex(account, program, search_path).await?;
            let listed = codex(&mut session).await;
            after_close(listed, session.close()).await
        }
        Provider::Antigravity => acp::list_antigravity(account, program, search_path).await,
        Provider::Muse => muse::installed_catalog().await,
        Provider::OpenCode | Provider::Vibe => {
            acp_account::list(account, program, search_path).await
        }
        Provider::Omp => omp(account, program, search_path).await,
    }
}

/// The models Claude Code lists as it starts, before any request to the
/// account.
pub(super) async fn claude(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<Option<CatalogObservation>, String> {
    let mut session = Session::spawn(claude_usage_command(account, program, search_path)).await?;
    let initialized = claude_initialize(&mut session).await;
    let (_, catalog) = after_close(initialized, session.close()).await?;
    Ok(catalog)
}

async fn codex(session: &mut Session) -> Result<Option<CatalogObservation>, String> {
    codex_initialize(session).await?;
    codex_request_models(session).await?;
    let mut answers = CodexAnswers::default();
    while answers.models.is_none() {
        answers.take(session.next().await?, now_ms);
    }
    // The configuration only says which is the default.
    let _ = tokio::time::timeout(MODELS_GRACE, async {
        while answers.config.is_none() {
            answers.take(session.next().await?, now_ms);
        }
        Ok::<(), String>(())
    })
    .await;
    Ok(answers
        .models
        .as_ref()
        .and_then(|models| codex_catalog(models, answers.config.as_ref())))
}

/// The models Omp offers through every provider it is signed in to, which it
/// lists without a session or a turn.
pub(super) async fn omp(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<Option<CatalogObservation>, String> {
    let mut command = command_with_path(account, program, search_path);
    // Extensions stay on: one can add a provider of its own.
    command.args([
        "--mode",
        "rpc",
        "--no-session",
        "--no-title",
        "--no-lsp",
        "--no-tools",
        "--no-skills",
        "--no-rules",
    ]);
    let mut session = Session::spawn(command).await?;
    let listed = omp_models(&mut session).await;
    after_close(listed, session.close()).await
}

async fn omp_models(session: &mut Session) -> Result<Option<CatalogObservation>, String> {
    use crate::chat::omp_rpc;

    let mut chunks = omp_rpc::chunks::Reader::default();
    let mut default_model = None;
    loop {
        let frame = session.next().await?;
        let omp_rpc::chunks::Read::Frame(frame) = chunks.read(frame, |_| None)? else {
            continue;
        };
        if frame["type"] == "ready" {
            session
                .send(&json!({
                    "id": "protocol",
                    "type": "negotiate_protocol",
                    "protocolVersion": omp_rpc::PROTOCOL_VERSION,
                }))
                .await?;
            continue;
        }
        if frame["type"] != "response" {
            continue;
        }
        let answered = frame["success"] == true;
        match frame["command"].as_str() {
            Some("negotiate_protocol") => {
                // An Omp too old for it can still have a list short enough
                // to send whole. The state answers first, naming the model
                // a new session starts on.
                for request in ["get_state", "get_available_models"] {
                    session
                        .send(&json!({"id": request, "type": request}))
                        .await?;
                }
            }
            Some("get_state") if answered => {
                default_model = omp_rpc::model_id(&frame["data"]["model"]);
            }
            Some("get_available_models") => {
                if !answered {
                    return Err("Omp refused to list its models".into());
                }
                let mut listed = observed_catalog(omp_rpc::models(&frame["data"]), now_ms());
                if let Some(listed) = &mut listed {
                    listed.catalog.default_model = default_model;
                }
                return Ok(listed);
            }
            _ => {}
        }
    }
}
