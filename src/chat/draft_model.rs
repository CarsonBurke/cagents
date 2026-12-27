//! The model a draft conversation runs on while nobody has chosen one, as its
//! provider's own settings name it, read before the provider runs.
//!
//! Claude's model list is read without the person's settings, and its
//! `default` entry never says what they name, so this is what tells a draft
//! nobody chose a model for from one set to that entry. It only describes the
//! draft: a launch still sends no model of its own. Other providers' probes
//! report their configured model with the list.
use super::Model;
use super::managed_permission::{
    claude_managed_directory, claude_managed_settings, claude_policy_file,
};
use crate::agent::Provider;
use crate::model::LaunchRecipe;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The model `recipe` itself or `provider`'s settings on this machine start it
/// on, as they spell it; `None` where they leave it to the provider's default.
///
/// `project_off` tells whether the project is turned off (in which case project
/// settings files are ignored); it is only consulted for Claude.
pub fn configured(
    recipe: &LaunchRecipe,
    provider: Provider,
    project_off: impl FnOnce() -> bool,
) -> Option<String> {
    (provider == Provider::Claude)
        .then(|| claude_configured(recipe, claude_managed_directory(), project_off()))
        .flatten()
}

/// Claude Code writes each settings file's `env` over the environment it
/// started with, reads `ANTHROPIC_MODEL` from the result, and only without
/// one reads `model` from its settings. The strongest file wins each time.
fn claude_configured(recipe: &LaunchRecipe, managed: &Path, off: bool) -> Option<String> {
    const VARIABLE: &str = "ANTHROPIC_MODEL";
    // A conversation started again from an agent's keeps the model that one
    // was launched with, which outranks every setting.
    if let Some(model) = super::fresh::claude_option(&recipe.arguments, "--model") {
        return Some(model.to_owned()).filter(|model| model != "default");
    }
    let layers = claude_layers(recipe, managed, off);
    let named = |value: &Value| value.as_str().map(|value| value.trim().to_owned());
    layers
        .iter()
        .find_map(|settings| settings.get("env")?.get(VARIABLE).and_then(named))
        .or_else(|| super::launch_variable(recipe, VARIABLE))
        .filter(|model| !model.is_empty())
        .or_else(|| {
            layers
                .iter()
                .find_map(|settings| settings.get("model").and_then(named))
        })
        .filter(|model| !model.is_empty() && model != "default")
}

/// The settings Claude Code reads for `recipe`, strongest first: managed
/// policy, the project's personal and shared files unless it is `off`, and the
/// account's own.
fn claude_layers(recipe: &LaunchRecipe, managed: &Path, off: bool) -> Vec<Value> {
    let mut layers = claude_managed_settings(managed);
    layers.reverse();
    let directory = recipe.working_directory.as_path();
    let homes = super::claude_launch_homes(recipe);
    let account = homes.as_ref().map(|(_, root)| root.join("settings.json"));
    let resolved = |path: &Path| std::fs::canonicalize(path).ok();
    let own = account.as_deref().and_then(resolved);
    let personal = |checkout: &Path| checkout.join(".claude/settings.local.json");
    // A linked worktree also takes the personal settings of the main
    // checkout; the home directory's belong to sessions started in it.
    let primary = primary_checkout(directory).filter(|primary| {
        primary != directory
            && homes
                .as_ref()
                .is_none_or(|(home, _)| home.as_ref() != Some(primary))
    });
    let project = [
        Some(personal(directory)),
        primary.as_deref().map(personal),
        // Started in the home directory, a session's project file is the
        // account's own.
        Some(directory.join(".claude/settings.json"))
            .filter(|shared| own.is_none() || resolved(shared.as_path()) != own),
    ];
    layers.extend(
        project
            .into_iter()
            .flatten()
            .filter(|_| !off)
            .chain(account)
            .filter_map(|path| claude_policy_file(&path)),
    );
    layers
}

