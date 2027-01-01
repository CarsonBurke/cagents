//! The permission mode a Claude or Codex draft starts in, read from the
//! provider's configuration on this machine before the provider runs.
use std::path::{Path, PathBuf};

use cagents::{
    agent::Provider,
    chat::{
        claude_configured_default_mode,
        draft_permission::{
            CODEX_REQUIREMENTS, CodexRecipePolicy, PermissionPreview, codex_allowlist, codex_mode,
            codex_recipe_policy, recipe_permission_mode,
        },
    },
    model::LaunchRecipe,
    settings::AppSettings,
};

use super::{Asked, Place, codex, codex_starts_in, off, off_around, own_settings};

/// The mode the provider's own configuration starts `recipe` in, for a launch
/// whose arguments leave it to that configuration
/// ([`PermissionPreview::ReadConfig`]); `None` when it can't be told before the
/// provider reports it. Claude's defaults to manual. Antigravity's is read
/// from its accounts, and other providers name theirs on the command line.
///
/// Where the project is off in cagents, Codex's answer about it doesn't count.
/// Only modes that a configuration chooses are said there, as far as what the
/// project forbids leaves them.
pub fn configured(recipe: &LaunchRecipe, provider: Provider) -> Option<String> {
    let settings = (provider == Provider::Codex).then(own_settings).flatten();
    configured_with(recipe, provider, settings.as_ref())
}

fn configured_with(
    recipe: &LaunchRecipe,
    provider: Provider,
    settings: Option<&AppSettings>,
) -> Option<String> {
    match provider {
        Provider::Claude => {
            claude_configured_default_mode(recipe).or_else(|| Some("manual".into()))
        }
        Provider::Codex => {
            codex_draft_permission_mode(recipe, Path::new(CODEX_REQUIREMENTS), settings)
        }
        Provider::Antigravity
        | Provider::Muse
        | Provider::Omp
        | Provider::OpenCode
        | Provider::Vibe => None,
    }
}

/// The mode a Claude or Codex draft starts in, from its launch and, where
/// that leaves it to them, the provider's files on this machine.
pub fn draft(recipe: &LaunchRecipe, provider: Provider) -> Option<String> {
    match recipe_permission_mode(recipe, provider) {
        PermissionPreview::Known(mode) => mode,
        PermissionPreview::ReadConfig => configured(recipe, provider),
    }
}

/// [`draft`], by cagents' `settings` as they were already read.
pub fn draft_with(
    recipe: &LaunchRecipe,
    provider: Provider,
    settings: &AppSettings,
) -> Option<String> {
    match recipe_permission_mode(recipe, provider) {
        PermissionPreview::Known(mode) => mode,
        PermissionPreview::ReadConfig => configured_with(recipe, provider, Some(settings)),
    }
}

