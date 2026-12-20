//! Install mailbox hooks at the terminal's actual spawn boundary.
use crate::{agent::Provider, model::LaunchRecipe};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

pub const OPTION_ENV: &str = "CAGENTS_TERMINAL_HOOK_OPTION";
pub(crate) const MAX_OPTION_BYTES: usize = 8 * 1024;

const EVENTS: [(&str, &str); 4] = [
    ("SessionStart", "session_start"),
    ("UserPromptSubmit", "user_prompt_submit"),
    ("PostToolUse", "post_tool_use"),
    ("Stop", "stop"),
];
const TIMEOUT_SECS: u64 = 2;
const PLUGIN_PARENT: &str = "terminal-message-plugins";
const PLUGIN_NAME: &str = "cagents-terminal-messages";
const CODEX_CONFIG_PREFIX: &str = "--config=hooks={";
const CLAUDE_PLUGIN_PREFIX: &str = "--plugin-dir=";

/// Only inject into a provider the worker launches directly. The generated
/// flag stays out of the stored recipe and must be removed from observed argv
/// before that process can become a recovery source.
pub fn option(launch: &LaunchRecipe, codex_home: Option<&Path>) -> io::Result<Option<String>> {
    let Some(provider @ (Provider::Claude | Provider::Codex)) =
        Provider::from_program(&launch.program)
    else {
        return Ok(None);
    };
    if provider == Provider::Codex
        && (!managed_codex_home(codex_home) || has_codex_hook_override(&launch.arguments))
    {
        return Ok(None);
    }
    let Some(cli) = super::super::bundled::matched_path(None)
        .and_then(|path| std::env::split_paths(&path).next())
        .map(|directory| directory.join("cagents"))
    else {
        return Ok(None);
    };
    let Some(cli) = cli.to_str() else {
        return Ok(None);
    };
    let argument = match provider {
        Provider::Claude => claude_option(&crate::instance::runtime_directory()?, cli)?,
        Provider::Codex => codex_option(cli),
        _ => unreachable!(),
    };
    Ok((argument.len() <= MAX_OPTION_BYTES).then_some(argument))
}

fn managed_codex_home(home: Option<&Path>) -> bool {
    let Some(home) = home else { return false };
    crate::account::home::Homes::installation()
        .and_then(|homes| homes.managed_identity(home))
        .is_some_and(|(provider, _)| provider == Provider::Codex)
}

fn has_codex_hook_override(arguments: &[String]) -> bool {
    let mut args = arguments.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let value = match arg {
            "--" => break,
            "-c" | "--config" => args.next(),
            _ => arg.strip_prefix("--config=").or_else(|| {
                arg.strip_prefix("-c")
                    .map(|arg| arg.trim_start_matches('='))
            }),
        };
        if value
            .and_then(|arg| arg.split_once('='))
            .is_some_and(|(key, _)| {
                key.trim()
                    .split('.')
                    .next()
                    .is_some_and(|scope| matches!(scope.trim(), "hooks" | "hook_files"))
            })
        {
            return true;
        }
    }
    false
}

fn command(cli: &str, provider: Provider, event: &str) -> String {
    // Codex runs hooks through a login shell, which can replace PATH. Use
    // the daemon's published CLI path so a carried terminal can follow an
    // update as well. Both providers accept an empty answer as a no-op.
    let cli = crate::pull_request_signals::shell_quote(cli);
    let provider = provider.executable();
    format!("{cli} --terminal-hook {provider} {event} 2>/dev/null || true")
}

