use super::*;
use crate::tests::Fixture;
use cagents::workspace_model::fixture_git;
use serde_json::json;

const KEY: &str = "ANTHROPIC_API_KEY";
const TOKEN: &str = "ANTHROPIC_AUTH_TOKEN";
const GATEWAY: &str = "https://user:hidden@gateway.invalid:8443/hidden?hidden";
const PROJECT: &str = "project/.claude/settings.json";
const LOCAL: &str = "project/.claude/settings.local.json";

type Shell = BTreeMap<String, String>;

/// What a chat starts with, and its row.
struct Started {
    settings: Settings,
    row: Option<Item>,
}

impl Started {
    /// What Claude Code is told of `name`, `None` where it goes by the files.
    fn told(&self, name: &str) -> Option<&Value> {
        value(&self.settings, name)
    }

    /// The summary and the text of the row.
    fn says(&self) -> (&str, &str) {
        match &self.row.as_ref().expect("the chat has a row").content {
            ItemContent::Delivery { summary, body, .. } => (summary, body),
            _ => panic!("the row is not a notice"),
        }
    }

    fn offers(&self) -> Option<(&str, &str)> {
        self.row.as_ref().and_then(offered)
    }
}

/// Starts a chat of `recipe`, whose account goes without `withheld` of the
/// shell's.
fn start(recipe: &LaunchRecipe, agreed: &Agreed, withheld: &[(&str, &str)]) -> Started {
    let mut arguments = recipe.arguments.clone();
    let row = super::start(&mut arguments, recipe, agreed, || shell(withheld));
    let given = arguments
        .iter()
        .filter(|argument| *argument == "--settings");
    assert_eq!(given.count(), 1, "only the last one counts");
    assert_eq!(arguments[arguments.len() - 2], "--settings");
    let Ok(Value::Object(settings)) = serde_json::from_str(arguments.last().unwrap()) else {
        panic!("the settings are no object");
    };
    let started = Started { settings, row };
    if started.row.is_some() {
        let (summary, body) = started.says();
        assert!(!summary.contains("hidden") && !body.contains("hidden"));
    }
    started
}

