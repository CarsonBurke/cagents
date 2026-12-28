//! Rules that bind an Antigravity conversation beside its account's
//! `settings.json`, and so are in no copy of that.
//!
//! As tried with 1.6.4, its default project's permission grants, the user
//! settings of `config/config.json` and hooks that run before a tool all
//! refuse a command with permissions bypassed, and what an organisation
//! manages is in a file of its own. That version goes by them only for as long
//! as they are there, in a running process too, so a pause loses none. One
//! that kept them from its start would lose those removed during a pause, so a
//! conversation that may have any isn't paused.
//!
//! A `PreInvocation` hook can end a turn, but doesn't count: many only report
//! that the agent is at work, as cagents' own does, and what they do can't be
//! told from the file.
use super::antigravity::SettingsDocument;
use crate::agent::antigravity::{
    CUSTOMIZATION_FOLDERS, folded_name, parse_settings, read_settings_bytes, same_name,
};
use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use std::{
    collections::HashSet,
    fmt,
    io::{Error, ErrorKind},
    path::{Path, PathBuf},
};

const MANAGED: &str = "/etc/antigravity/admin_settings.json";
/// The project of a process that finds none chosen in its settings directory,
/// which is where Antigravity looks for that, and never does in a private one.
const DEFAULT_PROJECT: &str = "default-cli-project";
/// The hooks that can refuse a tool or a prompt.
const REFUSING_HOOKS: [&str; 2] = ["PreToolUse", "UserPromptSubmit"];

/// The first file that may bind a conversation in `directories` beside the
/// settings in `root`. One that can't be read may.
pub(super) fn elsewhere(root: &Path, directories: &[PathBuf]) -> Option<PathBuf> {
    elsewhere_with(root, directories, Path::new(MANAGED))
}

fn elsewhere_with(root: &Path, directories: &[PathBuf], managed: &Path) -> Option<PathBuf> {
    let missing = |path: &Path| {
        std::fs::symlink_metadata(path).is_err_and(|error| error.kind() == ErrorKind::NotFound)
    };
    let present = |path: PathBuf| (!missing(&path)).then_some(path);
    let unless = |path: PathBuf, harmless: &dyn Fn(&SettingsDocument) -> bool| {
        let fine = match read_plain(&path) {
            Ok(document) => document.as_ref().is_none_or(harmless),
            Err(error) if error.kind() == ErrorKind::NotADirectory => true,
            Err(_) => std::fs::metadata(&path).is_ok_and(|file| file.is_file() && file.len() == 0),
        };
        (!fine).then_some(path)
    };
    let hooks = |path: PathBuf| unless(path, &|document| !may_refuse(document));
    let plugin_hooks = |plugins: PathBuf| match std::fs::read_dir(&plugins) {
        Ok(entries) => entries.flatten().find_map(|entry| {
            ["hooks.json", "hooks/hooks.json"]
                .into_iter()
                .find_map(|file| hooks(entry.path().join(file)))
        }),
        Err(error) => (!matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory))
            .then_some(plugins),
    };
    let customized = |at: PathBuf| {
        hooks(at.join("hooks.json"))
            .or_else(|| plugin_hooks(at.join("plugins")))
            // It names plugins that are anywhere, or more files like it.
            .or_else(|| unless(at.join("plugins.json"), &SettingsDocument::is_empty))
    };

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
            unless(
                config.join(format!("projects/{DEFAULT_PROJECT}.json")),
                &|project| {
                    project.iter().all(|(name, value)| match name.as_str() {
                        "id" | "name" | "updatedAt" => true,
                        // Folders with customizations of their own.
                        "projectResources" => {
                            value.is_null() || value.as_object().is_some_and(|them| them.is_empty())
                        }
                        _ => false,
                    })
                },
            )
        })
        .or_else(|| {
            unless(config.join("config.json"), &|document| {
                document.keys().all(|name| name == "plugins")
            })
        })
        .or_else(|| customized(config))
        .or_else(|| customized(root.to_owned()))
        .or_else(|| {
            directories
                .iter()
                .flat_map(|directory| directory.ancestors())
                .flat_map(|above| CUSTOMIZATION_FOLDERS.map(|folder| above.join(folder)))
                .find_map(customized)
        })
}

fn may_refuse(document: &SettingsDocument) -> bool {
    document.iter().any(|(name, value)| {
        REFUSING_HOOKS.iter().any(|hook| same_name(name, hook))
            || value.as_object().is_some_and(may_refuse)
    })
}