fn claude_option(runtime: &Path, cli: &str) -> io::Result<String> {
    let hooks = EVENTS
        .into_iter()
        .map(|(event, _)| {
            (
                event.to_owned(),
                json!([{"hooks": [{
                    "type": "command",
                    "command": command(cli, Provider::Claude, event),
                    "timeout": TIMEOUT_SECS,
                }]}]),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let hooks = json!({ "hooks": hooks }).to_string();
    let manifest = json!({
        "name": PLUGIN_NAME,
        "description": "Deliver cagents session messages during a terminal turn",
    })
    .to_string();
    // A terminal can outlive the daemon. Stage changed plugin contents in a
    // new directory so a running process still has what it launched with.
    let digest = base16ct::lower::encode_string(&Sha256::digest(
        [manifest.as_bytes(), hooks.as_bytes()].concat(),
    ));
    let plugin = runtime
        .join(PLUGIN_PARENT)
        .join(format!("{PLUGIN_NAME}-{digest}"));
    let metadata = plugin.join(".claude-plugin");
    let config = plugin.join("hooks");
    for dir in [&metadata, &config] {
        crate::secure_file::prepare_private_directory(dir)?;
    }
    stage(&config.join("hooks.json"), hooks.as_bytes())?;
    stage(&metadata.join("plugin.json"), manifest.as_bytes())?;
    let plugin = plugin
        .to_str()
        .ok_or_else(|| io::Error::other("Claude plugin path is not UTF-8"))?;
    Ok(format!("{CLAUDE_PLUGIN_PREFIX}{plugin}"))
}

fn stage(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if !path.exists() {
        let mut file = tempfile::NamedTempFile::new_in(path.parent().expect("staged file parent"))?;
        file.write_all(bytes)?;
        match file.persist_noclobber(path) {
            Ok(_) => {}
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.error),
        }
    }
    let mut actual = Vec::new();
    crate::secure_file::open_existing_private_file_readonly(path)?
        .take(bytes.len() as u64 + 1)
        .read_to_end(&mut actual)?;
    if actual != bytes {
        return Err(io::Error::other("terminal hook plugin contents changed"));
    }
    Ok(())
}

fn codex_option(cli: &str) -> String {
    let mut config = String::from(CODEX_CONFIG_PREFIX);
    let mut trust = Vec::new();
    for (event, key) in EVENTS {
        let command = command(cli, Provider::Codex, event);
        // Codex 0.172 fingerprints the normalized declaration, including
        // default async=false, as compact JSON with sorted object keys.
        let normalized = json!({
            "event_name": key,
            "hooks": [{
                "async": false,
                "command": command,
                "timeout": TIMEOUT_SECS,
                "type": "command",
            }],
        });
        let hash = base16ct::lower::encode_string(&Sha256::digest(normalized.to_string()));
        let source = format!("/<session-flags>/config.toml:{key}:0:0");
        trust.push(format!(r#""{source}"={{trusted_hash="sha256:{hash}"}}"#));
        let command = toml::Value::String(command);
        config.push_str(&format!(
            r#"{event}=[{{hooks=[{{type="command",command={command},timeout={TIMEOUT_SECS}}}]}}],"#
        ));
    }
    // Codex keeps the flag, user and project hooks in separate source layers.
    // These keys can only trust the declarations in our per-process layer.
    config.push_str(&format!("state={{{}}}}}", trust.join(",")));
    config
}

pub(crate) fn restore(launch: &mut LaunchRecipe, environment: &[u8]) {
    let Some((provider, arguments)) = Provider::launched(launch) else {
        return;
    };
    let Some(argument) = environment.split(|byte| *byte == 0).find_map(|entry| {
        let value = entry
            .strip_prefix(OPTION_ENV.as_bytes())?
            .strip_prefix(b"=")?;
        std::str::from_utf8(value).ok()
    }) else {
        return;
    };
    let ours = match provider {
        Provider::Claude => argument
            .strip_prefix(CLAUDE_PLUGIN_PREFIX)
            .is_some_and(|path| {
                let path = PathBuf::from(path);
                path.is_absolute()
                    && path.parent().and_then(Path::file_name) == Some(PLUGIN_PARENT.as_ref())
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| {
                            name.strip_prefix(PLUGIN_NAME)
                                .and_then(|digest| digest.strip_prefix('-'))
                                .is_some_and(|digest| {
                                    digest.len() == 64
                                        && digest.bytes().all(|b| b.is_ascii_hexdigit())
                                })
                        })
            }),
        Provider::Codex => argument.starts_with(CODEX_CONFIG_PREFIX),
        _ => false,
    };
    if ours && arguments.first().is_some_and(|first| first == argument) {
        let index = launch.arguments.len() - arguments.len();
        launch.arguments.remove(index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_session_flags_trust_only_the_bundled_declarations() {
        let argument = codex_option("/run/cagents bin/cagents");
        let parsed: toml::Table = argument.strip_prefix("--config=").unwrap().parse().unwrap();
        let hooks = parsed["hooks"].as_table().unwrap();
        let trust = hooks["state"].as_table().unwrap();
        assert_eq!(trust.len(), EVENTS.len());
        for (event, key) in EVENTS {
            assert_eq!(
                hooks[event][0]["hooks"][0]["command"].as_str(),
                Some(command("/run/cagents bin/cagents", Provider::Codex, event).as_str())
            );
            let source = format!("/<session-flags>/config.toml:{key}:0:0");
            assert!(
                trust[&source]["trusted_hash"]
                    .as_str()
                    .unwrap()
                    .starts_with("sha256:")
            );
        }
        assert!(!has_codex_hook_override(&[
            "-c".into(),
            "model_reasoning_effort=\"low\"".into()
        ]));
        for args in [
            vec!["-c", "hooks.Stop=[]"],
            vec!["--config=hooks={}"],
            vec!["-chook_files=[]"],
        ] {
            assert!(has_codex_hook_override(
                &args.into_iter().map(str::to_owned).collect::<Vec<_>>()
            ));
        }
    }

    #[test]
    fn claude_plugin_is_reusable_and_recovery_keeps_the_readers_plugin_and_settings() {
        let runtime = tempfile::tempdir().unwrap();
        let plugin = claude_option(runtime.path(), "/usr/bin/cagents").unwrap();
        assert_eq!(
            plugin,
            claude_option(runtime.path(), "/usr/bin/cagents").unwrap()
        );
        let config =
            Path::new(plugin.strip_prefix(CLAUDE_PLUGIN_PREFIX).unwrap()).join("hooks/hooks.json");
        let data: serde_json::Value =
            serde_json::from_slice(&std::fs::read(config).unwrap()).unwrap();
        for (event, _) in EVENTS {
            assert_eq!(
                data["hooks"][event][0]["hooks"][0]["command"],
                command("/usr/bin/cagents", Provider::Claude, event)
            );
        }
        let original = vec![
            "--plugin-dir=/user/plugin".into(),
            "--settings=/user/settings.json".into(),
        ];
        let mut launch = LaunchRecipe {
            program: "claude".into(),
            arguments: original.clone(),
            working_directory: runtime.path().into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        launch.arguments.insert(0, plugin.clone());
        restore(&mut launch, format!("{OPTION_ENV}={plugin}\0").as_bytes());
        assert_eq!(launch.arguments, original);
    }
}