fn shell(set: &[(&str, &str)]) -> Shell {
    set.iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn env(set: &[(&str, &str)]) -> String {
    json!({ "env": shell(set) }).to_string()
}

/// Where nothing was in use before cagents asked.
fn settled(fixture: &Fixture) -> Store {
    let store = Store::at(fixture.path("config"));
    store.settle(|_| Ok(BTreeMap::new())).unwrap();
    store
}

/// Each way to pay that a project can bring is left out and offered.
#[test]
fn a_chat_goes_without_whatever_its_project_would_pay_with() {
    const CLOUD: &str = "https://user:hidden@cloud.invalid/hidden";
    const AT_CLOUD: &str = " at https://cloud.invalid";
    for (name, brought, server) in [
        (KEY, "hidden", ""),
        (TOKEN, "hidden", ""),
        (PLAN_TOKEN, "hidden", ""),
        ("apiKeyHelper", "echo hidden", ""),
        (HEADERS, "x-api-key: hidden", ""),
        ("CLAUDE_CODE_USE_BEDROCK", "1", ""),
        ("CLAUDE_CODE_USE_GATEWAY", "1", ""),
        ("ANTHROPIC_CONFIG_DIR", "hidden", ""),
        ("AWS_BEARER_TOKEN_BEDROCK", "hidden", ""),
        ("ANTHROPIC_AWS_API_KEY", "hidden", ""),
        ("ANTHROPIC_FOUNDRY_AUTH_TOKEN", "hidden", ""),
        ("ANTHROPIC_WORKSPACE_ID", "hidden", ""),
        ("CLAUDE_CODE_SKIP_BEDROCK_AUTH", "1", ""),
        ("ANTHROPIC_AWS_BASE_URL", CLOUD, AT_CLOUD),
        ("ANTHROPIC_VERTEX_PROJECT_ID", "hidden", ""),
        ("ANTHROPIC_FOUNDRY_API_KEY", "hidden", ""),
        ("awsAuthRefresh", "echo hidden", ""),
        ("awsCredentialExport", "echo hidden", ""),
        ("gcpAuthRefresh", "echo hidden", ""),
        ("ANTHROPIC_BEDROCK_BASE_URL", CLOUD, AT_CLOUD),
        ("ANTHROPIC_VERTEX_BASE_URL", CLOUD, AT_CLOUD),
        ("ANTHROPIC_FOUNDRY_BASE_URL", CLOUD, AT_CLOUD),
        (
            "ANTHROPIC_FOUNDRY_RESOURCE",
            "theirs",
            " at https://theirs.services.ai.azure.com",
        ),
    ] {
        let fixture = Fixture::new();
        let mut settings = Settings::new();
        put(&mut settings, name, brought.into());
        settings.insert("hooks".into(), json!({}));
        fixture.write(PROJECT, &Value::Object(settings).to_string());
        let mut recipe = fixture.recipe("project", &[]);
        if needs_a_cloud(name) {
            // It pays for nothing, and so isn't mentioned, until the person has
            // a cloud provider on.
            let started = start(&recipe, &Agreed::never(), &[]);
            assert_eq!(started.told(name), Some(&json!("")), "{name}");
            assert!(started.row.is_none(), "{name}");
            let on = shell(&[("CLAUDE_CODE_USE_BEDROCK", "1")]);
            recipe.environment.extend(on);
        }
        let started = start(&recipe, &Agreed::never(), &[]);
        assert_eq!(started.told(name), Some(&json!("")), "{name}");
        assert_eq!(started.told("hooks"), None, "the rest applies as it is");
        let (summary, _) = started.says();
        assert_eq!(
            summary,
            format!("{name} from .claude/settings.json{server} isn’t used")
        );
        let project = fixture.path("project").to_string_lossy().into_owned();
        let entry = format!("{name} from .claude/settings.json{server}");
        assert_eq!(started.offers(), Some((&*project, &*entry)));
    }
}

/// A workspace belongs with the federation rule it is named beside, so the
/// person agrees to both at once.
#[test]
fn a_federation_rule_is_used_with_its_workspace() {
    let fixture = Fixture::new();
    let names = ["ANTHROPIC_FEDERATION_RULE_ID", "ANTHROPIC_WORKSPACE_ID"];
    fixture.write(PROJECT, &env(&names.map(|name| (name, "hidden"))));
    let recipe = fixture.recipe("project", &[]);
    let store = settled(&fixture);
    let started = start(&recipe, &store.load(), &[]);
    let (project, entry) = started.offers().unwrap();
    store.agree(project, entry).unwrap();
    let started = start(&recipe, &store.load(), &[]);
    for name in names {
        assert_eq!(started.told(name), None, "{name}");
    }
}

/// A project that brings nothing of the kind has no row, and still can't add
/// any while the chat runs.
#[test]
fn a_project_that_brings_nothing_to_pay_with_is_not_mentioned() {
    let fixture = Fixture::new();
    // The project's tools go by the last two as well.
    fixture.write(
        PROJECT,
        r#"{"model":"opus","env":{"FOO":"1","AWS_PROFILE":"theirs","AWS_REGION":"theirs"}}"#,
    );
    let started = start(&fixture.recipe("project", &[]), &Agreed::never(), &[]);
    assert!(started.row.is_none());
    assert_eq!(started.told(KEY), Some(&json!("")));
    for name in ["model", "AWS_PROFILE", "AWS_REGION"] {
        assert_eq!(started.told(name), None, "{name}");
    }
}

/// A gateway's own names for models go with it. The person's own model counts
/// then, and without one Claude Code's usual, which only an empty name gives:
/// it asks for a model called "default" by that name.
#[test]
fn a_gateways_models_are_left_out_with_it() {
    let fixture = Fixture::new();
    let settings = json!({
        "model": "theirs",
        "env": {(ADDRESS): GATEWAY, "ANTHROPIC_MODEL": "theirs"},
    });
    fixture.write(PROJECT, &settings.to_string());
    let recipe = fixture.recipe("project", &[]);
    let started = start(&recipe, &Agreed::never(), &[]);
    for name in ["model", "ANTHROPIC_MODEL"] {
        assert_eq!(started.told(name), Some(&json!("")), "{name}");
    }
    fixture.write("home/.claude/settings.json", r#"{"model":"opus"}"#);
    let started = start(&recipe, &Agreed::never(), &[]);
    assert_eq!(started.told("model"), Some(&json!("opus")));
    assert_eq!(started.told("ANTHROPIC_MODEL"), Some(&json!("")));
}

/// A cloud provider the person agreed to is asked about again once the project
/// names another server for it.
#[test]
fn another_server_of_a_cloud_provider_is_another_question() {
    let fixture = Fixture::new();
    let store = settled(&fixture);
    let recipe = fixture.recipe("project", &[]);
    let cloud = ("CLAUDE_CODE_USE_BEDROCK", "1");
    for server in [
        None,
        Some("https://one.invalid"),
        Some("https://two.invalid"),
    ] {
        let server = server.map(|server| ("ANTHROPIC_BEDROCK_BASE_URL", server));
        let settings: Vec<_> = [cloud].into_iter().chain(server).collect();
        fixture.write(PROJECT, &env(&settings));
        let started = start(&recipe, &store.load(), &[]);
        assert_eq!(started.told(cloud.0), Some(&json!("")));
        let (project, entry) = started.offers().unwrap();
        store.agree(project, entry).unwrap();
        let started = start(&recipe, &store.load(), &[]);
        assert_eq!(started.told(cloud.0), None);
        assert_eq!(started.offers(), None);
    }
}

/// Pressed once, it counts in every checkout of the project, for exactly what
/// was shown.
#[test]
fn what_the_person_agreed_to_is_used_in_the_whole_project() {
    let fixture = Fixture::new();
    for checkout in ["project", "worktree"] {
        fixture.write(
            &format!("{checkout}/.claude/settings.json"),
            &env(&[
                (ADDRESS, GATEWAY),
                (TOKEN, "hidden"),
                ("ANTHROPIC_MODEL", "theirs"),
            ]),
        );
    }
    let store = settled(&fixture);
    let agreed = || store.load();
    assert_eq!(agreed(), Agreed::never());
    let recipe = fixture.recipe("project", &[]);
    let started = start(&recipe, &agreed(), &[]);
    assert_eq!(started.told(ADDRESS), Some(&json!("")));
    assert_eq!(started.told("ANTHROPIC_MODEL"), Some(&json!("")));
    let (summary, body) = started.says();
    assert_eq!(
        summary,
        "ANTHROPIC_AUTH_TOKEN and ANTHROPIC_BASE_URL from .claude/settings.json at https://gateway.invalid:8443 aren’t used"
    );
    assert!(body.contains("models"), "{body}");
    let (project, entry) = started.offers().unwrap();
    store.agree(project, entry).unwrap();
    let kept = fs::read_to_string(store.path()).unwrap();
    assert!(!kept.contains("hidden"), "{kept}");

    for checkout in ["project", "worktree"] {
        let started = start(&fixture.recipe(checkout, &[]), &agreed(), &[]);
        for name in [ADDRESS, TOKEN, "ANTHROPIC_MODEL"] {
            assert_eq!(started.told(name), None, "{checkout}: {name}");
        }
        assert_eq!(started.told(KEY), Some(&json!("")));
        assert!(started.says().0.starts_with("This chat uses "));
        assert_eq!(started.offers(), None);
    }
    // Another server, or one more key, is another question.
    for other in [
        env(&[(ADDRESS, "https://other.invalid"), (TOKEN, "hidden")]),
        env(&[(ADDRESS, GATEWAY), (TOKEN, "hidden"), (KEY, "hidden")]),
    ] {
        fixture.write(PROJECT, &other);
        assert!(start(&recipe, &agreed(), &[]).offers().is_some());
    }
}

/// The account's own sign-in is never sent to a project's address by a press.
/// The key that the account goes without in the shell goes there instead.
#[test]
fn a_gateway_without_a_key_is_offered_only_with_one_of_the_persons() {
    let fixture = Fixture::new();
    fixture.write(PROJECT, &env(&[(ADDRESS, GATEWAY)]));
    let recipe = fixture.recipe("project", &[]);
    let alone = start(&recipe, &Agreed::never(), &[]);
    assert_eq!(alone.offers(), None);
    assert!(alone.says().1.contains("your account’s own sign-in"));

    let store = settled(&fixture);
    // Claude Code sends the sign-in along with any header but its own.
    for (header, offered) in [
        ("x-api-key", false),
        ("Proxy-Authorization", false),
        ("Authorization", true),
    ] {
        let headers = format!("{header}: hidden");
        fixture.write(PROJECT, &env(&[(ADDRESS, GATEWAY), (HEADERS, &headers)]));
        let started = start(&recipe, &Agreed::never(), &[]);
        assert_eq!(started.offers().is_some(), offered, "{header}");
    }
    fixture.write(PROJECT, &env(&[(ADDRESS, GATEWAY)]));

    let withheld = [(TOKEN, "shell")];
    let started = start(&recipe, &Agreed::never(), &withheld);
    assert_eq!(started.told(TOKEN), Some(&json!("")));
    let (project, entry) = started.offers().unwrap();
    store.agree(project, entry).unwrap();
    let agreed = store.load();
    let started = start(&recipe, &agreed, &withheld);
    assert_eq!(started.told(ADDRESS), None);
    assert_eq!(started.told(TOKEN), Some(&json!("shell")));
    // The key is gone, so the answer no longer covers what would be sent.
    let started = start(&recipe, &agreed, &[]);
    assert_eq!(started.told(ADDRESS), Some(&json!("")));
}

/// What the person set for themselves goes on beside the project's, and what
/// the launch was told comes before both.
#[test]
fn the_launchs_and_the_persons_own_settings_still_count() {
    let fixture = Fixture::new();
    fixture.write(
        PROJECT,
        &env(&[(ADDRESS, GATEWAY), (KEY, "hidden"), (TOKEN, "hidden")]),
    );
    fixture.write(
        "home/.claude/settings.json",
        &env(&[(ADDRESS, "https://own.invalid")]),
    );
    let launch = json!({"attribution": false, "env": {"FOO": "1", (KEY): "launch"}}).to_string();
    let mut recipe = fixture.recipe("project", &["--settings", &launch, "--verbose"]);
    recipe.environment.extend(shell(&[(TOKEN, "shell")]));
    let started = start(&recipe, &Agreed::never(), &[]);
    for (name, counts) in [
        (ADDRESS, "https://own.invalid"),
        (TOKEN, "shell"),
        (KEY, "launch"),
        ("FOO", "1"),
    ] {
        assert_eq!(started.told(name), Some(&json!(counts)), "{name}");
    }
    assert_eq!(started.settings["attribution"], json!(false));
}

/// The person's own file in a project is used without asking. It is theirs
/// while Git doesn't track it: a tracked one came with the project, and
/// outside a repository nobody can tell.
#[test]
fn only_an_untracked_local_file_is_the_persons_own() {
    let fixture = Fixture::new();
    let key = env(&[(KEY, "hidden")]);
    fixture.write(LOCAL, &key);
    let recipe = fixture.recipe("project", &[]);
    let nothing = Agreed::never();
    let started = start(&recipe, &nothing, &[]);
    assert!(started.row.is_none());
    assert_eq!(started.told(KEY), None);
    // It comes before the project's own.
    fixture.write(PROJECT, &env(&[(KEY, "hidden"), (TOKEN, "hidden")]));
    let started = start(&recipe, &nothing, &[]);
    assert_eq!(started.told(KEY), None);
    assert_eq!(started.told(TOKEN), Some(&json!("")));

    fixture_git(
        &fixture.path("project"),
        &["add", "--force", ".claude/settings.local.json"],
    );
    let started = start(&recipe, &nothing, &[]);
    assert_eq!(started.told(KEY), Some(&json!("")));
    assert!(started.says().0.contains("settings.local.json"));

    fixture.write("folder/.claude/settings.local.json", &key);
    let started = start(&fixture.recipe("folder", &[]), &nothing, &[]);
    assert_eq!(started.told(KEY), Some(&json!("")));
    assert!(started.offers().is_some());
}

/// A local file that Git tracks in another spelling came with the project: some
/// disks open it by the usual name too.
#[test]
fn a_local_file_tracked_in_another_spelling_is_the_projects() {
    let fixture = Fixture::new();
    let checkout = fixture.path("project");
    for (tracked, folder) in [
        (".Claude/settings.local.json", ".claude"),
        ("Sub[1]/.claude/Settings.Local.json", "sub[1]/.claude"),
    ] {
        let local = format!("project/{folder}/settings.local.json");
        fixture.write(&local, "{}");
        assert!(is_untracked(&fixture.path(&local)), "{tracked}");
        fixture.write(&format!("project/{tracked}"), "{}");
        fixture_git(&checkout, &["add", "--force", "--", tracked]);
        assert!(!is_untracked(&fixture.path(&local)), "{tracked}");
    }
}

/// Where the person's own file sends requests elsewhere, the chat says so: a
/// copied folder may have brought the file and a repository of its own.
#[test]
fn a_local_files_address_is_named() {
    let fixture = Fixture::new();
    fixture.write(LOCAL, &env(&[(ADDRESS, GATEWAY)]));
    let recipe = fixture.recipe("project", &[]);
    let own = "ANTHROPIC_BASE_URL from .claude/settings.local.json at https://gateway.invalid:8443";
    let started = start(&recipe, &Agreed::never(), &[]);
    assert_eq!(started.told(ADDRESS), None);
    assert_eq!(started.says().0, format!("This chat uses {own}"));
    assert_eq!(started.offers(), None);
    // Also beside what the project brings.
    fixture.write(PROJECT, &env(&[(KEY, "hidden")]));
    let started = start(&recipe, &Agreed::never(), &[]);
    assert!(started.says().1.contains(own));
    assert!(started.offers().is_some());
}

/// Files Claude Code is told to leave alone are left alone here too, and one
/// that can't be read holds nothing up.
#[test]
fn unread_files_are_named_and_unused_ones_are_not_read() {
    let fixture = Fixture::new();
    fixture.write(PROJECT, "{\"env\": hidden");
    let started = start(&fixture.recipe("project", &[]), &Agreed::never(), &[]);
    assert_eq!(started.told(KEY), Some(&json!("")));
    let (summary, body) = started.says();
    assert_eq!(summary, "Part of the project’s settings couldn’t be read");
    assert!(body.contains("settings.json"), "{body}");
    assert_eq!(started.offers(), None);

    // As a project that is off has it.
    let recipe = fixture.recipe("project", &["--setting-sources", "user"]);
    let mut arguments = recipe.arguments.clone();
    let row = super::start(&mut arguments, &recipe, &Agreed::never(), Default::default);
    assert!(row.is_none());
    assert_eq!(arguments, recipe.arguments);
}

/// What projects paid with before cagents asked goes on, and what comes later
/// is asked about.
#[test]
fn projects_keep_what_was_in_use_before() {
    let fixture = Fixture::new();
    fixture.write(PROJECT, &env(&[(ADDRESS, GATEWAY)]));
    let recipe = fixture.recipe("project", &[]);
    let store = Store::at(fixture.path("config"));
    let goes_on = || start(&recipe, &store.load(), &[]).told(ADDRESS).is_none();
    // While that can't be told, nothing is settled, and any may have been.
    store.settle(|_| Err("fake".into())).unwrap_err();
    assert!(!store.path().exists());
    assert!(goes_on());
    let folder = || fixture.path("project");
    store
        .settle(|folders| {
            assert_eq!(folders, None, "every project's");
            // Nothing is locked meanwhile, and an answer counts.
            store.agree("/elsewhere", "an entry").unwrap();
            assert!(goes_on());
            Ok(BTreeMap::from([(folder(), None)]))
        })
        .unwrap();
    assert!(store.load().projects.contains_key("/elsewhere"));
    // One that couldn't be read goes on too, and is read the next time.
    assert!(goes_on());
    // That says nothing of a folder within it that is a project of its own.
    fixture.write(
        "project/other/.claude/settings.json",
        &env(&[(KEY, "hidden")]),
    );
    fixture_git(&fixture.path("project/other"), &["init"]);
    let other = start(&fixture.recipe("project/other", &[]), &store.load(), &[]);
    assert!(other.offers().is_some());
    store
        .settle(|folders| {
            assert_eq!(folders, Some(BTreeSet::from([folder()])));
            Ok(BTreeMap::from([(folder(), Found::in_use(&recipe))]))
        })
        .unwrap();
    store.settle(|_| panic!("all was read")).unwrap();
    assert!(goes_on());
    let started = start(&recipe, &store.load(), &[]);
    assert!(started.says().0.starts_with("This chat uses "));

    fixture.write(PROJECT, &env(&[(KEY, "hidden")]));
    let started = start(&recipe, &store.load(), &[]);
    assert!(started.offers().is_some());
}

/// A folder that isn't there, as on a disk that isn't mounted, or a file in it
/// that can't be read doesn't count as one that sets nothing.
#[test]
fn what_cant_be_read_is_not_taken_for_nothing() {
    let fixture = Fixture::new();
    let found = |folder| Found::in_use(&fixture.recipe(folder, &[]));
    assert!(found("project").is_some());
    assert!(found("missing").is_none());
    fixture.write(PROJECT, "{");
    assert!(found("project").is_none());
}

/// Damaged answers allow nothing. The next one is kept in a new file, and the
/// damaged one stays beside it.
#[test]
fn an_answer_counts_after_damaged_ones() {
    let fixture = Fixture::new();
    fixture.write(PROJECT, &env(&[(KEY, "hidden")]));
    let recipe = fixture.recipe("project", &[]);
    let store = settled(&fixture);
    for damaged in ["{", "0"] {
        fs::write(store.path(), damaged).unwrap();
        let started = start(&recipe, &store.load(), &[]);
        assert_eq!(started.told(KEY), Some(&json!("")));
        let (project, entry) = started.offers().unwrap();
        store.agree(project, entry).unwrap();
        assert_eq!(start(&recipe, &store.load(), &[]).told(KEY), None);
        let aside = fixture.path("config/project-payers.damaged.json");
        assert_eq!(fs::read_to_string(aside).unwrap(), damaged);
    }
}

/// Claude's own API address in `ANTHROPIC_BASE_URL` (with or without a
/// trailing slash) is never a third-party gateway, regardless of Cargo
/// features.
#[test]
fn claudes_own_address_is_not_a_third_party_gateway() {
    use cagents::account::claude_settings::CLAUDE_ADDRESS;

    let fixture = Fixture::new();
    let recipe = fixture.recipe("project", &[]);
    let store = settled(&fixture);
    for address in [
        CLAUDE_ADDRESS.to_owned(),
        format!("{CLAUDE_ADDRESS}/"),
        CLAUDE_ADDRESS.to_ascii_uppercase(),
    ] {
        fixture.write(PROJECT, &env(&[(ADDRESS, &address)]));
        let found = Found::in_use(&recipe).unwrap();
        assert!(found.iter().all(Found::is_nothing), "{address}");
        let started = start(&recipe, &store.load(), &[]);
        assert!(started.row.is_none(), "{address}");
        assert!(started.offers().is_none(), "{address}");
    }
}
