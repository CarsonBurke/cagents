//! What every managed home provides of the reader's own; see the
//! [module documentation](super) for why each entry is, or is not, here.
use super::*;

/// Entries of the system home a managed home links to. None of them holds a
/// credential.
pub fn shared_entries(provider: Provider) -> &'static [&'static str] {
    match provider {
        Provider::Claude => &[
            "CLAUDE.md",
            "rules",
            SKILLS,
            "agents",
            "commands",
            "output-styles",
        ],
        Provider::Codex => &[
            "AGENTS.md",
            "AGENTS.override.md",
            CODEX_CONFIG,
            SKILLS,
            "agents",
            "prompts",
            "rules",
        ],
        Provider::Antigravity => &[
            "GEMINI.md",
            "AGENTS.md",
            SKILLS,
            "config/GEMINI.md",
            "config/AGENTS.md",
            "config/rules",
            "config/skills",
        ],
        // None of these have managed homes: Omp brokers its sign-ins in one
        // home, and Muse, OpenCode and Mistral Vibe use their system homes.
        Provider::Omp | Provider::Muse | Provider::OpenCode | Provider::Vibe => &[],
    }
}

const CODEX_CONFIG: &str = "config.toml";
const SKILLS: &str = "skills";
/// Where Antigravity is told of skill folders outside its configuration.
const ANTIGRAVITY_SKILL_LIST: &str = "config/skills.json";

/// Adds to the managed home `key` what it lacks of the reader's own files in
/// `system_home`, which may have been written after the account was made.
/// Also removes dead links to shared skills and skill folders. Returns whether the
/// home passed the ownership and path checks for sharing.
///
/// Codex's `config.toml` is left out: an account without one may have been
/// given a separate configuration, and the shared one can name whom its work
/// is charged to.
pub fn share_missing(homes: &Homes, provider: Provider, key: Uuid, system_home: &Path) -> bool {
    if !homes.is_kept(provider, key) {
        return false;
    }
    link_shared(
        provider,
        system_home,
        &homes.path(provider, key),
        CodexConfig::Copy,
    );
    true
}

/// Links each of `provider`'s shared entries that `system_home` has and
/// `home` does not. Best effort: an entry that cannot be linked leaves the
/// account without it until the next attempt, and is not worth refusing the
/// account over.
pub(super) fn link_shared(
    provider: Provider,
    system_home: &Path,
    home: &Path,
    codex_config: CodexConfig,
) {
    let Ok(system_home) = std::path::absolute(system_home) else {
        return;
    };
    if system_home == home
        || fs::canonicalize(&system_home)
            .is_ok_and(|system| fs::canonicalize(home).is_ok_and(|home| home == system))
    {
        return;
    }
    for name in shared_entries(provider) {
        // Copy is a policy choice, including when the source was absent or
        // changed after seeding. Never fall back to a shared configuration.
        if provider == Provider::Codex && codex_config == CodexConfig::Copy && *name == CODEX_CONFIG
        {
            continue;
        }
        report(home, name, link(&system_home.join(name), home, name));
    }
    match provider {
        Provider::Codex => report(
            home,
            SKILLS,
            link_each_skill(&system_home.join(SKILLS), home, |_| Ok(false)),
        ),
        Provider::Antigravity => report(
            home,
            ANTIGRAVITY_SKILL_LIST,
            list_antigravity_skills(&system_home, home),
        ),
        Provider::Claude | Provider::Omp | Provider::Muse | Provider::OpenCode | Provider::Vibe => {
        }
    }
}

