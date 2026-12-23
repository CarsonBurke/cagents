//! Conversation lifecycle evidence sent by a provider hook in a managed account.
use super::{
    AgentProcessIdentity, SessionIdentity, claude_process_record, exact_id,
    read_claude_process_record,
};
use crate::{account::home::Homes, agent::Provider, model::LaunchRecipe};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::{fs::MetadataExt, net::UnixDatagram},
    path::{Path, PathBuf},
    time::SystemTime,
};
use uuid::Uuid;

pub const SOCKET_ENV: &str = "CAGENTS_CONVERSATION_SOCKET";
pub const TOKEN_ENV: &str = "CAGENTS_CONVERSATION_TOKEN";
pub const REPORTER_ENV: &str = "CAGENTS_CONVERSATION_REPORTER";
const HOOK_ARG: &str = "--terminal-conversation-report";
pub const MAX_REPORT_BYTES: usize = 8192;
const MAX_CONFIG_BYTES: u64 = 8 * 1024 * 1024;
const EVENTS: [&str; 2] = ["SessionStart", "SessionEnd"];

pub use crate::agent::claude::{PLUGIN_DIRS_ENV, REPORT_PLUGIN_ENV};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Report {
    token: Uuid,
    pid: i32,
    start: u64,
    provider: Provider,
    account: PathBuf,
    sent_at: SystemTime,
    receipt_session: Option<String>,
    hook: Hook,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
struct Hook {
    hook_event_name: String,
    source: Option<String>,
    reason: Option<String>,
    agent_id: Option<String>,
    session_id: String,
    transcript_path: Option<PathBuf>,
}

impl Hook {
    fn valid(&self) -> bool {
        self.agent_id.is_none()
            && exact_id(&self.session_id)
            && match self.hook_event_name.as_str() {
                "SessionStart" => matches!(
                    self.source.as_deref(),
                    Some("startup" | "resume" | "clear" | "compact" | "fork")
                ),
                "SessionEnd" => matches!(self.reason.as_deref(), Some("clear" | "resume")),
                _ => false,
            }
    }
}

/// Presence carries authority even if the new conversation has no saved data yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedSession {
    pub id: String,
    pub saved: bool,
}

impl Report {
    pub fn decode(bytes: &[u8], token: Uuid) -> Option<Self> {
        let report: Self = serde_json::from_slice(bytes).ok()?;
        (report.token == token
            && report.pid > 1
            && configuration(report.provider).is_some()
            && report.hook.valid())
        .then_some(report)
    }

    pub fn process(&self) -> AgentProcessIdentity {
        AgentProcessIdentity {
            pid: self.pid,
            start: self.start,
        }
    }

    /// A late end notification belongs only to the conversation it ended.
    pub fn supersedes(&self, previous: &Self) -> bool {
        (self.account != previous.account
            || self.hook != previous.hook
            || self.receipt_session != previous.receipt_session)
            && (self.hook.hook_event_name != "SessionEnd"
                || self.hook.session_id == previous.hook.session_id)
    }

    pub(super) fn session(
        &self,
        homes: &Homes,
        process: AgentProcessIdentity,
        provider: Provider,
        launch: &LaunchRecipe,
    ) -> Option<ReportedSession> {
        let root = provider.session_root(launch)?;
        if self.process() != process
            || self.provider != provider
            || managed_root(homes, provider, &root).as_ref() != Some(&self.account)
        {
            return None;
        }
        let id = &self.hook.session_id;
        let directory = self.account.join(provider.session_directory());
        let ended = self.hook.hook_event_name == "SessionEnd";
        // Claude can run fork hooks for an in-place branch or a background copy.
        let forked = self.hook.source.as_deref() == Some("fork");
        let mut session = ReportedSession {
            id: id.clone(),
            saved: !ended
                && !forked
                && self.hook.transcript_path.as_ref().is_some_and(|path| {
                    path.is_absolute()
                        && path.canonicalize().is_ok_and(|path| {
                            path.starts_with(&directory)
                                && provider.session_file_id(&path).as_ref() == Some(id)
                                && path.is_file()
                        })
                }),
        };
        let receipt = claude_process_record(&self.account, process.pid);
        let receipt_changed = ended
            || forked
            || !session.saved
            || fs::metadata(receipt)
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| modified > self.sent_at);
        if receipt_changed
            && let Some(record) =
                read_claude_process_record(&self.account, process.pid, process.start)
        {
            let matches_report = record.id.as_ref() == Some(id);
            // Status and title changes can rewrite the old ID. Only a change
            // from the identity at hook time can identify a later switch.
            let advanced = record.id.is_some()
                && record.id != self.receipt_session
                && (self.receipt_session.is_some() || ended);
            if !record.interactive || !matches_report {
                // A return to the baseline can be a real switch with a missed
                // hook. If we cannot prove which source is current, neither
                // one can authorize recovery.
                session.saved = false;
            }
            if (advanced || (matches_report && !forked))
                && !(ended && matches_report)
                && let SessionIdentity::Exact(id) = record.identity(&self.account, launch)
            {
                return Some(ReportedSession { id, saved: true });
            }
        }
        Some(session)
    }
}

