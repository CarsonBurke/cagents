//! Antigravity (`agy`), Google's terminal coding agent. Its native chat is
//! its Agent Client Protocol server, `agy acp`.
use std::{ops::Range, path::Path};

use super::{Provider, ProviderAdapter};

pub const HOME_OPTION: &str = "--gemini_dir";
pub const ACP_HOME_ALIAS: &str = "--gemini-dir";
const HOME_PATH_ERROR: &str = "Antigravity needs an absolute account home";

fn home_options(arguments: &[String]) -> impl Iterator<Item = (Range<usize>, Option<&str>)> {
    let mut args = arguments.iter().enumerate();
    std::iter::from_fn(move || {
        while let Some((index, argument)) = args.next() {
            let (name, value) = argument
                .split_once('=')
                .map_or((argument.as_str(), None), |(name, value)| {
                    (name, Some(value))
                });
            if name == "--" {
                break;
            }
            if matches!(name, HOME_OPTION | ACP_HOME_ALIAS) {
                return Some(match value {
                    Some(value) => (index..index + 1, Some(value)),
                    None => match args.next() {
                        Some((end, value)) => (index..end + 1, Some(value.as_str())),
                        None => (index..index + 1, None),
                    },
                });
            }
            if value.is_none()
                && (Provider::Antigravity.is_value_option(name)
                    || Provider::Antigravity.is_identity_option(name)
                    || matches!(
                        name,
                        "--input-format"
                            | "--json-schema"
                            | "--output-format"
                            | "--print"
                            | "--print-timeout"
                            | "--prompt"
                            | "--prompt-interactive"
                            | "-i"
                            | "-p"
                    ))
            {
                args.next();
            }
        }
        None
    })
    .fuse()
}

fn validate_home(value: Option<&str>) -> Result<&Path, &'static str> {
    let value = value.ok_or(HOME_PATH_ERROR)?;
    let path = Path::new(value);
    if !path.is_absolute() || value.contains('\0') {
        return Err(HOME_PATH_ERROR);
    }
    Ok(path)
}

/// Read the explicit data directory from a saved recipe or an ACP command.
/// An invalid selection must never be interpreted as the system login.
pub fn selected_home(arguments: &[String]) -> Result<Option<&Path>, &'static str> {
    let mut selected = None;
    for (_, value) in home_options(arguments) {
        if selected.is_some() {
            return Err("Antigravity needs exactly one selected account home");
        }
        selected = Some(validate_home(value)?);
    }
    Ok(selected)
}

/// Read a terminal or native recipe if it runs the Antigravity executable.
#[cfg(feature = "host")]
pub fn launch_home(recipe: &crate::model::LaunchRecipe) -> Result<Option<&Path>, &'static str> {
    if Provider::from_program(&recipe.program) == Some(Provider::Antigravity) {
        selected_home(&recipe.arguments)
    } else {
        Ok(None)
    }
}

/// Replace all account-home options without affecting other options or their
/// operands. The canonical spelling works for both ACP and the top-level CLI.
pub fn bind_home(arguments: &mut Vec<String>, home: Option<&Path>) -> Result<(), &'static str> {
    let home = home
        .map(|path| {
            path.to_str()
                .ok_or(HOME_PATH_ERROR)
                .and_then(|s| validate_home(Some(s)).map(|_| s))
        })
        .transpose()?;
    let mut rewritten = Vec::with_capacity(arguments.len() + 2);
    let mut offset = 0;
    if let Some(home) = home {
        if arguments.first().is_some_and(|arg| arg == "acp") {
            rewritten.push(arguments[0].clone());
            offset = 1;
        }
        rewritten.extend([HOME_OPTION.into(), home.into()]);
    }
    for (range, value) in home_options(arguments) {
        validate_home(value)?;
        rewritten.extend_from_slice(&arguments[offset..range.start]);
        offset = range.end;
    }
    rewritten.extend_from_slice(&arguments[offset..]);
    *arguments = rewritten;
    Ok(())
}

pub const ACCOUNT_HOME_UNSUPPORTED: &str = "This Antigravity CLI cannot open a separate account home. Update Antigravity to 1.5.22 or later and retry.";

pub const ACCOUNT_HISTORY_STAYS_HOME: &str =
    "Antigravity keeps this conversation in its original account home. Resume it on that account.";

pub fn supports_account_home(version: &str) -> bool {
    semver::Version::parse(version.trim().trim_start_matches('v'))
        .is_ok_and(|version| version >= semver::Version::new(1, 5, 22))
}