/// Preview the launch policy without changing the CLI's configuration. Once
/// connected, the thread's own reported policy replaces this preview.
/// `settings` are cagents' own. Where they can't be read, any project may be
/// off.
fn codex_draft_permission_mode(
    recipe: &LaunchRecipe,
    requirements_file: &Path,
    settings: Option<&AppSettings>,
) -> Option<String> {
    let (explicit_approval, explicit_sandbox) = match codex_recipe_policy(recipe) {
        CodexRecipePolicy::Known(mode) => return mode,
        CodexRecipePolicy::Config { approval, sandbox } => (approval, sandbox),
    };
    let environment = |name: &str| {
        (!recipe.unset_environment.iter().any(|unset| unset == name))
            .then(|| {
                recipe
                    .environment
                    .get(name)
                    .cloned()
                    .or_else(|| std::env::var(name).ok())
            })
            .flatten()
    };
    let root = environment("CODEX_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| environment("HOME").map(|home| PathBuf::from(home).join(".codex")));
    let root = root.map(|root| {
        if root.is_absolute() {
            root
        } else {
            recipe.working_directory.join(root)
        }
    })?;
    // The files that configure Codex, the strongest first. One that can't be
    // read may choose anything.
    let system = requirements_file.parent()?;
    let configurations = [
        system.join("managed_config.toml"),
        root.join("config.toml"),
        system.join("config.toml"),
    ]
    .into_iter()
    .map(|path| codex::table(&path).ok())
    .collect::<Option<Vec<_>>>()?;
    let managed = configurations.first()?;
    if configurations.iter().any(|configuration| {
        ["profile", "default_permissions", "permissions"]
            .iter()
            .any(|key| configuration.contains_key(*key))
    }) {
        return None;
    }
    // The administrator's choice also limits what a launch may ask for.
    if [
        ("approval_policy", explicit_approval),
        ("sandbox_mode", explicit_sandbox),
    ]
    .into_iter()
    .any(|(key, explicit)| {
        explicit.is_some()
            && managed
                .get(key)
                .is_some_and(|required| required.as_str() != explicit)
    }) {
        return None;
    }
    let user_home = environment("HOME").map(PathBuf::from);
    let user_config = std::fs::canonicalize(root.join("config.toml")).ok();
    for directory in recipe.working_directory.ancestors() {
        if user_home.as_deref() == Some(directory) {
            break;
        }
        let path = directory.join(".codex/config.toml");
        // The account's own config can also be an ancestor of cwd. It
        // remains a user layer rather than a second project layer.
        if user_config.is_some() && std::fs::canonicalize(&path).ok() == user_config {
            continue;
        }
        if let Ok(contents) = std::fs::read_to_string(path) {
            let project = contents.parse::<toml::Table>().ok()?;
            if [
                "approval_policy",
                "sandbox_mode",
                "default_permissions",
                "permissions",
            ]
            .iter()
            .any(|key| project.contains_key(*key))
            {
                // Trust decides whether Codex loads this layer. Wait
                // for its authoritative thread policy rather than guess.
                return None;
            }
        }
    }
    let requirements = codex::table(requirements_file).ok()?;
    if requirements.contains_key("allowed_permission_profiles") {
        // Managed profiles select their own sandbox even when legacy limits
        // are also present. The provider reports the effective policy.
        return None;
    }
    let sandbox_modes = codex_allowlist(&requirements, "allowed_sandbox_modes");
    if sandbox_modes.is_some_and(|allowed| !allows(allowed, "read-only")) {
        return None;
    }
    let configured = |key: &str| {
        configurations
            .iter()
            .find_map(|configuration| configuration.get(key))
    };
    let approval =
        explicit_approval.or_else(|| configured("approval_policy").and_then(toml::Value::as_str));
    let sandbox =
        explicit_sandbox.or_else(|| configured("sandbox_mode").and_then(toml::Value::as_str));
    let recipe = {
        let mut recipe = recipe.clone();
        recipe.unset_environment.remove("CODEX_HOME");
        recipe
            .environment
            .insert("CODEX_HOME".into(), root.to_str()?.to_owned());
        recipe
    };
    let off = match settings {
        Some(settings) => {
            let home = recipe.environment.get("HOME").map(Path::new);
            off_around(&recipe.working_directory, home, settings)
        }
        None => Some(Place::alone(&recipe.working_directory, None)?),
    };
    // What the start itself sends, or Codex goes by, where nothing chooses.
    // The daemon settles that by itself for a project that is off, so nothing
    // may be named for the chat there that nobody chose.
    let starts_in = if off.is_none() && (approval.is_none() || sandbox.is_none()) {
        codex_starts_in(&recipe, system)
    } else {
        Default::default()
    };
    let approval = codex_configured_policy(
        explicit_approval,
        approval.or_else(|| starts_in.get("approvalPolicy").copied()),
        codex_allowlist(&requirements, "allowed_approval_policies"),
        |allowed| allowed.first().and_then(toml::Value::as_str),
    );
    let sandbox = codex_configured_policy(
        explicit_sandbox,
        sandbox.or_else(|| starts_in.get("sandbox").copied()),
        sandbox_modes,
        |_| Some("read-only"),
    );
    let Some(place) = off else {
        return codex_mode(approval, sandbox);
    };
    // What the project forbids still holds, in place of a looser choice.
    let (trust, _) = off::codex_off(
        &recipe,
        &place,
        Asked::Both,
        settings.is_none(),
        None,
        system,
    );
    let held = |choice: &codex::Choice, mode: &str| {
        let limit = trust.limits.get(choice.setting).copied();
        limit.filter(|limit| choice.rank(limit) < choice.rank(mode))
    };
    let approval = approval.map(|mode| held(&codex::APPROVAL, mode).unwrap_or(mode));
    let sandbox = sandbox.map(|mode| held(&codex::SANDBOX, mode).unwrap_or(mode));
    codex_mode(approval, sandbox)
}

fn codex_configured_policy<'a>(
    explicit: Option<&'a str>,
    configured: Option<&'a str>,
    allowed: Option<&'a [toml::Value]>,
    fallback: impl FnOnce(&'a [toml::Value]) -> Option<&'a str>,
) -> Option<&'a str> {
    let mode = explicit.or(configured);
    let Some(allowed) = allowed else {
        return mode;
    };
    match mode {
        Some(mode) if allows(allowed, mode) => Some(mode),
        // Policy chooses a fallback for provider configuration. An explicit
        // flag still belongs to the user and can be refused by the provider.
        Some(_) if explicit.is_none() => fallback(allowed),
        // A single permitted value is certain even where nothing says what
        // the provider would start in.
        None if allowed.len() == 1 => allowed[0].as_str(),
        _ => None,
    }
}

