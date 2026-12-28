//! The permission mode a draft conversation's launch starts in, as its own
//! arguments and the computer's policy decide it before the provider runs.
//!
//! `cagents-project-trust` reads the provider's configuration, on the machine
//! that runs the agent: for a device window that is the device's daemon.
pub use super::launch_permission::{
    CodexRecipePolicy, PermissionPreview, codex_mode, codex_recipe_policy, recipe_permission_mode,
};
pub use super::managed_permission::{CODEX_REQUIREMENTS, codex_allowlist, forbids_mode};
use crate::agent::Provider;
use crate::model::LaunchRecipe;

/// The mode a draft launched as `recipe` starts in where `chosen` was asked
/// for: `chosen`, or, where policy forbids it, the nearest stricter mode that
/// policy allows. `None` when there is none, and the person has to choose;
/// the provider's own default doesn't stand in, since it can allow more.
pub fn chosen_or_stricter(
    recipe: &LaunchRecipe,
    provider: Provider,
    chosen: &str,
) -> Option<String> {
    if !forbids_mode(recipe, provider, chosen) {
        return Some(chosen.to_owned());
    }
    let allowed: Vec<_> = super::permission_mode::draft_modes(provider)
        .into_iter()
        .filter(|mode| !forbids_mode(recipe, provider, mode))
        .collect();
    crate::agent_execution::permission::nearest_stricter(provider, chosen, &allowed)
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// The account's settings stand for a policy that forbids what they
    /// disable, whatever this computer's managed policy says.
    #[test]
    fn a_forbidden_mode_gives_way_to_a_stricter_one_never_the_configured_default() {
        let fixture = tempfile::tempdir().unwrap();
        let recipe = LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: fixture.path().into(),
            environment: [(
                "CLAUDE_CONFIG_DIR".into(),
                fixture.path().display().to_string(),
            )]
            .into(),
            unset_environment: Default::default(),
        };
        let starts_in = |settings: &str, chosen: &str| {
            fs::write(fixture.path().join("settings.json"), settings).unwrap();
            chosen_or_stricter(&recipe, Provider::Claude, chosen)
        };
        let no_bypass = r#"{"permissions":{"defaultMode":"plan","disableBypassPermissionsMode":"disable"},"disableAutoMode":"disable"}"#;
        assert_eq!(
            starts_in(no_bypass, "bypassPermissions").as_deref(),
            Some("acceptEdits")
        );
        assert_eq!(starts_in(no_bypass, "manual").as_deref(), Some("manual"));
        let no_auto =
            r#"{"permissions":{"defaultMode":"bypassPermissions"},"disableAutoMode":"disable"}"#;
        assert_eq!(starts_in(no_auto, "auto").as_deref(), Some("acceptEdits"));
    }

    /// An agent's launch names the mode it was asked for after the one every
    /// chat starts with.
    #[test]
    fn claude_starts_in_the_last_mode_its_launch_names() {
        let mode = |arguments: &[&str]| {
            let recipe = LaunchRecipe {
                program: "claude".into(),
                arguments: arguments.iter().map(|&argument| argument.into()).collect(),
                working_directory: "/".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            };
            match recipe_permission_mode(&recipe, Provider::Claude) {
                PermissionPreview::Known(mode) => mode,
                PermissionPreview::ReadConfig => None,
            }
        };
        let both = [
            "--permission-mode",
            "manual",
            "--permission-mode",
            "acceptEdits",
        ];
        assert_eq!(mode(&both).as_deref(), Some("acceptEdits"));
        let both = ["--permission-mode=plan", "--permission-mode", "default"];
        assert_eq!(mode(&both).as_deref(), Some("manual"));
    }
}