/// Query the terminal's CLI before it can start a scoped interactive process.
#[cfg(feature = "host")]
pub fn check_terminal_version(
    program: &str,
    directory: &Path,
    path: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Result<(), &'static str> {
    use crate::process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor};

    let mut command = CommandSpec::new(program)
        .cwd(directory)
        .arg("--version")
        .env(FILE_TOKEN_STORAGE, FILE_TOKEN_STORAGE_ON)
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .timeout(std::time::Duration::from_secs(3))
        .output_limits(4096, 4096);
    for (name, value) in [("PATH", path), ("HOME", home)] {
        command = match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    let output = SystemProcessExecutor
        .execute(&command, &CancellationToken::new())
        .map_err(|_| ACCOUNT_HOME_UNSUPPORTED)?;
    let version = std::str::from_utf8(&output.stdout).map_err(|_| ACCOUNT_HOME_UNSUPPORTED)?;
    if output.success && version.split_ascii_whitespace().any(supports_account_home) {
        Ok(())
    } else {
        Err(ACCOUNT_HOME_UNSUPPORTED)
    }
}

pub fn oauth_token(home: &Path) -> std::path::PathBuf {
    home.join("antigravity-cli/antigravity-oauth-token")
}

pub fn rejects_home_option(message: &str) -> bool {
    (message.contains("gemini_dir") || message.contains("gemini-dir"))
        && (message.contains("flag provided but not defined")
            || message.contains("flags provided but not defined")
            || message.contains("unknown flag"))
}

/// The variable that has Antigravity keep its sign-in in a file of its home,
/// `~/.gemini/antigravity-cli/antigravity-oauth-token`, rather than in the
/// desktop keyring. With it set, `agy` never consults the keyring, so a
/// keyring left locked by a headless boot cannot sign it out. See
/// [`crate::account::credential_storage`].
pub const FILE_TOKEN_STORAGE: &str = "AGY_CLI_FORCE_FILE_TOKEN_STORAGE";
pub const FILE_TOKEN_STORAGE_ON: &str = "1";

/// The earliest Antigravity known to honour [`FILE_TOKEN_STORAGE`]: 1.5.18
/// does, and 1.5.15 has no such variable. 1.5.16 and 1.5.17 were not
/// checked, so they are treated as not honouring it.
#[cfg(any(feature = "ui", feature = "host", test))]
const FILE_TOKEN_STORAGE_SINCE: [u64; 3] = [1, 5, 18];

/// The `major.minor.patch` of an Antigravity that, by the `version` its ACP
/// server's `agentInfo` names, still keeps its sign-in in the desktop keyring
/// whatever cagents asks. An unknown or unreadable version is taken for one
/// that keeps it in a file: that is every version cagents supports from here.
/// Only these numbers are ever shown, never what the agent sent.
#[cfg(any(feature = "ui", feature = "host", test))]
fn keyring_version(version: Option<&str>) -> Option<[u64; 3]> {
    let mut parts = version?
        .trim()
        .trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .map(str::parse::<u64>);
    let mut parsed = [0; 3];
    for part in &mut parsed {
        *part = parts.next()?.ok()?;
    }
    (parsed < FILE_TOKEN_STORAGE_SINCE).then_some(parsed)
}

/// Why an Antigravity is signed out for the agents cagents starts, and what
/// to do about it, given the version its ACP server reported.
#[cfg(any(feature = "ui", feature = "host", test))]
pub(crate) fn sign_in_advice(version: Option<&str>) -> String {
    match keyring_advice(version) {
        Some(advice) => advice,
        None => {
            format!("{FILE_SIGN_IN} Sign in from cagents, even if `agy` is signed in elsewhere.")
        }
    }
}

/// What a conversation that Antigravity refused for want of a sign-in tells
/// the reader to do, given the version its ACP server reported.
#[cfg(any(feature = "host", test))]
pub fn chat_sign_in_advice(version: Option<&str>) -> String {
    keyring_advice(version).unwrap_or_else(|| {
        format!("sign in to Antigravity from cagents, then try again. {FILE_SIGN_IN}")
    })
}

/// Where the agents cagents starts read Antigravity's sign-in from.
#[cfg(any(feature = "ui", feature = "host", test))]
const FILE_SIGN_IN: &str =
    "Agents in cagents read this sign-in from a file, not the desktop keyring.";

