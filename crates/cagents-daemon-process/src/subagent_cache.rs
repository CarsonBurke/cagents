//! The hour cagents asks Claude Code to keep its subagents' prompt cache for,
//! in every session cagents starts whose person has not chosen otherwise.
//!
//! Claude Code keeps it for five minutes, so a subagent that waits longer, for
//! a build or another agent, writes its whole context again. An hour costs 2x
//! the input price to write where five minutes costs 1.25x. One longer wait
//! repays that once two thirds of the subagent's context is in place.
//!
//! A variable is the only way to ask that leaves the person's settings files
//! alone, and it outranks them all, so cagents reads them first and stays out
//! where one decides. It outranks an agent definition's own `cacheTtl` too,
//! just as Claude Code's setting does. Terminals and native chats ask as they
//! start the process, and nothing saved with the session keeps the answer.
use cagents::agent::claude::{SUBAGENT_CACHE_DEFAULT_ENV, SUBAGENT_CACHE_ENV};
use cagents::agent_execution::permission::read_regular_settings_bounded;
use cagents::chat::{claude_launch_homes, claude_permission_settings_files};
use cagents::model::LaunchRecipe;
use serde_json::Value;
use std::path::Path;

const LIFETIME: &str = "1h";
const SETTING: &str = "subagentPromptCacheTtl";

/// Settings that leave the lifetime to Claude Code, whatever their value. The
/// first names a gateway to sign in to, which may refuse the hour. The others
/// name programs that compute settings cagents does not see.
const DECIDING_SETTINGS: [&str; 3] = ["forceLoginGatewayUrl", "policyHelper", "policyHelpers"];

/// Variables that leave the lifetime to Claude Code, whatever their value. The
/// first three choose it. The rest send requests to a gateway or a cloud
/// provider, which may refuse the hour.
const DECIDING_VARIABLES: [&str; 10] = [
    SUBAGENT_CACHE_ENV,
    "ENABLE_PROMPT_CACHING_1H",
    "FORCE_PROMPT_CACHING_5M",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_VERTEX",
];

/// The variables among [`DECIDING_VARIABLES`] that a chat never receives from
/// the person's environment (#8814). They are the person's choice all the same.
pub const NOT_PASSED_TO_CHATS: [&str; 2] = ["ENABLE_PROMPT_CACHING_1H", "FORCE_PROMPT_CACHING_5M"];

/// The variables to add to what `launch` will start Claude with, or `None`
/// where the lifetime is not cagents' to choose. `environment` is what Claude
/// starts with, and any choice of the person's that won't reach it.
pub fn variables(
    launch: &LaunchRecipe,
    environment: impl Fn(&str) -> Option<String>,
) -> Option<[(&'static str, &'static str); 2]> {
    (!chosen(launch, environment)).then_some([
        (SUBAGENT_CACHE_ENV, LIFETIME),
        (SUBAGENT_CACHE_DEFAULT_ENV, LIFETIME),
    ])
}

/// Whether the launch or a settings file it may load decides the lifetime, or
/// cannot be read to tell.
fn chosen(launch: &LaunchRecipe, environment: impl Fn(&str) -> Option<String>) -> bool {
    if launch.unset_environment.contains(SUBAGENT_CACHE_ENV)
        || DECIDING_VARIABLES
            .iter()
            .any(|name| environment(name).is_some())
    {
        return true;
    }
    // A name the recipe leaves out would be looked up in this process, whose
    // own homes need not be the ones Claude starts with.
    let mut exact = launch.clone();
    for name in [
        "HOME",
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_CODE_MANAGED_SETTINGS_PATH",
    ] {
        if let Some(value) = environment(name) {
            exact.unset_environment.remove(name);
            exact.environment.insert(name.into(), value);
        } else {
            exact.unset_environment.insert(name.into());
        }
    }
    let Some((home, root)) = claude_launch_homes(&exact) else {
        return true;
    };
    // A lifetime in the `env` of `.claude.json` needs no look: Claude Code
    // applies it over the inherited variable.
    let Ok(mut files) = claude_permission_settings_files(&exact, &root) else {
        return true;
    };
    // What the account's organization set, as Claude Code last fetched it.
    files.push(root.join("remote-settings.json"));
    // What a macOS configuration profile set. A property list does not parse
    // below, so any profile leaves the lifetime to Claude Code.
    if cfg!(target_os = "macos") {
        let managed = Path::new("/Library/Managed Preferences");
        let profile = "com.anthropic.claudecode.plist";
        files.push(managed.join(profile));
        files.extend(environment("USER").map(|user| managed.join(user).join(profile)));
    }
    // The person's own settings speak for every account cagents manages. Each
    // has a home with settings of its own, copied from these only once.
    files.extend(home.map(|home| home.join(".claude/settings.json")));
    for value in settings_arguments(&launch.arguments) {
        if value.trim_start().starts_with('{') {
            if decides(value.as_bytes()) {
                return true;
            }
        } else {
            files.push(launch.working_directory.join(value));
        }
    }
    files
        .iter()
        .any(|path| match read_regular_settings_bounded(path) {
            Ok(settings) => settings.is_some_and(|settings| decides(&settings)),
            Err(()) => true,
        })
}

