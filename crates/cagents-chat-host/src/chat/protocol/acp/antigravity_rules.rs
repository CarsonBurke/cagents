//! Rules that bind an Antigravity conversation beside its account's
//! `settings.json`, and so are in no copy of that.
//!
//! As tried with 1.6.4, its default project's permission grants, the user
//! settings of `config/config.json` and hooks that run before a tool all
//! refuse a command with permissions bypassed, and what an organisation
//! manages is in a file of its own. A process reads them as it starts, so one
//! that is started again would go without those that were removed since.
use super::antigravity::SettingsDocument;
use crate::agent::antigravity::{folded_name, read_settings, same_name};
use serde_json::Value;
use std::{
    collections::HashSet,
    io::ErrorKind,
    path::{Path, PathBuf},
};

const MANAGED: &str = "/etc/antigravity/admin_settings.json";
/// The project of a process that finds none chosen in its settings directory,
/// which is where Antigravity looks for that, and never does in a private one.
const DEFAULT_PROJECT: &str = "default-cli-project";

/// The first file that may bind a conversation in `directory` beside the
/// settings in `root`. One that can't be read may.
pub(super) fn elsewhere(root: &Path, directory: &Path) -> Option<PathBuf> {
    elsewhere_with(root, directory, Path::new(MANAGED))
}

fn elsewhere_with(root: &Path, directory: &Path, managed: &Path) -> Option<PathBuf> {
    let missing = |path: &Path| {
        std::fs::symlink_metadata(path).is_err_and(|error| error.kind() == ErrorKind::NotFound)
    };
    let present = |path: PathBuf| (!missing(&path)).then_some(path);
    let unless = |path: PathBuf, harmless: &dyn Fn(&SettingsDocument) -> bool| {
        let fine = match read_settings(&path) {
            Ok(document) => document.as_ref().is_none_or(harmless),
            Err(error) if error.kind() == ErrorKind::NotADirectory => true,
            Err(_) => std::fs::metadata(&path).is_ok_and(|file| file.is_file() && file.len() == 0),
        };
        (!fine).then_some(path)
    };
    let only = |path: PathBuf, known: &[&str]| {
        unless(path, &|document| {
            document.keys().all(|key| known.contains(&key.as_str()))
        })
    };
    let hooks = |path: PathBuf| unless(path, &|document| !runs_before_tools(document));
    let plugin_hooks = |plugins: PathBuf| match std::fs::read_dir(&plugins) {
        Ok(entries) => entries
            .flatten()
            .find_map(|entry| hooks(entry.path().join("hooks.json"))),
        Err(error) => (!matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory))
            .then_some(plugins),
    };
    let customized =
        |at: PathBuf| hooks(at.join("hooks.json")).or_else(|| plugin_hooks(at.join("plugins")));

    let Some(config) = root.parent().map(|home| home.join("config")) else {
        return Some(root.to_owned());
    };
    let chosen = root.join("cache/default_project_id.txt");
    let default_is_chosen = match std::fs::read_to_string(&chosen) {
        Ok(project) => project.trim() == DEFAULT_PROJECT,
        Err(error) => error.kind() == ErrorKind::NotFound,
    };
    (!default_is_chosen)
        .then_some(chosen)
        .or_else(|| present(managed.to_owned()))
        .or_else(|| {
            only(
                config.join(format!("projects/{DEFAULT_PROJECT}.json")),
                &["id", "name", "projectResources", "updatedAt"],
            )
        })
        .or_else(|| only(config.join("config.json"), &["plugins"]))
        .or_else(|| customized(config))
        .or_else(|| customized(root.to_owned()))
        .or_else(|| {
            directory
                .ancestors()
                .find_map(|above| customized(above.join(".agents")))
        })
}

fn runs_before_tools(document: &SettingsDocument) -> bool {
    document.iter().any(|(name, value)| {
        same_name(name, "PreToolUse") || value.as_object().is_some_and(runs_before_tools)
    })
}

/// Whether no two names in one object of `settings` may be the same one to
/// Antigravity. It takes the last of them, and a copy can be in another order.
pub(super) fn names_each_once(settings: &SettingsDocument) -> bool {
    fn all(value: &Value) -> bool {
        match value {
            Value::Object(fields) => names_each_once(fields),
            Value::Array(values) => values.iter().all(all),
            _ => true,
        }
    }
    let mut names = HashSet::new();
    settings
        .iter()
        .all(|(name, value)| names.insert(folded_name(name)) && all(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rules_outside_the_settings_are_found() {
        let hook = json!({"gate": {"PreToolUse": [{"matcher": "*", "hooks": []}]}}).to_string();
        let project = |more: Value| {
            let mut project = json!({"id": DEFAULT_PROJECT, "name": "CLI", "projectResources": {}});
            project
                .as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            project.to_string()
        };
        let grants = json!({"permissionGrants": {"permissionGrants": {"deny": ["command(a)"]}}});
        let default = "home/config/projects/default-cli-project.json";
        for (file, text, binds) in [
            ("home/cli/settings.json", "{}".to_owned(), false),
            (
                "home/cli/cache/default_project_id.txt",
                DEFAULT_PROJECT.into(),
                false,
            ),
            (
                "home/cli/cache/default_project_id.txt",
                "another".into(),
                true,
            ),
            ("managed.json", "{}".into(), true),
            (default, project(json!({})), false),
            (default, project(grants), true),
            (
                default,
                project(json!({"settings": {"sandboxMode": true}})),
                true,
            ),
            (default, "{".into(), true),
            (
                "home/config/config.json",
                json!({"plugins": {}}).to_string(),
                false,
            ),
            (
                "home/config/config.json",
                json!({"userSettings": {"globalPermissionGrants": {}}}).to_string(),
                true,
            ),
            // Antigravity makes some of its files empty.
            ("home/config/hooks.json", String::new(), false),
            (
                "home/config/hooks.json",
                json!({"cagents": {"SessionStart": [], "PostToolUse": []}}).to_string(),
                false,
            ),
            ("home/config/hooks.json", hook.clone(), true),
            ("home/config/plugins/one/hooks.json", hook.clone(), true),
            ("home/cli/hooks.json", hook.clone(), true),
            ("home/cli/plugins/one/hooks.json", hook.clone(), true),
            ("work/.agents", String::new(), false),
            ("home/config/plugins/notes.txt", String::new(), false),
            ("work/.agents/hooks.json", hook.clone(), true),
            ("work/inner/.agents/plugins/one/hooks.json", hook, true),
        ] {
            let at = tempfile::tempdir().unwrap();
            let path = at.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &text).unwrap();
            let found = elsewhere_with(
                &at.path().join("home/cli"),
                &at.path().join("work/inner"),
                &at.path().join("managed.json"),
            );
            assert_eq!(found, binds.then_some(path), "{file}: {text}");
        }
    }

    #[test]
    fn a_name_that_another_may_replace_is_noticed() {
        for (settings, once) in [
            (
                json!({"permissions": {"deny": [], "allow": []}, "a": 1}),
                true,
            ),
            (json!({"permissions": {"deny": [], "Deny": []}}), false),
            (
                json!({"enableTerminalSandbox": true, "enable_terminal_sandbox": false}),
                false,
            ),
            (json!({"list": [{"a": 1, "A": 2}]}), false),
        ] {
            assert_eq!(
                names_each_once(settings.as_object().unwrap()),
                once,
                "{settings}"
            );
        }
    }
}