fn report(home: &Path, name: &str, result: io::Result<()>) {
    if let Err(error) = result {
        tracing::warn!(path = %home.join(name).display(), %error,
            "an account lacks one of your own instructions or skills");
    }
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Whether an account at `home` can use `source` through a link: not if it
/// leads nowhere, since the link would count as the account's own from then
/// on, or back into the account, where the link could lead to itself.
pub(crate) fn is_shareable(source: &Path, home: &Path) -> bool {
    fs::canonicalize(source)
        .is_ok_and(|source| fs::canonicalize(home).is_ok_and(|home| !source.starts_with(home)))
}

/// Links `home`'s `name` to `source`, unless there is no such source or the
/// account has something there already.
fn link(source: &Path, home: &Path, name: &str) -> io::Result<()> {
    let destination = home.join(name);
    // Codex's configuration is linked only when an account is made, so one
    // whose target is absent just then, as in dotfiles, is linked all the same.
    let shareable = is_shareable(source, home) || (name == CODEX_CONFIG && exists(source));
    // All three providers can share a whole skills folder here. The
    // nested Antigravity config/skills is handled at launch, with its
    // own check that config is a real directory.
    if !shareable && name == SKILLS {
        return remove_dead_link(&destination, source);
    }
    if !shareable || exists(&destination) || !own_parent(home, name)? {
        return Ok(());
    }
    match std::os::unix::fs::symlink(source, &destination) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

/// Makes the folder of `home` that `name` is in, if it is in one. `false` if
/// that folder is not the account's own, so that nothing is written through
/// a link into somebody else's.
fn own_parent(home: &Path, name: &str) -> io::Result<bool> {
    use std::os::unix::fs::DirBuilderExt;
    let Some(parent) = Path::new(name)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Ok(true);
    };
    let parent = home.join(parent);
    match fs::DirBuilder::new().mode(0o700).create(&parent) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(fs::symlink_metadata(&parent)?.is_dir()),
    }
}

/// Only the exact target we write counts, including its spelling.
fn links_to(link: &Path, source: &Path) -> bool {
    fs::read_link(link).is_ok_and(|target| target.as_os_str() == source.as_os_str())
}

/// Removes `link` if it is the one an account gets to `source`, and there is
/// nothing there any more. The next repair after `source` is back makes it
/// again.
pub(crate) fn remove_dead_link(link: &Path, source: &Path) -> io::Result<()> {
    let absent = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
    // Check the link itself last, after looking up the possibly distant
    // source, to narrow the window for a replacement by the user.
    if !fs::metadata(source).is_err_and(|error| absent(&error)) || !links_to(link, source) {
        return Ok(());
    }
    match fs::remove_file(link) {
        Err(error) if !absent(&error) => Err(error),
        _ => Ok(()),
    }
}

/// Links each skill in `source` into `home`'s own skills folder, where
/// that holds only such links, hidden entries and recognized bundles.
///
/// Codex makes that folder itself, before the reader has any skills, for the
/// ones it brings in `.system`, and Finder leaves a `.DS_Store` in a folder it
/// showed. Neither is a choice of the reader's, so the folder stays and gets
/// theirs one by one. One with anything else in it is the account's own.
///
/// A link to a skill that has since been removed or renamed goes again.
pub(crate) fn link_each_skill(
    source: &Path,
    home: &Path,
    bundled: impl Fn(&Path) -> io::Result<bool>,
) -> io::Result<()> {
    let destination = home.join(SKILLS);
    if !fs::symlink_metadata(&destination).is_ok_and(|metadata| metadata.is_dir()) {
        return Ok(());
    }
    let mut links = Vec::new();
    let hidden = |name: &std::ffi::OsStr| name.as_encoded_bytes().starts_with(b".");
    for entry in fs::read_dir(&destination)? {
        let entry = entry?;
        if hidden(&entry.file_name()) {
            continue;
        }
        let skill = source.join(entry.file_name());
        let path = entry.path();
        if links_to(&path, &skill) {
            links.push((path, skill));
        } else if !bundled(&path)? {
            return Ok(());
        }
    }
    for (link, skill) in links {
        remove_dead_link(&link, &skill)?;
    }
    if !source.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(source)? {
        let skill = entry?.file_name();
        if let Some(skill) = skill.to_str().filter(|_| !hidden(&skill)) {
            link(&source.join(skill), home, &format!("{SKILLS}/{skill}"))?;
        }
    }
    Ok(())
}

