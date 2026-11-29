//! Read the standalone updater's global settings without starting OMP or
//! opening its writable agent database.

use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use yaml_rust::{Yaml, YamlLoader};

const CONFIG_LIMIT: u64 = 1024 * 1024;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Policy {
    automatic: bool,
    canary: bool,
}

impl Policy {
    pub fn read(automatic: bool) -> Result<Self, String> {
        let home =
            directories::BaseDirs::new().ok_or("Cannot locate the Oh My Pi configuration")?;
        Self::read_at(home.home_dir(), &|name| std::env::var_os(name), automatic)
    }

    fn read_at(
        home: &Path,
        environment: &dyn Fn(&str) -> Option<OsString>,
        automatic: bool,
    ) -> Result<Self, String> {
        let present = |name| environment(name).is_some_and(|value| !value.is_empty());
        for name in [
            "PI_BUILD_URL",
            "PI_CONFIG_DIR",
            "PI_CODING_AGENT_DIR",
            "PI_CONFIG_FILES",
        ] {
            if present(name) {
                return Err(format!(
                    "Managed Oh My Pi needs the default update configuration ({name} is set)"
                ));
            }
        }
        let profile = environment("OMP_PROFILE").or_else(|| environment("PI_PROFILE"));
        if profile.is_some_and(|profile| {
            !profile
                .to_str()
                .is_some_and(|name| matches!(name.trim(), "" | "default"))
        }) {
            return Err("Managed Oh My Pi needs the default profile".into());
        }
        let root = home.join(".omp");
        let agent = root.join("agent");
        // Dotenv can select another profile, config root or build origin.
        for base in [home, root.as_path(), agent.as_path()] {
            if exists(&base.join(".env"))? {
                return Err("Managed Oh My Pi cannot verify dotenv update overrides".into());
            }
        }
        // A single binary serves all profiles. With any other known scope,
        // only the user's explicit manual update may change that selection.
        if automatic {
            let profiles = root.join("profiles");
            match fs::read_dir(&profiles) {
                Ok(mut entries) => {
                    if entries.next().is_some() {
                        return Err(
                            "Oh My Pi automatic updates need a single default profile".into()
                        );
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!("Cannot inspect {}: {error}", profiles.display()));
                }
            }
        }
        for file in ["config.yml", "config.yaml", "settings.json"] {
            if exists(&root.join(file))? {
                return Err("Managed Oh My Pi cannot verify home-project update overrides".into());
            }
        }
        for file in ["config.yml", "config.yaml"] {
            if let Some(policy) = read_yaml(&agent.join(file))? {
                return Ok(policy);
            }
        }
        let home = home
            .to_str()
            .ok_or("Cannot resolve the Oh My Pi settings database")?;
        let xdg = environment("XDG_DATA_HOME")
            .filter(|value| !value.is_empty())
            .map(|value| {
                value
                    .into_string()
                    .ok()
                    .filter(|path| Path::new(path).is_absolute())
                    .ok_or("Cannot resolve Oh My Pi settings with this XDG_DATA_HOME")
            })
            .transpose()?;
        let database = crate::account::omp::database(&|name| match name {
            "HOME" => Some(home.into()),
            "XDG_DATA_HOME" => xdg.clone(),
            _ => None,
        })
        .ok_or("Cannot resolve the Oh My Pi settings database")?;
        if exists(&agent.join("settings.json"))?
            || crate::account::omp::has_legacy_settings(&database)?
        {
            return Err("Open Oh My Pi to migrate its legacy settings, or explicitly select the stable channel with `omp config set update.channel stable`".into());
        }
        Ok(Self::default())
    }