/// For an Antigravity too old to keep its sign-in in a file, why agents
/// can't read it, and how to let them.
#[cfg(any(feature = "ui", feature = "host", test))]
fn keyring_advice(version: Option<&str>) -> Option<String> {
    keyring_version(version).map(|[major, minor, patch]| {
        format!(
            "Antigravity {major}.{minor}.{patch} {KEYRING_SIGN_IN}, which agents can't read while it's locked, as it stays until someone logs in to the desktop. Update it by running agy update, then sign in from cagents."
        )
    })
}

/// How [`sign_in_advice`] says the sign-in is held where a locked keyring
/// keeps it from agents, which a failure's summary recognizes it by.
pub(crate) const KEYRING_SIGN_IN: &str = "keeps its sign-in in the desktop keyring";

/// Antigravity's permission modes beside the cagents mode each means. In its
/// own words: "Ask before edits and commands", "Approve file edits in the
/// workspace without asking", "Approve edits and safe commands; ask before
/// irreversible actions" and "Plan carefully before executing a task".
pub const MODES: &[(&str, &str)] = &[
    ("default", "default"),
    ("accept-edits", "acceptEdits"),
    ("auto", "auto"),
    ("plan", "plan"),
];

pub(super) const ADAPTER: ProviderAdapter = ProviderAdapter {
    provider: Provider::Antigravity,
    executable: "agy",
    aliases: &[],
    label: "Antigravity",
    // A native executable, never a script an interpreter runs.
    recognizes_script: |_| false,
    // `agy acp` is the ACP server an editor drives; the rest list, configure
    // or update the installation.
    background_command: |arg| {
        matches!(
            arg,
            "acp"
                | "agent"
                | "agents"
                | "changelog"
                | "help"
                | "install"
                | "mcp"
                | "mic-serve"
                | "models"
                | "plugin"
                | "plugins"
                | "remote-control"
                | "update"
        )
    },
    // Conversations are databases, `conversations/<id>.db`, not transcripts.
    session_file_id: |_| None,
    session_root: |_, home| Some(home.join(".gemini/antigravity-cli")),
    #[cfg(feature = "host")]
    session_directory: "conversations",
    // Its terminal title has no lifecycle grammar.
    activity_from_title: |_| None,
    // `agy` documents `--resume` and `-r` as aliases of `--conversation`. A
    // terminal started with either still runs one named conversation, and
    // reading the alias as an unknown option left that conversation unknown:
    // its pane could neither resume it nor hand it to a native chat.
    identity_options: &["--conversation", "--resume", "-r"],
    // What Antigravity exports to the commands a conversation runs: the
    // conversation, its language server and the token that server expects.
    session_environment: |name| {
        matches!(
            name,
            "ANTIGRAVITY_AGENT"
                | "ANTIGRAVITY_AGENTAPI_EXE"
                | "ANTIGRAVITY_CONVERSATION_ID"
                | "ANTIGRAVITY_CSRF_TOKEN"
                | "ANTIGRAVITY_LS_ADDRESS"
                | "ANTIGRAVITY_LS_VERSION"
                | "ANTIGRAVITY_PROJECT_ID"
                | "ANTIGRAVITY_SOURCE_METADATA"
                | "ANTIGRAVITY_TRAJECTORY_ID"
        )
    },
    cwd_options: &[],
    value_options: &[
        "--add-dir",
        "--agent",
        "--effort",
        HOME_OPTION,
        ACP_HOME_ALIAS,
        "--log-file",
        "--mode",
        "--model",
        "--project",
        "--settings",
    ],
    switches: &["--dangerously-skip-permissions", "--sandbox"],
    resume_flag: "--conversation",
    resume_precedes_options: false,
    // `--conversation` requires an ID.
    resume_picker: false,
    latest_selectors: &["--continue", "-c"],
    native_chat: true,
    permission_modes: &["default", "acceptEdits", "auto", "plan"],
    permission_mode_aliases: &[],
    permission_sandboxes: &[],
    approves_through_questions: false,
    acp: Some(super::Acp {
        mode_option: "--mode",
        effort_option: "--effort",
        modes: MODES,
        // `--mode` takes only the other three.
        default_mode: "default",
    }),
    #[cfg(feature = "host")]
    forwards_to_native_child: false,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_homes_require_a_supported_cli() {
        for version in ["1.5.21", "1.5.22-rc.1", "dev"] {
            assert!(!supports_account_home(version));
        }
        for version in ["1.5.22", "v1.6.4"] {
            assert!(supports_account_home(version));
        }
        assert!(rejects_home_option(
            "flags provided but not defined: --gemini_dir"
        ));
        assert!(!rejects_home_option("Authentication required"));
    }

    #[test]
    fn an_account_home_is_argv_and_never_a_positional_operand() {
        let args = |parts: &[&str]| {
            parts
                .iter()
                .map(|part| (*part).to_owned())
                .collect::<Vec<_>>()
        };
        let mut arguments = args(&[
            "--model",
            "--gemini_dir",
            "--gemini-dir=/account/home",
            "--",
            "--gemini_dir=/prompt",
        ]);
        assert_eq!(
            selected_home(&arguments),
            Ok(Some(Path::new("/account/home")))
        );
        bind_home(&mut arguments, Some(Path::new("/second home"))).unwrap();
        assert_eq!(
            arguments,
            [
                "--gemini_dir",
                "/second home",
                "--model",
                "--gemini_dir",
                "--",
                "--gemini_dir=/prompt",
            ]
        );
        bind_home(&mut arguments, None).unwrap();
        assert_eq!(selected_home(&arguments), Ok(None));
        assert_eq!(
            arguments,
            ["--model", "--gemini_dir", "--", "--gemini_dir=/prompt"]
        );

        for mut arguments in [
            args(&["--gemini_dir"]),
            args(&["--gemini-dir=relative"]),
            args(&["--gemini_dir", ""]),
        ] {
            assert!(selected_home(&arguments).is_err(), "{arguments:?}");
            let original = arguments.clone();
            assert!(bind_home(&mut arguments, None).is_err());
            assert_eq!(arguments, original);
        }
    }

    #[test]
    fn saved_conversations_resolve_the_selected_home_without_changing_home() {
        let mut launch = crate::model::LaunchRecipe {
            program: "agy".into(),
            working_directory: "/work".into(),
            arguments: vec![],
            environment: [("HOME".into(), "/user".into())].into(),
            unset_environment: Default::default(),
        };
        let provider = Provider::Antigravity;
        assert_eq!(
            provider.session_root(&launch).unwrap(),
            Path::new("/user/.gemini/antigravity-cli"),
        );
        let managed = crate::account::Account::managed(
            provider,
            uuid::Uuid::new_v4(),
            "/account/home".into(),
        );
        managed.bind_home(&mut launch).unwrap();
        assert_eq!(
            provider.session_root(&launch).unwrap(),
            Path::new("/account/home/antigravity-cli"),
        );
        assert_eq!(launch.environment["HOME"], "/user");
        crate::account::Account::system(provider)
            .bind_home(&mut launch)
            .unwrap();
        assert!(launch.arguments.is_empty());
        assert_eq!(
            provider.session_root(&launch).unwrap(),
            Path::new("/user/.gemini/antigravity-cli"),
        );
    }

    #[test]
    fn only_an_antigravity_from_before_file_storage_keeps_its_sign_in_in_the_keyring() {
        for version in ["1.5.15", "1.5.17", "v1.4.99", "0.9.0"] {
            assert!(keyring_version(Some(version)).is_some(), "{version}");
        }
        for version in ["1.5.18", "1.5.18-rc1", "1.6.0", "2.0.0", " 1.10.1 "] {
            assert!(!keyring_version(Some(version)).is_some(), "{version}");
        }
        // What cannot be read is taken for a current Antigravity.
        for version in [None, Some(""), Some("dev"), Some("1.5")] {
            assert!(!keyring_version(version).is_some(), "{version:?}");
        }
    }

    #[test]
    fn the_advice_names_the_keyring_only_where_it_still_holds_the_sign_in() {
        let old = sign_in_advice(Some("1.5.15"));
        assert!(old.contains(KEYRING_SIGN_IN), "{old}");
        assert!(old.contains("Antigravity 1.5.15 "), "{old}");
        assert!(old.contains("agy update"), "{old}");
        assert_eq!(chat_sign_in_advice(Some("1.5.15")), old);
        // Only the numbers it parsed are shown, whatever else it sent.
        let sent = sign_in_advice(Some("v1.5.15\u{1b}[31m-build with a very long tail"));
        assert!(sent.contains("Antigravity 1.5.15 keeps"), "{sent}");
        assert!(!sent.contains('\u{1b}') && !sent.contains("tail"), "{sent}");
        for version in [Some("1.5.18"), None] {
            let current = sign_in_advice(version);
            assert!(!current.contains(KEYRING_SIGN_IN), "{current}");
            assert!(current.contains("Sign in from cagents"), "{current}");
            let chat = chat_sign_in_advice(version);
            assert!(chat.starts_with("sign in to Antigravity from cagents, then try again."));
            assert!(chat.contains("not the desktop keyring"), "{chat}");
        }
    }
}
