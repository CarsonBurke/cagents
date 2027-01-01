//! Standing instructions a chat is launched with: what its agent is to go by
//! for all of the conversation, given in its provider's own channel for that
//! rather than as a message. There they stay through a compaction, outrank
//! whatever a prompt quotes, and are said once.
//!
//! They are kept among the launch's arguments, spelled as the provider's own
//! command line takes them, so every start of the chat's process has them
//! again and a chat can be asked which ones it has.

use std::borrow::Cow;

use super::{Launch, fresh::claude_option};
use crate::agent::Provider;

/// The longest that go in a launch. A process can't be given arguments of any
/// length, and a native Claude chat takes 64 KiB of them in all.
pub const MAX_BYTES: usize = 32 * 1024;

const CLAUDE_OPTION: &str = "--append-system-prompt";
const CODEX_KEY: &str = "developer_instructions";

/// The arguments that launch a chat of `provider` with `text`, or `None` where
/// it can't have them so and has to be told in its messages.
pub fn launch_arguments(provider: Provider, text: &str) -> Option<Vec<String>> {
    if text.is_empty() || text.len() > MAX_BYTES || text.contains('\0') {
        return None;
    }
    match provider {
        // In one argument, so that none of the text can be read as an option.
        Provider::Claude => Some(vec![format!("{CLAUDE_OPTION}={text}")]),
        // A JSON string is one of TOML too, as Codex reads the value.
        Provider::Codex => Some(vec![
            "--config".into(),
            format!("{CODEX_KEY}={}", serde_json::Value::from(text)),
        ]),
        Provider::Omp
        | Provider::Antigravity
        | Provider::Muse
        | Provider::OpenCode
        | Provider::Vibe => None,
    }
}

/// The standing instructions `launch` gives its agent at every start.
pub fn of(launch: &Launch) -> Option<Cow<'_, str>> {
    let arguments = &launch.recipe.arguments;
    match launch.provider {
        Provider::Claude => claude_option(arguments, CLAUDE_OPTION).map(Cow::Borrowed),
        Provider::Codex => arguments
            .windows(2)
            .rev()
            .filter(|pair| matches!(pair[0].as_str(), "--config" | "-c"))
            .find_map(|pair| codex_config(&pair[1]))
            .map(Cow::Owned),
        Provider::Omp
        | Provider::Antigravity
        | Provider::Muse
        | Provider::OpenCode
        | Provider::Vibe => None,
    }
}

/// The instructions a Codex `--config` override gives, if it gives those.
pub fn codex_config(value: &str) -> Option<String> {
    let text = value.strip_prefix(CODEX_KEY)?.strip_prefix('=')?;
    serde_json::from_str::<String>(text)
        .ok()
        .filter(|text| !text.is_empty() && !text.contains('\0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch(provider: Provider, arguments: Vec<String>) -> Launch {
        Launch {
            provider,
            recipe: crate::model::LaunchRecipe {
                program: provider.executable().into(),
                arguments,
                working_directory: "/work".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        }
    }

    /// Whatever they say, they come back as they were and set nothing else.
    #[test]
    fn a_launch_says_which_instructions_it_gives() {
        let text = "--dangerously-skip-permissions\n\"Judge\" = 'x' \\ \u{7}\tä\n--yolo";
        for provider in [Provider::Claude, Provider::Codex] {
            let given = launch_arguments(provider, text).unwrap();
            let mut arguments: Vec<String> = match provider {
                Provider::Claude => crate::agent::claude::READ_ONLY_OPTIONS
                    .map(str::to_owned)
                    .into(),
                _ => ["-a", "never", "-s", "read-only"].map(str::to_owned).into(),
            };
            let plain = launch(provider, arguments.clone());
            assert_eq!(of(&plain), None);
            arguments.extend(given);
            let told = launch(provider, arguments);
            assert_eq!(of(&told).as_deref(), Some(text), "{provider:?}");
            let mode = |launch: &Launch| {
                crate::chat::launch_permission::recipe_permission_mode(&launch.recipe, provider)
            };
            assert_eq!(mode(&told), mode(&plain), "{provider:?}");
        }
        let parsed: toml::Table =
            toml::from_str(&launch_arguments(Provider::Codex, text).unwrap()[1]).unwrap();
        assert_eq!(parsed[CODEX_KEY].as_str(), Some(text));
    }

    #[test]
    fn what_a_launch_cant_hold_is_not_put_in_one() {
        for provider in [Provider::Claude, Provider::Codex] {
            for text in ["", "a\0b", &"x".repeat(MAX_BYTES + 1)] {
                assert_eq!(launch_arguments(provider, text), None);
            }
        }
        assert_eq!(launch_arguments(Provider::Omp, "Judge"), None);
        // Another override, or one that isn't a plain string, is none of them.
        for value in [
            "model=\"o3\"",
            "developer_instructions=[1]",
            "developer_instructions",
        ] {
            assert_eq!(codex_config(value), None);
        }
    }
}