/// The document at `path`, if no two names in one of its objects may be the
/// same one to Antigravity. It takes the last of them, where a document has
/// lost those before or can be in another order.
pub(super) fn read_plain(path: &Path) -> std::io::Result<Option<SettingsDocument>> {
    let Some(bytes) = read_settings_bytes(path)? else {
        return Ok(None);
    };
    let invalid = |error| Error::new(ErrorKind::InvalidData, error);
    let document = parse_settings(&bytes).map_err(invalid)?;
    let text = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    serde_json::from_slice::<NamedOnce>(text).map_err(invalid)?;
    Ok(Some(document))
}

/// Any value, none of whose objects names one thing twice.
struct NamedOnce;

impl<'de> Deserialize<'de> for NamedOnce {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Values;

        impl<'de> Visitor<'de> for Values {
            type Value = NamedOnce;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a JSON value")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<NamedOnce, A::Error> {
                let mut names = HashSet::new();
                while let Some(name) = map.next_key::<String>()? {
                    if !names.insert(folded_name(&name)) {
                        return Err(A::Error::custom("one name is given twice"));
                    }
                    map.next_value::<NamedOnce>()?;
                }
                Ok(NamedOnce)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut values: A) -> Result<NamedOnce, A::Error> {
                while values.next_element::<NamedOnce>()?.is_some() {}
                Ok(NamedOnce)
            }

            fn visit_bool<E>(self, _: bool) -> Result<NamedOnce, E> {
                Ok(NamedOnce)
            }

            fn visit_i64<E>(self, _: i64) -> Result<NamedOnce, E> {
                Ok(NamedOnce)
            }

            fn visit_u64<E>(self, _: u64) -> Result<NamedOnce, E> {
                Ok(NamedOnce)
            }

            fn visit_f64<E>(self, _: f64) -> Result<NamedOnce, E> {
                Ok(NamedOnce)
            }

            fn visit_str<E>(self, _: &str) -> Result<NamedOnce, E> {
                Ok(NamedOnce)
            }

            fn visit_unit<E>(self) -> Result<NamedOnce, E> {
                Ok(NamedOnce)
            }
        }

        deserializer.deserialize_any(Values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn rules_outside_the_settings_are_found() {
        let hook = json!({"gate": {"PreToolUse": [{"matcher": "*", "hooks": []}]}}).to_string();
        let listed = json!({"entries": [{"path": "tools/plugins"}]}).to_string();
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
                default,
                project(json!({"projectResources": {"folders": ["/other"]}})),
                true,
            ),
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
            // As cagents' own plugin has.
            (
                "home/config/plugins/cagents/hooks.json",
                json!({"cagents": {"SessionStart": [], "PreInvocation": [], "Stop": []}})
                    .to_string(),
                false,
            ),
            (
                "home/config/hooks.json",
                json!({"gate": {"UserPromptSubmit": []}}).to_string(),
                true,
            ),
            // The last would hide the first.
            (
                "home/config/hooks.json",
                r#"{"gate":{"PreToolUse":[]},"gate":{}}"#.into(),
                true,
            ),
            ("home/config/hooks.json", hook.clone(), true),
            ("home/config/plugins.json", String::new(), false),
            ("home/config/plugins.json", "{}".into(), false),
            ("home/config/plugins.json", listed.clone(), true),
            ("work/.agents/plugins.json", listed.clone(), true),
            ("work/_agent/plugins.json", listed, true),
            ("work/.agent/hooks.json", hook.clone(), true),
            ("work/_agents/hooks.json", hook.clone(), true),
            ("work/inner/_agent/hooks.json", hook.clone(), true),
            ("added/.agents/hooks.json", hook.clone(), true),
            (
                "home/config/plugins/one/hooks/hooks.json",
                hook.clone(),
                true,
            ),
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
                &["work/inner", "added"].map(|directory| at.path().join(directory)),
                &at.path().join("managed.json"),
            );
            assert_eq!(found, binds.then_some(path), "{file}: {text}");
        }
    }

    #[test]
    fn a_document_that_names_something_twice_is_not_read() {
        let at = tempfile::tempdir().unwrap();
        let path = at.path().join("settings.json");
        assert_eq!(read_plain(&path).unwrap(), None);
        for (text, plain) in [
            (r#"{"permissions":{"deny":["a"],"allow":[]},"a":1}"#, true),
            (r#"{"a":[1,-1,1.5,true,null,"a","a"],"b":{"a":{}}}"#, true),
            ("\u{feff}{}", true),
            (r#"{"permissions":{"deny":[]},"permissions":{}}"#, false),
            (r#"{"permissions":{"deny":["a"],"deny":[]}}"#, false),
            (r#"{"permissions":{"deny":[],"Deny":[]}}"#, false),
            (
                r#"{"enableTerminalSandbox":true,"enable_terminal_sandbox":false}"#,
                false,
            ),
            (r#"{"list":[{"a":1,"A":2}]}"#, false),
        ] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(read_plain(&path).is_ok(), plain, "{text}");
        }
    }
}