/// Tells Antigravity of the reader's skill folders that it only looks for in
/// its default home, by the list it reads such folders from. A folder that
/// does not exist yet is skipped until it does.
///
/// `antigravity-cli/skills` is on the list, and not linked, since Antigravity
/// 1.6.4 moves an entry of that name over `config/skills` when it first
/// starts in a home, which replaces a link there.
fn list_antigravity_skills(system_home: &Path, home: &Path) -> io::Result<()> {
    let destination = home.join(ANTIGRAVITY_SKILL_LIST);
    if exists(&destination) || !own_parent(home, ANTIGRAVITY_SKILL_LIST)? {
        return Ok(());
    }
    let list = serde_json::json!({
        "inherits": [{ "path": system_home.join(ANTIGRAVITY_SKILL_LIST) }],
        "entries": [
            { "path": "~/.agents/skills" },
            { "path": system_home.join("antigravity-cli/skills") },
        ],
    });
    // Complete from the moment it has its name, as Antigravity may be reading,
    // and after a power loss, as it is never written again.
    let mut file = tempfile::NamedTempFile::new_in(destination.parent().unwrap_or(home))?;
    serde_json::to_writer_pretty(&mut file, &list)?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(&destination) {
        Err(error) if error.error.kind() != io::ErrorKind::AlreadyExists => Err(error.error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// What a managed home provides, by provider. A provider with managed
    /// homes needs an arm here, with at least its instructions and skills.
    fn contract(provider: Provider) -> &'static [&'static str] {
        match provider {
            Provider::Claude => &[
                "CLAUDE.md",
                "rules/style.md",
                "skills/solve/SKILL.md",
                "agents/reviewer.md",
                "commands/ship.md",
                "output-styles/terse.md",
            ],
            Provider::Codex => &[
                "AGENTS.md",
                "AGENTS.override.md",
                "config.toml",
                "skills/solve/SKILL.md",
                "agents/reviewer.toml",
                "prompts/ship.md",
                "rules/default.rules",
            ],
            Provider::Antigravity => &[
                "GEMINI.md",
                "AGENTS.md",
                "skills/solve/SKILL.md",
                "config/GEMINI.md",
                "config/AGENTS.md",
                "config/rules/style.md",
                "config/skills/solve/SKILL.md",
            ],
            Provider::Omp | Provider::Muse | Provider::OpenCode | Provider::Vibe => &[],
        }
    }

    /// Files that hold a sign-in, secrets or permissions, or run commands.
    const WITHHELD: &[&str] = &[
        "hooks.json",
        "mcp_config.json",
        "config/hooks.json",
        "config/mcp_config.json",
        "config/config.json",
        "config/projects/one.json",
        "config/plugins/one/plugin.json",
        // An agent can bring its own command policy, MCP servers and hooks,
        // and a workflow may have commands run without asking.
        "config/agents/reviewer.md",
        "config/global_workflows/ship.md",
        "antigravity-cli/settings.json",
        "antigravity-cli/antigravity-oauth-token",
    ];

    #[test]
    fn every_provider_with_managed_homes_provides_the_readers_own_files() {
        for provider in Provider::ALL {
            let contract = contract(provider);
            assert_eq!(
                super::super::super::Account::PROVIDERS.contains(&provider),
                !contract.is_empty(),
                "{provider:?} has managed homes exactly if it provides something in them"
            );
            for file in contract {
                assert!(
                    shared_entries(provider)
                        .iter()
                        .any(|entry| Path::new(file).starts_with(entry)),
                    "{provider:?} does not provide {file}"
                );
            }
            assert_eq!(shared_entries(provider).len(), contract.len());
            if contract.is_empty() {
                continue;
            }
            let directory = tempfile::tempdir().unwrap();
            let system = directory.path().join("system");
            for file in contract.iter().chain(WITHHELD) {
                write(&system.join(file), &format!("reader's {file}"));
            }
            // Codex checks its configuration before it is shared.
            write(&system.join("config.toml"), "model = \"reader's\"\n");
            // An account made before the reader had any of it, and one after.
            let homes = Homes::at(directory.path().join("accounts"));
            let (_, new) = homes.create(provider, Some(&system)).unwrap();
            let (key, old) = homes.create(provider, None).unwrap();
            share_missing(&homes, provider, key, &system);
            for file in contract {
                let read = |home: &Path| fs::read(home.join(file)).ok();
                assert_eq!(read(&new), read(&system), "{provider:?}: new, {file}");
                if *file != CODEX_CONFIG {
                    assert_eq!(read(&old), read(&system), "{provider:?}: old, {file}");
                }
            }
            for file in WITHHELD {
                for home in [&new, &old] {
                    assert!(!home.join(file).exists(), "{provider:?}: {file}");
                }
            }
        }
    }

    #[test]
    fn a_repair_keeps_what_the_account_has_and_follows_what_the_reader_adds() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system");
        write(&system.join("GEMINI.md"), "reader's");
        write(&system.join("config/rules/style.md"), "reader's");
        write(&system.join("skills/solve/SKILL.md"), "reader's");
        let homes = Homes::at(directory.path().join("accounts"));
        let (key, home) = homes.create(Provider::Antigravity, None).unwrap();
        write(&home.join("GEMINI.md"), "account's");
        write(&home.join("config/rules/own.md"), "account's");
        write(&home.join(ANTIGRAVITY_SKILL_LIST), "{}");
        symlink("/nowhere", home.join("skills")).unwrap();
        let repair = || share_missing(&homes, Provider::Antigravity, key, &system);
        repair();
        let read = |name: &str| fs::read_to_string(home.join(name)).unwrap();
        assert_eq!(read("GEMINI.md"), "account's");
        assert!(!home.join("config/rules/style.md").exists());
        assert_eq!(read(ANTIGRAVITY_SKILL_LIST), "{}");
        assert_eq!(
            fs::read_link(home.join("skills")).unwrap(),
            Path::new("/nowhere")
        );
        assert!(!home.join("AGENTS.md").exists());
        write(&system.join("AGENTS.md"), "added later");
        repair();
        assert_eq!(read("AGENTS.md"), "added later");
    }

    #[test]
    fn a_link_that_would_lead_nowhere_or_back_is_not_made() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system");
        fs::create_dir(&system).unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let (key, home) = homes.create(Provider::Codex, None).unwrap();
        let elsewhere = directory.path().join("elsewhere.md");
        write(&home.join("own/one.md"), "account's");
        write(&system.join("skills/solve/SKILL.md"), "solve");
        fs::create_dir(home.join("skills")).unwrap();
        for (target, name) in [
            (elsewhere.as_path(), "AGENTS.md"),
            (&home.join("AGENTS.override.md"), "AGENTS.override.md"),
            (&home.join("own"), "prompts"),
            (&directory.path().join("nowhere"), "skills/gone"),
            (&home.join("own"), "skills/back"),
        ] {
            symlink(target, system.join(name)).unwrap();
        }
        let repair = || share_missing(&homes, Provider::Codex, key, &system);
        repair();
        for name in [
            "AGENTS.md",
            "AGENTS.override.md",
            "prompts",
            "skills/gone",
            "skills/back",
        ] {
            assert!(!exists(&home.join(name)), "{name}");
        }
        assert!(home.join("skills/solve/SKILL.md").is_file());
        write(&elsewhere, "there now");
        repair();
        assert_eq!(fs::read(home.join("AGENTS.md")).unwrap(), b"there now");
    }

    #[test]
    fn nothing_is_written_through_a_linked_configuration_folder() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system");
        write(&system.join("config/GEMINI.md"), "reader's");
        let elsewhere = directory.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let (key, home) = homes.create(Provider::Antigravity, None).unwrap();
        symlink(&elsewhere, home.join("config")).unwrap();
        share_missing(&homes, Provider::Antigravity, key, &system);
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn a_repair_never_chooses_the_shared_codex_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system");
        fs::create_dir(&system).unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let (key, home) = homes
            .create_with_config(Provider::Codex, Some(&system), CodexConfig::Copy)
            .unwrap();
        write(&system.join("config.toml"), "model = \"later\"\n");
        share_missing(&homes, Provider::Codex, key, &system);
        assert!(!exists(&home.join("config.toml")));
    }

    #[test]
    fn a_shared_skills_folder_goes_and_comes_back_with_the_readers() {
        for provider in [Provider::Claude, Provider::Codex, Provider::Antigravity] {
            let directory = tempfile::tempdir().unwrap();
            let system = directory.path().join("system");
            let skills = system.join("skills");
            let away = system.join("away");
            write(&skills.join("solve/SKILL.md"), "solve");
            let homes = Homes::at(directory.path().join("accounts"));
            let (key, home) = homes.create(provider, Some(&system)).unwrap();
            let link = home.join("skills");
            let repair = || share_missing(&homes, provider, key, &system);
            assert_eq!(fs::read_link(&link).unwrap(), skills);
            fs::rename(&skills, &away).unwrap();
            for _ in 0..2 {
                repair();
                assert!(!exists(&link), "{provider:?}");
            }
            fs::rename(&away, &skills).unwrap();
            repair();
            assert_eq!(fs::read_link(&link).unwrap(), skills);
            // Even a dead link to the same place spelled differently is
            // the account's own.
            fs::remove_file(&link).unwrap();
            let own = system.join("./skills");
            symlink(&own, &link).unwrap();
            fs::rename(&skills, &away).unwrap();
            repair();
            assert_eq!(fs::read_link(&link).unwrap().as_os_str(), own.as_os_str());
        }
    }

    #[test]
    fn codex_own_skills_folder_gets_the_readers_skills_until_it_holds_others() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system");
        write(&system.join("skills/solve/SKILL.md"), "solve");
        write(&system.join("skills/.system/x/SKILL.md"), "system");
        let homes = Homes::at(directory.path().join("accounts"));
        let (key, home) = homes.create(Provider::Codex, None).unwrap();
        write(&home.join("skills/.system/x/SKILL.md"), "account");
        write(&home.join("skills/.DS_Store"), "");
        let repair = || share_missing(&homes, Provider::Codex, key, &system);
        repair();
        let read = |name: &str| fs::read_to_string(home.join("skills").join(name)).unwrap();
        assert_eq!(read("solve/SKILL.md"), "solve");
        assert_eq!(read(".system/x/SKILL.md"), "account");
        write(&system.join("skills/review/SKILL.md"), "review");
        repair();
        assert_eq!(read("review/SKILL.md"), "review");
        fs::rename(system.join("skills/review"), system.join("skills/check")).unwrap();
        repair();
        assert_eq!(read("check/SKILL.md"), "review");
        assert!(!exists(&home.join("skills/review")));
        fs::rename(system.join("skills"), system.join("away")).unwrap();
        repair();
        assert!(!exists(&home.join("skills/solve")));
        assert_eq!(read(".system/x/SKILL.md"), "account");
        fs::rename(system.join("away"), system.join("skills")).unwrap();
        repair();
        assert_eq!(read("solve/SKILL.md"), "solve");
        write(&home.join("skills/own/SKILL.md"), "own");
        write(&system.join("skills/late/SKILL.md"), "late");
        fs::remove_dir_all(system.join("skills/check")).unwrap();
        repair();
        assert!(!exists(&home.join("skills/late")));
        // Nothing is removed from a folder that is the account's own either.
        assert!(exists(&home.join("skills/check")));
    }

    #[test]
    fn antigravity_is_told_of_the_skill_folders_outside_its_home() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join(".gemini");
        fs::create_dir(&system).unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let (_, home) = homes.create(Provider::Antigravity, Some(&system)).unwrap();
        let list: serde_json::Value =
            serde_json::from_slice(&fs::read(home.join(ANTIGRAVITY_SKILL_LIST)).unwrap()).unwrap();
        assert_eq!(
            list,
            serde_json::json!({
                "inherits": [{ "path": system.join("config/skills.json") }],
                "entries": [
                    { "path": "~/.agents/skills" },
                    { "path": system.join("antigravity-cli/skills") },
                ],
            })
        );
        assert!(!exists(&home.join("antigravity-cli")));
    }
}