    pub fn allows(&self, automatic: bool) -> Result<(), &'static str> {
        if self.canary {
            return Err(
                "Oh My Pi is set to the canary channel. Managed updates support stable releases",
            );
        }
        if automatic && !self.automatic {
            return Err("Oh My Pi automatic updates are disabled");
        }
        Ok(())
    }

    fn parse(text: &str) -> Result<Self, &'static str> {
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        let docs = YamlLoader::load_from_str(text).map_err(|_| "Invalid YAML")?;
        let doc = match docs.as_slice() {
            [] => return Ok(Self::default()),
            [doc] if doc.is_null() => return Ok(Self::default()),
            [doc] => doc,
            _ => return Err("Expected one YAML document"),
        };
        let root = doc.as_hash().ok_or("Expected a settings mapping")?;
        let update = &doc["update"];
        if root.contains_key(&Yaml::String("<<".into()))
            || update
                .as_hash()
                .is_some_and(|map| map.contains_key(&Yaml::String("<<".into())))
        {
            return Err("Managed Oh My Pi cannot verify YAML merge keys in update settings");
        }
        if !matches!(update, Yaml::Hash(_) | Yaml::Null | Yaml::BadValue) {
            return Err("Invalid Oh My Pi update settings");
        }
        // Resolve only values whose meaning is unambiguous across the
        // provider's supported nested and dotted settings forms.
        let field = |key| {
            let dotted = Yaml::String(format!("update.{key}"));
            let nested = &update[key];
            match root.get(&dotted) {
                None => Ok(nested),
                Some(value) if matches!(nested, Yaml::BadValue | Yaml::Null) || nested == value => {
                    Ok(value)
                }
                Some(_) => Err("Conflicting Oh My Pi update settings"),
            }
        };
        let automatic = match field("auto")? {
            Yaml::Boolean(value) => *value,
            Yaml::BadValue | Yaml::Null => false,
            _ => return Err("Invalid Oh My Pi update.auto setting"),
        };
        let canary = match field("channel")? {
            Yaml::BadValue | Yaml::Null => false,
            Yaml::String(value) if value == "stable" => false,
            Yaml::String(value) if value == "canary" => true,
            _ => return Err("Unknown Oh My Pi update channel"),
        };
        Ok(Self { automatic, canary })
    }
}

fn exists(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("Cannot inspect {}: {error}", path.display())),
    }
}

fn read_yaml(path: &Path) -> Result<Option<Policy>, String> {
    let describe = |error: io::Error| format!("Cannot read {}: {error}", path.display());
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(describe(error)),
    };
    if !file.metadata().map_err(describe)?.is_file() {
        return Err(format!("{} is not a regular settings file", path.display()));
    }
    let mut text = String::new();
    file.take(CONFIG_LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(describe)?;
    if text.len() as u64 > CONFIG_LIMIT {
        return Err(format!(
            "{} exceeds the settings size limit",
            path.display()
        ));
    }
    Policy::parse(&text)
        .map(Some)
        .map_err(|error| format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_auth_database_only_defers_when_it_has_legacy_settings() {
        let home = tempfile::tempdir().unwrap();
        let agent = home.path().join(".omp/agent");
        fs::create_dir_all(&agent).unwrap();
        let database = rusqlite::Connection::open(agent.join("agent.db")).unwrap();
        database
            .execute_batch(
                "CREATE TABLE auth_credentials (id INTEGER PRIMARY KEY);
             INSERT INTO auth_credentials VALUES (1);
             CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT);",
            )
            .unwrap();
        let read = || {
            Policy::read_at(
                home.path(),
                &|name| (name == "PI_CONFIG_DIR").then(OsString::new),
                false,
            )
        };
        assert!(read().unwrap().allows(false).is_ok());
        database
            .execute(
                "INSERT INTO settings VALUES ('update.channel', ?1)",
                [r#""canary""#],
            )
            .unwrap();
        assert!(read().is_err());
    }

    #[test]
    fn only_explicit_stable_opt_in_enables_the_timer() {
        assert!(Policy::default().allows(true).is_err());
        assert!(Policy::default().allows(false).is_ok());
        assert!(
            Policy::parse("update: {auto: true, channel: stable}")
                .unwrap()
                .allows(true)
                .is_ok()
        );
        assert!(
            Policy::parse("'update.auto': true\n'update.channel': canary")
                .unwrap()
                .allows(false)
                .is_err()
        );
        assert!(Policy::parse("update: {auto: false}\n'update.auto': true").is_err());
        assert!(Policy::parse("update: {auto: true, channel: unknown}").is_err());
    }
}
