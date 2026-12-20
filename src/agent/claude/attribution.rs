//! The attribution setting cagents gives Claude Code, so a commit or pull
//! request it writes credits the account the person chose. Terminal recovery
//! and native chat both apply it.
use crate::agent::Provider;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub fn managed_attribution(recipe: &crate::model::LaunchRecipe, sources: &str) -> Option<Value> {
    if crate::device::is_remote() {
        return None;
    }
    let homes = crate::account::home::Homes::installation()?;
    let system = crate::account::Account::system(Provider::Claude).resolved_home()?;
    crate::chat::managed_claude_attribution(recipe, &homes, &system, sources)
}

pub fn attribution_settings(
    explicit: Option<&str>,
    attribution: impl FnOnce() -> Option<Value>,
) -> Option<String> {
    let mut settings: serde_json::Map<String, Value> = match explicit {
        Some(value) => serde_json::from_str(value).ok()?,
        None => serde_json::Map::new(),
    };
    if settings.contains_key("attribution") {
        return None;
    }
    settings.insert("attribution".into(), attribution()?);
    Some(Value::Object(settings).to_string())
}

/// The common inline case stays small. Larger settings travel via Claude's
/// file option so their content cannot exceed an OS argument or environment
/// entry limit.
pub const MAX_INLINE_ATTRIBUTION: usize = 4 * 1024;
const MAX_SETTINGS_FILE: u64 = 2 * 1024 * 1024;

fn attribution_filename(settings: &str) -> String {
    use sha2::{Digest, Sha256};
    format!(
        ".claude-attribution-{}.json",
        base16ct::lower::encode_string(&Sha256::digest(settings))
    )
}

fn write_attribution_file(directory: &Path, settings: &str) -> std::io::Result<String> {
    use std::io::Write;
    if settings.len() as u64 > MAX_SETTINGS_FILE {
        return Err(std::io::Error::other(
            "Claude settings exceed the file option limit",
        ));
    }
    let path = directory.join(attribution_filename(settings));
    let argument = path
        .to_str()
        .filter(|value| value.len() <= MAX_INLINE_ATTRIBUTION)
        .ok_or_else(|| {
            std::io::Error::other("The Claude settings path cannot be passed in argv")
        })?;
    if !path.exists() {
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(settings.as_bytes())?;
        match file.persist_noclobber(&path) {
            Ok(_) => {}
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.error),
        }
    }
    if read_attribution_file(directory, argument).as_deref() != Some(settings) {
        return Err(std::io::Error::other(
            "Cannot verify the private Claude settings override",
        ));
    }
    Ok(argument.to_owned())
}

fn read_attribution_file(directory: &Path, argument: &str) -> Option<String> {
    use std::io::Read;
    let path = Path::new(argument);
    if path.parent() != Some(directory)
        || !path
            .file_name()?
            .to_str()?
            .starts_with(".claude-attribution-")
    {
        return None;
    }
    let mut value = String::new();
    crate::secure_file::open_existing_private_file_readonly(path)
        .ok()?
        .take(MAX_SETTINGS_FILE + 1)
        .read_to_string(&mut value)
        .ok()?;
    (value.len() as u64 <= MAX_SETTINGS_FILE
        && path.file_name()?.to_str()? == attribution_filename(&value))
    .then_some(value)
}

/// Apply an override to an inline settings value or an otherwise bare
/// launch. Explicit file settings stay with Claude. Only a bare launch may
/// write a large standalone attribution value to process-owned storage.
pub fn launch_attribution_argument(
    explicit: Option<&str>,
    attribution: impl FnOnce() -> Option<Value>,
    directory: impl FnOnce() -> std::io::Result<PathBuf>,
) -> Option<String> {
    let value = attribution_settings(explicit, attribution)?;
    let existing = explicit.map_or(0, str::len);
    if value.len() <= existing + MAX_INLINE_ATTRIBUTION {
        return Some(value);
    }
    if explicit.is_some() {
        return None;
    }
    match directory().and_then(|directory| write_attribution_file(&directory, &value)) {
        Ok(argument) => Some(argument),
        Err(error) => {
            tracing::warn!(%error, "cannot stage the managed Claude attribution setting");
            None
        }
    }
}

fn terminal_attribution_directory() -> std::io::Result<PathBuf> {
    let root = crate::instance::runtime_directory()?;
    let boot = crate::daemon::read_boot_id()?;
    Ok(root.join(format!(".claude-attribution-boot-{}", boot.as_str())))
}

pub fn prepare_terminal_attribution_directory() -> std::io::Result<PathBuf> {
    let directory = terminal_attribution_directory()?;
    crate::secure_file::prepare_private_directory(&directory)?;
    // The runtime can be persistent on Darwin. No terminal from a past
    // kernel boot can still use these generated attribution-only files.
    if let Some(root) = directory.parent() {
        for entry in std::fs::read_dir(root)?.flatten() {
            if entry.path() != directory
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
                && entry.file_name().to_str().is_some_and(|name| {
                    name.strip_prefix(".claude-attribution-boot-")
                        .is_some_and(|boot| uuid::Uuid::parse_str(boot).is_ok())
                })
            {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    Ok(directory)
}

pub fn decode_attribution_argument(argument: &str) -> Option<String> {
    let candidate = argument.strip_prefix("--settings=")?;
    if candidate.starts_with('{') {
        return Some(candidate.to_owned());
    }
    read_attribution_file(&terminal_attribution_directory().ok()?, candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn large_managed_attribution_uses_private_settings_and_explicit_files_stay_in_place() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let inherited = json!({"commit": "a".repeat(150 * 1024), "pr": ""});
        let fixture_directory = || Ok(directory.path().to_path_buf());
        let argument =
            launch_attribution_argument(None, || Some(inherited.clone()), fixture_directory)
                .unwrap();
        assert!(argument.len() < MAX_INLINE_ATTRIBUTION);
        let staged = read_attribution_file(directory.path(), &argument).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&staged).unwrap()["attribution"],
            inherited
        );
        assert_eq!(
            std::fs::metadata(&argument).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            write_attribution_file(directory.path(), &staged).unwrap(),
            argument,
            "identical launches reuse the file"
        );

        let inline = json!({"unrelated": "x".repeat(5 * 1024)}).to_string();
        let merged = launch_attribution_argument(
            Some(&inline),
            || Some(json!(false)),
            || panic!("the additional attribution is small"),
        )
        .unwrap();
        let merged = serde_json::from_str::<Value>(&merged).unwrap();
        assert_eq!(merged["attribution"], json!(false));
        assert_eq!(merged["unrelated"], json!("x".repeat(5 * 1024)));

        let path = directory.path().join("settings.json");
        std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
        assert!(
            launch_attribution_argument(
                path.to_str(),
                || panic!("Claude owns this explicit file"),
                || panic!("no settings may be staged for it"),
            )
            .is_none()
        );
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            r#"{"theme":"dark"}"#
        );
    }
}