fn allows(allowed: &[toml::Value], mode: &str) -> bool {
    allowed.iter().any(|value| value.as_str() == Some(mode))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Fixture;
    use std::fs;

    /// The preview where the person answered cagents nothing.
    fn codex_draft_permission_mode(recipe: &LaunchRecipe, requirements: &Path) -> Option<String> {
        super::codex_draft_permission_mode(recipe, requirements, Some(&AppSettings::default()))
    }

    #[test]
    fn codex_previews_the_default_pair_required_by_policy() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().join("account");
        let project = fixture.path().join("project");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&project).unwrap();
        fs::write(
            home.join("config.toml"),
            "approval_policy = 'never'\nsandbox_mode = 'danger-full-access'",
        )
        .unwrap();
        let requirements = fixture.path().join("requirements.toml");
        fs::write(
            &requirements,
            "allowed_approval_policies = ['on-request', 'untrusted']\nallowed_sandbox_modes = ['read-only', 'workspace-write']",
        )
        .unwrap();
        let mut recipe = LaunchRecipe {
            program: "codex".into(),
            arguments: Vec::new(),
            working_directory: project,
            environment: [("CODEX_HOME".into(), home.display().to_string())].into(),
            unset_environment: Default::default(),
        };
        assert_eq!(
            codex_draft_permission_mode(&recipe, &requirements).as_deref(),
            Some("readOnly")
        );
        fs::write(
            &requirements,
            "allowed_approval_policies = ['on-request', 'untrusted']\n\
             allowed_sandbox_modes = ['read-only', 'workspace-write']\n\
             [allowed_permission_profiles]\n\
             ':read-only' = true\n\
             ':workspace' = true",
        )
        .unwrap();
        assert_eq!(codex_draft_permission_mode(&recipe, &requirements), None);

        fs::write(
            &requirements,
            "allowed_approval_policies = ['on-request', 'untrusted']\nallowed_sandbox_modes = ['read-only', 'workspace-write']",
        )
        .unwrap();
        recipe.arguments = vec!["--sandbox".into(), "danger-full-access".into()];
        assert_eq!(codex_draft_permission_mode(&recipe, &requirements), None);

        recipe.arguments.clear();
        fs::write(home.join("config.toml"), "approval_policy = 'on-request'").unwrap();
        assert_eq!(
            codex_draft_permission_mode(&recipe, &requirements).as_deref(),
            Some("readOnly")
        );
        fs::write(home.join("config.toml"), "sandbox_mode = 'read-only'").unwrap();
        assert_eq!(
            codex_draft_permission_mode(&recipe, &requirements).as_deref(),
            Some("readOnly")
        );

        fs::write(
            &requirements,
            "allowed_approval_policies = ['on-request']\nallowed_sandbox_modes = ['read-only']",
        )
        .unwrap();
        assert_eq!(
            codex_draft_permission_mode(&recipe, &requirements).as_deref(),
            Some("readOnly")
        );

        fs::write(&requirements, "allowed_sandbox_modes = ['workspace-write']").unwrap();
        assert_eq!(codex_draft_permission_mode(&recipe, &requirements), None);
    }

    /// A launch or configuration that pairs a policy and sandbox no named
    /// mode does previews as that pair, which the thread then reports.
    #[test]
    fn codex_previews_a_pair_that_names_no_mode() {
        let fixture = tempfile::tempdir().unwrap();
        let requirements = fixture.path().join("requirements.toml");
        fs::write(
            fixture.path().join("config.toml"),
            "approval_policy = 'untrusted'\nsandbox_mode = 'workspace-write'",
        )
        .unwrap();
        let mut recipe = LaunchRecipe {
            program: "codex".into(),
            arguments: vec![
                "-a".into(),
                "never".into(),
                "--sandbox=workspace-write".into(),
            ],
            working_directory: fixture.path().into(),
            environment: [("CODEX_HOME".into(), fixture.path().display().to_string())].into(),
            unset_environment: Default::default(),
        };
        assert_eq!(
            codex_draft_permission_mode(&recipe, &requirements).as_deref(),
            Some("never/workspace-write")
        );
        recipe.arguments.clear();
        assert_eq!(
            codex_draft_permission_mode(&recipe, &requirements).as_deref(),
            Some("untrusted/workspace-write")
        );
        recipe.arguments = vec![
            "-a".into(),
            "sometimes".into(),
            "-s".into(),
            "read-only".into(),
        ];
        assert_eq!(codex_draft_permission_mode(&recipe, &requirements), None);
    }

    /// A draft that nothing chooses a mode for says what its start sends, and
    /// what Codex goes by in a project the person answered it about.
    #[test]
    fn codex_previews_what_an_unset_chat_starts_in() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(fixture.path()).unwrap();
        let (home, project, system) = (root.join("home"), root.join("project"), root.join("etc"));
        for directory in [&home, &project, &system] {
            fs::create_dir(directory).unwrap();
        }
        let config = home.join("config.toml");
        let requirements = system.join("requirements.toml");
        let recipe = LaunchRecipe {
            program: "codex".into(),
            arguments: Vec::new(),
            working_directory: project.clone(),
            environment: [("CODEX_HOME".into(), home.display().to_string())].into(),
            unset_environment: Default::default(),
        };
        let shown = |recipe: &LaunchRecipe| codex_draft_permission_mode(recipe, &requirements);
        assert_eq!(shown(&recipe).as_deref(), Some("readOnly"));

        for (settings, expected) in [
            ("approval_policy = 'never'", "never/read-only"),
            ("sandbox_mode = 'workspace-write'", "workspaceWrite"),
        ] {
            fs::write(&config, settings).unwrap();
            assert_eq!(shown(&recipe).as_deref(), Some(expected), "{settings}");
        }
        for (level, expected) in [
            ("trusted", Some("workspaceWrite")),
            ("untrusted", Some("untrusted/workspace-write")),
            ("unheard-of", None),
        ] {
            fs::write(
                &config,
                format!("[projects.{project:?}]\ntrust_level = '{level}'\n"),
            )
            .unwrap();
            assert_eq!(shown(&recipe).as_deref(), expected, "{level}");
        }
        // What a launch names stands beside it.
        let mut half = recipe.clone();
        half.arguments = vec!["--sandbox".into(), "read-only".into()];
        fs::write(
            &config,
            format!("[projects.{project:?}]\ntrust_level = 'trusted'\n"),
        )
        .unwrap();
        assert_eq!(shown(&half).as_deref(), Some("readOnly"));

        // An unreadable file may say anything.
        fs::write(&config, "sandbox_mode = ").unwrap();
        assert_eq!(shown(&recipe), None);
    }

    /// What the administrator chose is said, over the person's own choice
    /// where Codex has it that way round.
    #[test]
    fn codex_previews_what_the_computer_is_set_to() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().join("home");
        let system = fixture.path().join("etc");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&system).unwrap();
        let requirements = system.join("requirements.toml");
        let mut recipe = LaunchRecipe {
            program: "codex".into(),
            arguments: Vec::new(),
            working_directory: fixture.path().into(),
            environment: [("CODEX_HOME".into(), home.display().to_string())].into(),
            unset_environment: Default::default(),
        };
        let shown = |recipe: &LaunchRecipe| codex_draft_permission_mode(recipe, &requirements);
        fs::write(
            system.join("config.toml"),
            "sandbox_mode = 'danger-full-access'",
        )
        .unwrap();
        assert_eq!(
            shown(&recipe).as_deref(),
            Some("on-request/danger-full-access")
        );
        fs::write(home.join("config.toml"), "sandbox_mode = 'read-only'").unwrap();
        assert_eq!(shown(&recipe).as_deref(), Some("readOnly"));
        fs::write(
            system.join("managed_config.toml"),
            "sandbox_mode = 'workspace-write'",
        )
        .unwrap();
        assert_eq!(shown(&recipe).as_deref(), Some("workspaceWrite"));
        recipe.arguments = vec!["--sandbox=read-only".into()];
        assert_eq!(shown(&recipe), None);
        recipe.arguments.clear();
        fs::write(system.join("managed_config.toml"), "sandbox_mode = ").unwrap();
        assert_eq!(shown(&recipe), None);
        fs::remove_file(system.join("managed_config.toml")).unwrap();
        fs::write(&requirements, "allowed_sandbox_modes = ").unwrap();
        assert_eq!(shown(&recipe), None);
    }

    /// A project that is off in cagents starts in what the daemon settles for
    /// it. Nothing Codex would go by elsewhere is said to be the draft's mode,
    /// as a start that named it could allow more, or be refused as another.
    #[test]
    fn codex_previews_no_default_for_a_project_that_is_off() {
        let fixture = Fixture::new();
        fixture.write("project/src/main.rs", "");
        fixture.write("project/.codex/rules/default.rules", "");
        let mut recipe = fixture.recipe("project/src", &[]);
        recipe.environment.insert(
            "CODEX_HOME".into(),
            fixture.path("home/.codex").display().to_string(),
        );
        let requirements = fixture.path("etc/requirements.toml");
        let project = fixture.path("project");
        let mut settings = AppSettings::default();
        let shown = |settings: Option<&AppSettings>| {
            super::codex_draft_permission_mode(&recipe, &requirements, settings)
        };
        let trusted = format!("[projects.{project:?}]\ntrust_level = 'trusted'\n");
        for (config, on) in [("", "readOnly"), (trusted.as_str(), "workspaceWrite")] {
            fixture.write("home/.codex/config.toml", config);
            settings.project_trust.clear();
            assert_eq!(shown(Some(&settings)).as_deref(), Some(on), "{config}");
            let folder = project.join(".git").to_string_lossy().into_owned();
            settings.project_trust.insert(folder, false);
            assert_eq!(shown(Some(&settings)), None, "{config}");
            // Settings that can't be read may have turned it off.
            assert_eq!(shown(None), None, "{config}");
        }

        // What a configuration chooses is said as the project's rules, which
        // don't apply while it is off, leave it.
        for (config, held) in [
            (
                "approval_policy = 'on-request'\nsandbox_mode = 'read-only'",
                "untrusted/read-only",
            ),
            (
                "approval_policy = 'never'\nsandbox_mode = 'workspace-write'",
                "untrusted/workspace-write",
            ),
        ] {
            fixture.write("home/.codex/config.toml", config);
            assert_eq!(shown(Some(&settings)).as_deref(), Some(held), "{config}");
        }
    }
}