/// The values of every `--settings` among `arguments`. One read out of place,
/// such as from a prompt, can only keep cagents from choosing.
fn settings_arguments(arguments: &[String]) -> impl Iterator<Item = &str> {
    arguments
        .iter()
        .enumerate()
        .filter_map(
            |(index, argument)| match argument.strip_prefix("--settings")? {
                "" => arguments.get(index + 1).map(String::as_str),
                joined => joined.strip_prefix('='),
            },
        )
}

/// Whether the content of a settings file asks for anything but the hour
/// cagents would, leaves the lifetime to Claude Code, or does not parse to
/// tell.
fn decides(settings: &[u8]) -> bool {
    let settings = settings.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(settings);
    if settings.trim_ascii().is_empty() {
        return false;
    }
    let Ok(Value::Object(settings)) = serde_json::from_slice(settings) else {
        return true;
    };
    settings
        .get(SETTING)
        .is_some_and(|lifetime| lifetime != LIFETIME)
        || DECIDING_SETTINGS
            .iter()
            .any(|name| settings.contains_key(*name))
        || settings.get("env").is_some_and(|variables| {
            DECIDING_VARIABLES
                .iter()
                // An empty one is set so that the project's doesn't count.
                .any(|name| variables.get(name).is_some_and(|value| value != ""))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, fs};

    const HOUR: Option<[(&str, &str); 2]> = Some([
        ("CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL", "1h"),
        ("CAGENTS_SUBAGENT_CACHE_DEFAULT", "1h"),
    ]);

    /// A person's home, an account's own home beside it, and a project.
    struct Fixture {
        root: tempfile::TempDir,
        launch: LaunchRecipe,
        environment: BTreeMap<String, String>,
    }

    impl Fixture {
        fn new() -> Self {
            let root = cagents::test_fixture::tempdir().unwrap();
            let project = root.path().join("work/project");
            for directory in ["home/.claude", "account", "work/project"] {
                fs::create_dir_all(root.path().join(directory)).unwrap();
            }
            let environment = [("HOME", "home"), ("CLAUDE_CONFIG_DIR", "account")]
                .map(|(name, directory)| {
                    let directory = root.path().join(directory);
                    (name.to_owned(), directory.to_str().unwrap().to_owned())
                })
                .into();
            Self {
                launch: LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    working_directory: project,
                    environment: BTreeMap::new(),
                    unset_environment: Default::default(),
                },
                environment,
                root,
            }
        }

        fn variables(&self) -> Option<[(&'static str, &'static str); 2]> {
            variables(&self.launch, |name| self.environment.get(name).cloned())
        }

        fn path(&self, relative: impl AsRef<Path>) -> std::path::PathBuf {
            self.root.path().join(relative)
        }
    }

    #[test]
    fn a_session_gets_the_hour_unless_a_variable_leaves_it_to_claude() {
        let mut fixture = Fixture::new();
        assert_eq!(fixture.variables(), HOUR);

        for name in [
            "CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL",
            "ENABLE_PROMPT_CACHING_1H",
            "FORCE_PROMPT_CACHING_5M",
            "ANTHROPIC_BASE_URL",
            "CLAUDE_CODE_USE_ANTHROPIC_AWS",
            "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_FOUNDRY",
            "CLAUDE_CODE_USE_MANTLE",
            "CLAUDE_CODE_USE_VERTEX",
        ] {
            // An empty value asks for Claude's own default just as clearly.
            for value in ["", "1h", "5m"] {
                fixture.environment.insert(name.into(), value.into());
                assert_eq!(fixture.variables(), None, "{name}={value}");
            }
            fixture.environment.remove(name);
        }
        assert_eq!(fixture.variables(), HOUR);

        // Every managed account withholds the provider selectors, which
        // chooses nothing. Withholding the lifetime itself does.
        for name in cagents::account::credential_overrides(cagents::agent::Provider::Claude) {
            fixture.launch.unset_environment.insert((*name).into());
        }
        assert_eq!(fixture.variables(), HOUR);
        fixture
            .launch
            .unset_environment
            .insert(SUBAGENT_CACHE_ENV.into());
        assert_eq!(fixture.variables(), None);
    }

    #[test]
    fn every_settings_file_the_session_may_load_can_decide() {
        let fixture = Fixture::new();
        for relative in [
            "account/settings.json",
            "account/remote-settings.json",
            "home/.claude/settings.json",
            "work/.claude/settings.json",
            "work/project/.claude/settings.json",
            "work/project/.claude/settings.local.json",
        ] {
            let path = fixture.path(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, r#"{"subagentPromptCacheTtl":"5m"}"#).unwrap();
            assert_eq!(fixture.variables(), None, "{relative}");
            fs::write(&path, r#"{"subagentPromptCacheTtl":"1h"}"#).unwrap();
            assert_eq!(fixture.variables(), HOUR, "{relative}");
            // A choice cagents cannot read is not overridden either.
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
            assert_eq!(fixture.variables(), None, "{relative}");
            fs::remove_dir(&path).unwrap();
        }
        assert_eq!(fixture.variables(), HOUR);
    }

    #[test]
    fn settings_named_on_the_command_line_can_decide() {
        let mut fixture = Fixture::new();
        fs::write(
            fixture.path("work/project/short.json"),
            r#"{"subagentPromptCacheTtl":"5m"}"#,
        )
        .unwrap();
        fs::write(fixture.path("theme.json"), r#"{"theme":"dark"}"#).unwrap();
        let theme = fixture.path("theme.json").to_str().unwrap().to_owned();
        for (arguments, expected) in [
            (&["--settings", "short.json"][..], None),
            (&["--settings=short.json"], None),
            (&["--settings", r#"{"subagentPromptCacheTtl":"5m"}"#], None),
            (
                &[
                    "--settings",
                    &theme,
                    r#"--settings={"subagentPromptCacheTtl":"5m"}"#,
                ],
                None,
            ),
            (&["--settings", &theme], HOUR),
            (&["--settings", r#"{"theme":"dark"}"#], HOUR),
            // Nothing goes elsewhere with these, which keep the project's out.
            (
                &["--settings", r#"{"env":{"ANTHROPIC_BASE_URL":""}}"#],
                HOUR,
            ),
            (&["--setting-sources", "short.json"], HOUR),
            (&["--settings"], HOUR),
        ] {
            fixture.launch.arguments = arguments.iter().map(|&argument| argument.into()).collect();
            assert_eq!(fixture.variables(), expected, "{arguments:?}");
        }
    }

    #[test]
    fn only_a_different_lifetime_or_an_unreadable_file_decides() {
        for (settings, expected) in [
            ("", false),
            ("\n", false),
            ("{}", false),
            ("\u{feff}{}", false),
            (r#"{"subagentPromptCacheTtl":"1h"}"#, false),
            (r#"{"promptCacheTtl":"5m"}"#, false),
            (r#"{"env":{"EDITOR":"vi"}}"#, false),
            (r#"{"env":null}"#, false),
            (r#"{"subagentPromptCacheTtl":"5m"}"#, true),
            ("\u{feff}{\"subagentPromptCacheTtl\":\"5m\"}", true),
            (r#"{"subagentPromptCacheTtl":null}"#, true),
            (r#"{"forceLoginMethod":"claudeai"}"#, false),
            (
                r#"{"forceLoginGatewayUrl":"https://gateway.example"}"#,
                true,
            ),
            (r#"{"policyHelper":{"path":"/opt/policy"}}"#, true),
            (
                r#"{"policyHelpers":{"linux":{"path":"/opt/policy"}}}"#,
                true,
            ),
            (r#"{"env":{"ENABLE_PROMPT_CACHING_1H":"1"}}"#, true),
            (r#"{"env":{"FORCE_PROMPT_CACHING_5M":"1"}}"#, true),
            (r#"{"env":{"CLAUDE_CODE_USE_BEDROCK":"1"}}"#, true),
            (
                r#"{"env":{"CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL":"5m"}}"#,
                true,
            ),
            ("[]", true),
            ("{", true),
            ("bplist00", true),
        ] {
            assert_eq!(decides(settings.as_bytes()), expected, "{settings:?}");
        }
    }

    #[test]
    fn a_home_missing_from_the_launch_is_not_taken_from_this_process() {
        let mut fixture = Fixture::new();
        assert!(std::env::var_os("HOME").is_some());
        fixture.environment.clear();
        assert_eq!(fixture.variables(), None);
    }
}