/// The main checkout of the repository `directory` is in, as its Git markers
/// name it.
fn primary_checkout(directory: &Path) -> Option<PathBuf> {
    let (checkout, git) = directory.ancestors().find_map(|checkout| {
        crate::project_location::git_directories(checkout).map(|git| (checkout, git))
    })?;
    if git.private == git.common {
        return Some(checkout.to_path_buf());
    }
    git.common
        .file_name()
        .is_some_and(|name| name == ".git")
        .then(|| git.common.parent().map(Path::to_path_buf))
        .flatten()
}

/// Names Claude Code always takes, for whichever model each means now. Its
/// list can have one of them only as its default's label.
const CLAUDE_ALIASES: [&str; 6] = ["opus", "sonnet", "haiku", "fable", "best", "opusplan"];

/// Whether Claude Code takes `model` without listing it: an alias or a full
/// ID, either with a context size.
pub fn claude_takes_unlisted(model: &str) -> bool {
    let bare = model.split_once('[').map_or(model, |(bare, _)| bare);
    model.contains("claude") || CLAUDE_ALIASES.contains(&bare)
}

/// The one of `models` that `configured` means. Settings take a listed
/// model's ID or alias, either with a context size such as `opus[1m]`, or the
/// full name of one listed by its alias.
pub fn listed<'a>(models: &'a [Model], configured: &str) -> Option<&'a Model> {
    let by_id = |id: &str| {
        models
            .iter()
            .find(|model| model.id != "default" && model.id.eq_ignore_ascii_case(id))
    };
    let bare = configured
        .split_once('[')
        .map_or(configured, |(model, _)| model);
    by_id(configured).or_else(|| by_id(bare)).or_else(|| {
        // `claude-haiku-5-5-20251001` is what the list calls "Haiku 5.5".
        let name = bare.strip_prefix("claude-")?;
        let name = name
            .rsplit_once('-')
            .filter(|(_, date)| date.len() == 8 && date.bytes().all(|byte| byte.is_ascii_digit()))
            .map_or(name, |(name, _)| name)
            .replace('-', " ");
        models.iter().find(|model| {
            model.id != "default" && model.label.replace('.', " ").eq_ignore_ascii_case(&name)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Fixture {
        root: tempfile::TempDir,
        recipe: LaunchRecipe,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            for directory in ["project/.claude", "account", "managed/managed-settings.d"] {
                fs::create_dir_all(root.path().join(directory)).unwrap();
            }
            let recipe = LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: root.path().join("project"),
                environment: [
                    ("HOME".into(), root.path().display().to_string()),
                    (
                        "CLAUDE_CONFIG_DIR".into(),
                        root.path().join("account").display().to_string(),
                    ),
                    // Whatever the tests' own environment names.
                    ("ANTHROPIC_MODEL".into(), String::new()),
                ]
                .into(),
                unset_environment: Default::default(),
            };
            Self { root, recipe }
        }

        fn write(&self, path: &str, settings: &str) {
            fs::write(self.root.path().join(path), settings).unwrap();
        }

        fn configured(&self) -> Option<String> {
            claude_configured(&self.recipe, &self.root.path().join("managed"), false)
        }
    }

    #[test]
    fn each_stronger_layer_names_the_model_over_the_ones_below() {
        let mut fixture = Fixture::new();
        assert_eq!(fixture.configured(), None, "nothing names one");
        for (path, model) in [
            ("account/settings.json", "haiku"),
            ("project/.claude/settings.json", "sonnet"),
            ("project/.claude/settings.local.json", "opus[1m]"),
            ("managed/managed-settings.json", "fable"),
            ("managed/managed-settings.d/10.json", "opus"),
        ] {
            fixture.write(path, &format!(r#"{{"model":"{model}"}}"#));
            assert_eq!(fixture.configured().as_deref(), Some(model), "{path}");
        }
        fixture
            .recipe
            .environment
            .insert("ANTHROPIC_MODEL".into(), "claude-sonnet-5".into());
        assert_eq!(fixture.configured().as_deref(), Some("claude-sonnet-5"));
        // A file's `env` replaces the variable the process started with.
        fixture.write(
            "account/settings.json",
            r#"{"model":"haiku","env":{"ANTHROPIC_MODEL":"sonnet"}}"#,
        );
        assert_eq!(fixture.configured().as_deref(), Some("sonnet"));
        // What the launch itself asks for outranks them all.
        for (arguments, model) in [
            (vec!["--model", "opus", "--effort", "high"], Some("opus")),
            (vec!["--model=opus", "--model", "haiku"], Some("haiku")),
            (vec!["--model", "default"], None),
            (vec!["--append-system-prompt", "--model"], Some("sonnet")),
            (vec!["--", "--model", "opus"], Some("sonnet")),
        ] {
            fixture.recipe.arguments = arguments.iter().map(ToString::to_string).collect();
            assert_eq!(fixture.configured().as_deref(), model, "{arguments:?}");
        }
    }

    #[test]
    fn a_project_that_is_off_names_no_model() {
        let fixture = Fixture::new();
        fixture.write("project/.claude/settings.json", r#"{"model":"sonnet"}"#);
        fixture.write("project/.claude/settings.local.json", r#"{"model":"opus"}"#);
        fixture.write("account/settings.json", r#"{"model":"haiku"}"#);
        let managed = fixture.root.path().join("managed");
        assert_eq!(
            claude_configured(&fixture.recipe, &managed, true).as_deref(),
            Some("haiku")
        );
    }

    #[test]
    fn the_default_and_unreadable_settings_name_no_model() {
        let fixture = Fixture::new();
        for settings in [
            r#"{"model":"default"}"#,
            r#"{"model":""}"#,
            r#"{"model":7}"#,
            "{",
        ] {
            fixture.write("account/settings.json", settings);
            assert_eq!(fixture.configured(), None, "{settings}");
        }
        fixture.write("account/settings.json", r#"{"model":"haiku"}"#);
        assert_eq!(configured(&fixture.recipe, Provider::Codex, || false), None);
    }

    #[test]
    fn a_worktree_takes_the_main_checkouts_personal_model() {
        let mut fixture = Fixture::new();
        let root = fs::canonicalize(fixture.root.path()).unwrap();
        let private = root.join("project/.git/worktrees/linked");
        fs::create_dir_all(&private).unwrap();
        fs::write(private.join("commondir"), "../..\n").unwrap();
        fs::write(private.join("HEAD"), "ref: refs/heads/linked\n").unwrap();
        for directory in ["objects", "refs"] {
            fs::create_dir_all(root.join("project/.git").join(directory)).unwrap();
        }
        fs::write(root.join("project/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let linked = root.join("linked");
        fs::create_dir(&linked).unwrap();
        fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", private.display()),
        )
        .unwrap();
        fixture.recipe.working_directory = linked;
        fixture.write("project/.claude/settings.json", r#"{"model":"sonnet"}"#);
        assert_eq!(
            fixture.configured(),
            None,
            "shared settings are each checkout's own"
        );
        fixture.write(
            "project/.claude/settings.local.json",
            r#"{"model":"haiku"}"#,
        );
        assert_eq!(fixture.configured().as_deref(), Some("haiku"));
    }

    #[test]
    fn a_configured_model_is_matched_to_the_one_the_provider_lists() {
        let models = [
            ("default", "Default (Opus 5.6)"),
            ("opus", "Opus 5.6"),
            ("haiku", "Haiku 5.5"),
            ("claude-sonnet-5", "Sonnet 5"),
        ]
        .map(|(id, label)| Model {
            id: id.into(),
            label: label.into(),
            reasoning: Vec::new(),
        });
        for (configured, id) in [
            ("haiku", Some("haiku")),
            ("Opus", Some("opus")),
            ("opus[1m]", Some("opus")),
            ("claude-sonnet-5", Some("claude-sonnet-5")),
            ("claude-haiku-5-5", Some("haiku")),
            ("claude-haiku-5-5-20251001", Some("haiku")),
            ("claude-haiku-4-5", None),
            ("opusplan", None),
            ("default", None),
        ] {
            assert_eq!(
                listed(&models, configured).map(|model| model.id.as_str()),
                id,
                "{configured}"
            );
        }
    }
}