fn managed_root(homes: &Homes, provider: Provider, root: &Path) -> Option<PathBuf> {
    let (owner, _) = homes.managed_identity(root)?;
    if owner != provider {
        return None;
    }
    crate::secure_file::reject_symlink_components(root).ok()?;
    crate::secure_file::validate_owned_directory(root).ok()?;
    let canonical = root.canonicalize().ok()?;
    (canonical == crate::secure_file::sealed_system_path(root).as_ref()).then_some(canonical)
}

fn configuration(provider: Provider) -> Option<&'static str> {
    match provider {
        Provider::Claude => Some("settings.json"),
        _ => None,
    }
}

/// Prepare the terminal's hook layer while the caller holds the account launch
/// lease. Claude Code 2.1.280+ loads the local plugin alongside its normal
/// settings, including when someone starts Claude from a terminal's shell.
pub fn terminal_plugin(
    homes: &Homes,
    home: &Path,
    existing: Option<&OsStr>,
) -> io::Result<Option<(PathBuf, OsString)>> {
    let provider = Provider::Claude;
    let Some(root) = managed_root(homes, provider, home) else {
        return Ok(None);
    };
    // Keep provisioning missing settings for Claude releases that predate the
    // plugin environment. The chosen sources or a save during launch can
    // leave Claude without the hooks provisioned in the user settings.
    if let Err(error) = install_at(provider, &root, "settings.json", false) {
        tracing::debug!(%error, "Could not provision Claude account settings");
    }

    let plugin = crate::agent::claude::report_plugin_path().map_err(io::Error::other)?;
    let mut paths = existing
        .into_iter()
        .flat_map(std::env::split_paths)
        .collect::<Vec<_>>();
    let append = !paths.contains(&plugin);
    if append {
        paths.push(plugin.clone());
    }
    let paths = std::env::join_paths(paths).map_err(io::Error::other)?;
    let manifest = plugin.join(".claude-plugin");
    let hooks_dir = plugin.join("hooks");
    crate::secure_file::prepare_private_directory(&manifest)?;
    crate::secure_file::prepare_private_directory(&hooks_dir)?;
    publish_plugin_file(
        &manifest,
        "plugin.json",
        br#"{"name":"cagents-terminal-conversation-reports"}"#,
    )?;
    let hooks = EVENTS
        .into_iter()
        .map(|event| {
            (
                event.to_owned(),
                serde_json::json!([hook_group(provider, event)]),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    publish_plugin_file(
        &hooks_dir,
        "hooks.json",
        &serde_json::to_vec(&serde_json::json!({ "hooks": hooks }))?,
    )?;
    Ok(append.then_some((plugin, paths)))
}

fn publish_plugin_file(directory: &Path, name: &str, contents: &[u8]) -> io::Result<()> {
    let path = directory.join(name);
    let mut bytes = Vec::new();
    if let Ok(file) = crate::secure_file::open_existing_private_file_readonly(&path)
        && file
            .take(contents.len() as u64 + 1)
            .read_to_end(&mut bytes)
            .is_ok()
        && bytes == contents
    {
        return Ok(());
    }
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    temporary.write_all(contents)?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

pub(crate) fn install_in_new_home(provider: Provider, root: &Path) -> io::Result<()> {
    if let Some(name) = configuration(provider) {
        install_at(provider, root, name, true)?;
    }
    Ok(())
}

fn install_at(provider: Provider, root: &Path, name: &str, new_home: bool) -> io::Result<()> {
    let directory = crate::fs_safety::Root::open(root)?;
    let relative = Path::new(name);
    let original = match crate::fs_safety::open_beneath(&directory, relative) {
        Ok(file) if new_home => Some(read_config(file)?),
        // Claude or the user can save established settings independently
        // of cagents' account lease. Leave that file to its owner.
        Ok(_) => return Ok(()),
        Err(error) if error.is_not_found() => None,
        Err(error) => return Err(io::Error::other(error)),
    };
    let mut settings: serde_json::Value = match &original {
        Some(bytes) => serde_json::from_slice(bytes)?,
        None => serde_json::json!({}),
    };
    let hooks = object(&mut settings)?
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}));
    let hooks = object(hooks)?;
    let mut changed = false;
    for event in EVENTS {
        let group = hook_group(provider, event);
        let command = &group["hooks"][0]["command"];
        let handlers = hooks
            .entry(event)
            .or_insert_with(|| serde_json::json!([]))
            .as_array_mut()
            .ok_or_else(|| io::Error::other("invalid provider hook list"))?;
        if handlers.iter().any(|group| {
            group["hooks"]
                .as_array()
                .is_some_and(|hooks| hooks.iter().any(|hook| &hook["command"] == command))
        }) {
            continue;
        }
        handlers.push(group);
        changed = true;
    }
    if !changed {
        return Ok(());
    }
    let (mut temporary, temp_name) =
        crate::fs_safety::create_temporary_in(&directory, 0o600).map_err(io::Error::other)?;
    let result = (|| {
        serde_json::to_writer_pretty(&mut temporary, &settings)?;
        temporary.write_all(b"\n")?;
        temporary.sync_all()?;
        if original.is_some() {
            // A concurrent edit should get another install attempt at the next
            // launch. The account lock serializes cagents' own installers.
            let current =
                crate::fs_safety::open_beneath(&directory, relative).map_err(io::Error::other)?;
            if Some(read_config(current)?) != original {
                return Err(io::Error::other("provider configuration changed"));
            }
            crate::fs_safety::rename_within(&directory, &temp_name, OsStr::new(name))
        } else {
            crate::fs_safety::rename_new_within(&directory, &temp_name, OsStr::new(name))
        }
        .map_err(io::Error::other)
    })();
    if result.is_err() {
        let _ = crate::fs_safety::unlink_within(&directory, &temp_name);
    }
    result
}

fn hook_group(provider: Provider, event: &str) -> Value {
    let command = format!(
        r#"if [ -x "${{{REPORTER_ENV}:-}}" ]; then "${REPORTER_ENV}" {HOOK_ARG} {} 2>/dev/null; fi"#,
        provider.executable()
    );
    let mut group = serde_json::json!({
        "hooks": [{"type": "command", "command": command, "timeout": 1}]
    });
    if event == "SessionEnd" {
        group["matcher"] = serde_json::json!("clear|resume");
    }
    group
}

fn object(
    value: &mut serde_json::Value,
) -> io::Result<&mut serde_json::Map<String, serde_json::Value>> {
    value
        .as_object_mut()
        .ok_or_else(|| io::Error::other("invalid provider hook configuration"))
}

fn read_config(file: File) -> io::Result<Vec<u8>> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != crate::daemon::current_uid()
    {
        return Err(io::Error::other(
            "provider configuration is not an independent owned file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(io::Error::other("provider configuration is too large"));
    }
    Ok(bytes)
}

/// The hook is best effort and must never emit model context or hold up a
/// provider if its terminal or daemon is gone.
pub fn hook_entry() -> bool {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(HOOK_ARG)) {
        return false;
    }
    if let Some(provider) = args
        .next()
        .and_then(|name| Provider::from_program(&name.to_string_lossy()))
    {
        let _ = send_hook(provider);
    }
    true
}

fn send_hook(provider: Provider) -> Option<()> {
    let path = PathBuf::from(std::env::var_os(SOCKET_ENV)?);
    let token = Uuid::parse_str(&std::env::var(TOKEN_ENV).ok()?).ok()?;
    if !path.is_absolute() || configuration(provider).is_none() {
        return None;
    }
    let sent_at = SystemTime::now();
    let mut bytes = Vec::new();
    io::stdin()
        .take((MAX_REPORT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_REPORT_BYTES {
        return None;
    }
    let hook: Hook = serde_json::from_slice(&bytes).ok()?;
    if !hook.valid() {
        return None;
    }
    // SAFETY: getppid has no preconditions.
    let (pid, _, launch) = super::hook_provider(unsafe { libc::getppid() }, provider)?;
    let account = provider.session_root(&launch.exact?)?.canonicalize().ok()?;
    let receipt_session =
        read_claude_process_record(&account, pid, launch.start).and_then(|record| record.id);
    let report = Report {
        token,
        pid,
        start: launch.start,
        provider,
        account,
        sent_at,
        receipt_session,
        hook,
    };
    let bytes = serde_json::to_vec(&report).ok()?;
    if bytes.len() > MAX_REPORT_BYTES {
        return None;
    }
    let socket = UnixDatagram::unbound().ok()?;
    socket.set_nonblocking(true).ok()?;
    crate::descriptor::with_socket_address(&path, |path| socket.send_to(&bytes, path)).ok()?;
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::agent_recovery::{
        ProcessView, recipe_from_hint, recovery_evidence, recovery_observation,
        reopens_unconfirmed_conversation, withholds_original_resume,
    };

    const OLD: &str = "a1b2c3d4-1111-4111-8111-123456789abc";
    const NEW: &str = "a1b2c3d4-2222-4111-8111-123456789abc";

    fn managed_launch(base: &Path) -> (Homes, PathBuf, LaunchRecipe) {
        let homes = Homes::at(base.join("accounts"));
        let (_, account) = homes.create(Provider::Claude, None).unwrap();
        let launch = LaunchRecipe {
            program: "claude".into(),
            arguments: vec!["--resume".into(), OLD.into()],
            working_directory: base.into(),
            environment: [
                ("HOME".into(), base.to_str().unwrap().into()),
                ("CLAUDE_CONFIG_DIR".into(), account.to_str().unwrap().into()),
            ]
            .into(),
            unset_environment: Default::default(),
        };
        (homes, account, launch)
    }

    #[test]
    fn reports_override_stale_argv_even_before_the_new_transcript_exists() {
        let temp = tempfile::tempdir().unwrap();
        let (homes, account, launch) = managed_launch(temp.path());
        let transcript = account.join(format!("projects/work/{NEW}.jsonl"));
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let process = AgentProcessIdentity {
            pid: 101,
            start: 81,
        };
        let token = Uuid::new_v4();
        let sent_at = SystemTime::now();
        let event = |name: &str, source: &str, id: &str, token: Uuid| {
            serde_json::to_vec(&serde_json::json!({
                "token": token,
                "pid": process.pid,
                "start": process.start,
                "provider": Provider::Claude,
                "account": account.canonicalize().unwrap(),
                "sent_at": sent_at,
                "receipt_session": OLD,
                "hook": {
                    "hook_event_name": name,
                    "source": source,
                    "reason": source,
                    "session_id": id,
                    "transcript_path": transcript,
                }
            }))
            .unwrap()
        };
        let payload = event("SessionStart", "clear", NEW, token);
        assert!(Report::decode(&payload, Uuid::new_v4()).is_none());
        let mut unsupported: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        unsupported["provider"] = serde_json::json!(Provider::Codex);
        assert!(Report::decode(&serde_json::to_vec(&unsupported).unwrap(), token).is_none());
        let report = Report::decode(&payload, token).unwrap();
        let old_end = Report::decode(&event("SessionEnd", "clear", OLD, token), token).unwrap();
        assert!(!old_end.supersedes(&report));
        assert!(report.supersedes(&old_end));
        assert!(
            report
                .session(
                    &homes,
                    AgentProcessIdentity {
                        start: 82,
                        ..process
                    },
                    Provider::Claude,
                    &launch
                )
                .is_none()
        );
        let proc = temp.path().join("proc");
        fs::create_dir_all(proc.join("fd")).unwrap();
        let observe = |report: Option<ReportedSession>| {
            recovery_observation(
                &ProcessView::Proc(proc.clone()),
                process.pid,
                launch.clone(),
                process.start,
                true,
                report.as_ref(),
            )
            .unwrap()
            .and_then(|(hint, _)| recipe_from_hint(&hint))
        };
        assert_eq!(observe(None), Some(launch.clone()));
        let session = || {
            report
                .session(&homes, process, Provider::Claude, &launch)
                .unwrap()
        };
        assert_eq!(observe(Some(session())), None);
        fs::write(&transcript, "{}\n").unwrap();
        assert_eq!(
            Provider::Claude.resume_id(&observe(Some(session())).unwrap().arguments),
            Some(NEW)
        );

        let record = claude_process_record(&account, process.pid);
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        let write_receipt = |id| {
            fs::write(
                &record,
                serde_json::json!({
                    "pid": process.pid,
                    "procStart": process.start.to_string(),
                    "kind": "interactive",
                    "sessionId": id,
                })
                .to_string(),
            )
            .unwrap();
            File::open(&record)
                .unwrap()
                .set_modified(sent_at + std::time::Duration::from_secs(1))
                .unwrap();
        };
        // A conflicting receipt can be a status-only rewrite of the old
        // ID. It can also be a missed switch back after confirming the new
        // ID. In either case, recovery needs fresh authority.
        write_receipt(OLD);
        assert_eq!(observe(Some(session())), None);
        write_receipt(NEW);
        assert_eq!(
            Provider::Claude.resume_id(&observe(Some(session())).unwrap().arguments),
            Some(NEW)
        );
        write_receipt(OLD);
        assert_eq!(observe(Some(session())), None);
        write_receipt("a1b2c3d4-3333-4111-8111-123456789abc");
        assert_eq!(observe(Some(session())), None);

        // Forking can be a background copy. Without a changed provider
        // receipt, the fork payload cannot authorize a resume.
        write_receipt(OLD);
        let fork = Report::decode(&event("SessionStart", "fork", NEW, token), token).unwrap();
        let unconfirmed = fork
            .session(&homes, process, Provider::Claude, &launch)
            .unwrap();
        assert_eq!(observe(Some(unconfirmed)), None);

        // Some hook payloads omit their path. A matching receipt can still
        // confirm the saved transcript through the existing provider lookup.
        let project: String = launch
            .working_directory
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character
                } else {
                    '-'
                }
            })
            .collect();
        let project = account.join("projects").join(project);
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join(format!("{NEW}.jsonl")), "{}\n").unwrap();
        write_receipt(NEW);
        let mut without_path = report.clone();
        without_path.hook.transcript_path = None;
        let matched = without_path
            .session(&homes, process, Provider::Claude, &launch)
            .unwrap();
        assert_eq!(
            Provider::Claude.resume_id(&observe(Some(matched)).unwrap().arguments),
            Some(NEW)
        );
    }

    #[test]
    fn a_report_can_revoke_recovery_when_the_launch_exceeds_the_hint_limit() {
        let temp = tempfile::tempdir().unwrap();
        let (_, _, mut launch) = managed_launch(temp.path());
        launch.arguments.push("x".repeat(6000));
        launch.environment.insert("PATH".into(), "p".repeat(12_000));
        let report = ReportedSession {
            id: NEW.into(),
            saved: false,
        };
        let hint = recovery_observation(
            &ProcessView::Proc(temp.path().join("proc")),
            101,
            launch.clone(),
            81,
            true,
            Some(&report),
        );
        assert_eq!(hint, Ok(None));
        let (saved_hint, live_report) = recovery_evidence(Ok(None), Some(report.clone()))
            .resolve()
            .unwrap()
            .unwrap();
        let saved_hint = saved_hint.unwrap();
        assert_eq!(live_report, Some(report));
        assert_eq!(recipe_from_hint(&saved_hint), None);
        assert!(withholds_original_resume(&saved_hint));
        assert!(reopens_unconfirmed_conversation(&saved_hint, &launch));
    }

    #[test]
    fn installation_keeps_other_hooks_and_refuses_linked_settings() {
        let temp = tempfile::tempdir().unwrap();
        let (_, account, _) = managed_launch(temp.path());
        let settings = account.join("settings.json");
        let original = r#"{"theme":"dark","hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"local-hook"}]}]}}"#;
        fs::write(&settings, original).unwrap();
        install_at(Provider::Claude, &account, "settings.json", false).unwrap();
        assert_eq!(fs::read_to_string(&settings).unwrap(), original);
        install_in_new_home(Provider::Claude, &account).unwrap();
        let installed = fs::read(&settings).unwrap();
        install_in_new_home(Provider::Claude, &account).unwrap();
        assert_eq!(fs::read(&settings).unwrap(), installed);
        let settings_json: serde_json::Value = serde_json::from_slice(&installed).unwrap();
        assert_eq!(settings_json["theme"], "dark");
        assert_eq!(
            settings_json["hooks"]["SessionStart"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            settings_json["hooks"]["SessionStart"][0]["hooks"][0]["command"],
            "local-hook"
        );

        let system = temp.path().join("system-settings.json");
        fs::write(&system, original).unwrap();
        fs::remove_file(&settings).unwrap();
        std::os::unix::fs::symlink(&system, &settings).unwrap();
        assert!(install_at(Provider::Claude, &account, "settings.json", false).is_err());
        fs::remove_file(&settings).unwrap();
        fs::hard_link(&system, &settings).unwrap();
        install_at(Provider::Claude, &account, "settings.json", false).unwrap();
        assert!(install_in_new_home(Provider::Claude, &account).is_err());
        assert_eq!(fs::read_to_string(&system).unwrap(), original);
    }
}
