use super::*;
use cagents::workspace_model::{ApartFixture, LockedDirectory};
use std::collections::BTreeMap;

pub(super) struct Fixture {
    root: tempfile::TempDir,
    projects: Vec<ModelProject>,
}

impl Fixture {
    /// A Git project with a linked worktree, and a home for each provider.
    pub(super) fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = fs::canonicalize(root.path()).unwrap();
        let project = path.join("project");
        let worktree = path.join("worktree");
        let private = project.join(".git/worktrees/worktree");
        for directory in [&private, &worktree, &path.join("home")] {
            fs::create_dir_all(directory).unwrap();
        }
        for (name, text) in [
            ("HEAD", "ref: refs/heads/main\n"),
            ("config", "[core]\n\trepositoryformatversion = 0\n"),
        ] {
            fs::write(project.join(".git").join(name), text).unwrap();
        }
        for name in ["objects", "refs"] {
            fs::create_dir_all(project.join(".git").join(name)).unwrap();
        }
        fs::write(private.join("HEAD"), "ref: refs/heads/topic\n").unwrap();
        fs::write(private.join("commondir"), "../..\n").unwrap();
        fs::write(
            private.join("gitdir"),
            format!("{}\n", worktree.join(".git").display()),
        )
        .unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", private.display()),
        )
        .unwrap();
        let projects = vec![ModelProject {
            repository: project.join(".git"),
            name: "project".into(),
            kind: ProjectKind::Git,
            ordinal: 0,
        }];
        Self { root, projects }
    }

    pub(super) fn path(&self, name: &str) -> PathBuf {
        fs::canonicalize(self.root.path()).unwrap().join(name)
    }

    pub(super) fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    pub(super) fn recipe(&self, directory: &str, arguments: &[&str]) -> LaunchRecipe {
        LaunchRecipe {
            program: "provider".into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: self.path(directory),
            environment: BTreeMap::from([(
                "HOME".to_owned(),
                self.path("home").to_string_lossy().into_owned(),
            )]),
            unset_environment: Default::default(),
        }
    }

    pub(super) fn place(&self, directory: &str) -> Option<Place> {
        Place::of(
            &self.path(directory),
            &self.projects,
            Some(&self.path("home")),
        )
    }

    /// Where a chat in `directory` works once the person turned `folder` off.
    pub(super) fn off(&self, directory: &str, folder: &str) -> Option<Place> {
        let mut settings = AppSettings::default();
        let folder = self.path(folder).to_string_lossy().into_owned();
        settings.project_trust.insert(folder, false);
        let projects: Vec<_> = self
            .projects
            .iter()
            .cloned()
            .chain(turned_off(&settings))
            .collect();
        let home = self.path("home");
        Place::off(
            &self.path(directory),
            &projects,
            Some(&home),
            Some(&settings),
        )
    }

    /// What Claude Code is handed for a chat in `directory`.
    fn handed(&self, directory: &str, arguments: &[&str]) -> Vec<String> {
        let recipe = self.recipe(directory, arguments);
        let mut handed = recipe.arguments.clone();
        trust_claude(&mut handed, &recipe, &self.place(directory).unwrap());
        handed
    }

    fn decides(&self, provider: Provider, directory: &str, settings: &AppSettings) -> Decision {
        decide(
            provider,
            &self.recipe(directory, &[]),
            &self.place(directory).unwrap(),
            settings,
        )
    }
}

/// A repository of its own at `path`, made by Git.
pub(super) fn repository(path: &Path) {
    git(
        path.parent().unwrap(),
        &["init", "--quiet", path.to_str().unwrap()],
    );
}

fn git(directory: &Path, arguments: &[&str]) {
    fs::create_dir_all(directory).unwrap();
    cagents::workspace_model::fixture_git(directory, arguments);
}

const ASKED: [Provider; 3] = [Provider::Claude, Provider::Codex, Provider::Muse];

/// What a chat of `provider` finds in `directory`, with the repository of
/// `apart` added as a project.
struct Found {
    place: Place,
    brings: Brings,
    /// With trust automatic, and with it off.
    decisions: [Decision; 2],
}

fn found(apart: &ApartFixture, provider: Provider, directory: &Path) -> Found {
    let home = apart.directory.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let recipe = LaunchRecipe {
        program: "provider".into(),
        arguments: Vec::new(),
        working_directory: directory.into(),
        environment: BTreeMap::from([("HOME".to_owned(), home.to_str().unwrap().to_owned())]),
        unset_environment: Default::default(),
    };
    let projects = [ModelProject {
        repository: apart.repository.clone(),
        name: "project".into(),
        kind: ProjectKind::Git,
        ordinal: 0,
    }];
    let place = Place::of(directory, &projects, Some(&home)).unwrap();
    Found {
        brings: brings(provider, &recipe, &place),
        decisions: [AppSettings::default(), asking()]
            .map(|settings| decide(provider, &recipe, &place, &settings)),
        place,
    }
}

/// Gives `checkout` something each provider holds back.
fn configure(checkout: &Path) {
    for (file, text) in [
        (
            ".claude/settings.json",
            r#"{"permissions": {"allow": ["Bash(make)"]}}"#,
        ),
        (".codex/hooks.json", "{}"),
        (".muse/hooks.json", "{}"),
    ] {
        let path = checkout.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

fn asking() -> AppSettings {
    AppSettings {
        trust_projects_in_chats: false,
        ..AppSettings::default()
    }
}

#[test]
fn a_project_and_its_worktrees_are_one_place_and_nothing_else_is() {
    let mut fixture = Fixture::new();
    fixture.write("project/src/lib.rs", "");
    fixture.write("elsewhere/file", "");
    let project = fixture.path("project/.git");
    for directory in ["project", "project/src", "worktree"] {
        assert_eq!(
            fixture.place(directory).unwrap().project,
            project,
            "{directory}"
        );
    }
    assert_eq!(fixture.place("elsewhere"), None);

    // A repository inside the project is one of its own.
    fixture.write("project/vendor/.git/HEAD", "ref: refs/heads/main\n");
    fixture.write("project/vendor/.git/config", "");
    fs::create_dir_all(fixture.path("project/vendor/.git/objects")).unwrap();
    fs::create_dir_all(fixture.path("project/vendor/.git/refs")).unwrap();
    assert_eq!(fixture.place("project/vendor"), None);

    // One that borrows the project's `.git` isn't known to be the project's,
    // and is a place of its own.
    let apart = |directory: &str| {
        let place = fixture.place(directory).unwrap();
        assert!(!place.confirmed(), "{directory}");
        assert_eq!(place.project, fixture.path(directory));
    };
    fs::create_dir_all(fixture.path("borrower")).unwrap();
    std::os::unix::fs::symlink(&project, fixture.path("borrower/.git")).unwrap();
    apart("borrower");

    // Nor is one that names a worktree of the project's as its own, by its
    // text or by a link to the worktree's.
    let administrative = project.join("worktrees/worktree");
    fs::create_dir_all(fixture.path("linked")).unwrap();
    std::os::unix::fs::symlink(fixture.path("worktree/.git"), fixture.path("linked/.git")).unwrap();
    apart("linked");
    fixture.write(
        "claims/.git",
        &format!("gitdir: {}\n", administrative.display()),
    );
    apart("claims");
    fixture.write("shares/.git/HEAD", "ref: refs/heads/main\n");
    fixture.write("shares/.git/commondir", &format!("{}\n", project.display()));
    apart("shares");

    // Nor is a folder in the project whose own `.git` leads nowhere, while
    // the same outside of it is no project's.
    for (folder, inside) in [("project/moved", true), ("moved", false)] {
        fixture.write(
            &format!("{folder}/.git"),
            "gitdir: /absent/worktrees/moved\n",
        );
        if inside {
            apart(folder);
        } else {
            assert_eq!(fixture.place(folder), None);
        }
    }

    // The home folder never counts, even added as a project.
    fixture.projects = vec![ModelProject {
        repository: fixture.path("home"),
        name: "home".into(),
        kind: ProjectKind::Folder,
        ordinal: 0,
    }];
    assert_eq!(fixture.place("home"), None);
}

#[test]
fn trusting_is_automatic_until_turned_off_and_an_answer_outlasts_both() {
    let fixture = Fixture::new();
    let key = fixture.path("project/.git").to_string_lossy().into_owned();
    let decides = |settings: &AppSettings| fixture.decides(Provider::Codex, "worktree", settings);
    assert_eq!(decides(&AppSettings::default()), Decision::Trust);
    assert_eq!(decides(&asking()), Decision::Ask);
    for (answer, decision) in [(true, Decision::Trust), (false, Decision::Refuse)] {
        for mut settings in [AppSettings::default(), asking()] {
            settings.project_trust.insert(key.clone(), answer);
            assert_eq!(decides(&settings), decision);
        }
    }
}

/// The folder was answered for by itself while it couldn't be confirmed to be
/// the project's.
#[test]
fn a_no_for_a_folder_or_its_project_outweighs_a_yes_for_the_other() {
    let fixture = Fixture::new();
    let project = fixture.path("project/.git").to_string_lossy().into_owned();
    let worktree = fixture.path("worktree").to_string_lossy().into_owned();
    let decides = |answers: &[(&String, bool)], mut settings: AppSettings| {
        for (folder, answer) in answers {
            settings.project_trust.insert((*folder).clone(), *answer);
        }
        fixture.decides(Provider::Claude, "worktree", &settings)
    };
    for settings in [AppSettings::default(), asking()] {
        let decides = |answers: &[(&String, bool)]| decides(answers, settings.clone());
        assert_eq!(decides(&[(&worktree, false)]), Decision::Refuse);
        assert_eq!(
            decides(&[(&worktree, false), (&project, true)]),
            Decision::Refuse
        );
        assert_eq!(
            decides(&[(&worktree, true), (&project, false)]),
            Decision::Refuse
        );
        assert_eq!(decides(&[(&worktree, true)]), Decision::Trust);
    }
    // It stands once Git's own files are readable again.
    for apart in ApartFixture::all() {
        let mut settings = AppSettings::default();
        let refuses = |settings: &AppSettings| {
            let recipe = fixture.recipe("worktree", &[]);
            let place = found(&apart, Provider::Claude, &apart.linked).place;
            assert_eq!(place.claimed, apart.repository);
            decide(Provider::Claude, &recipe, &place, settings) == Decision::Refuse
        };
        let Some(locked) = apart.lock_worktrees() else {
            return;
        };
        let place = found(&apart, Provider::Claude, &apart.linked).place;
        let key = place.project.to_string_lossy().into_owned();
        settings.project_trust.insert(key, false);
        assert!(refuses(&settings), "{}", apart.shape);
        drop(locked);
        assert!(refuses(&settings), "{}", apart.shape);
    }
}

#[test]
fn an_answer_in_the_providers_own_record_stands() {
    let fixture = Fixture::new();
    let project = fixture.path("project").to_string_lossy().into_owned();
    let worktree = fixture.path("worktree").to_string_lossy().into_owned();
    let trusts = AppSettings::default();
    let all = [Provider::Claude, Provider::Codex, Provider::Muse];
    for provider in all {
        assert_eq!(
            fixture.decides(provider, "worktree", &trusts),
            Decision::Trust
        );
    }

    fixture.write(
        "home/.claude.json",
        &json!({"projects": {(project.clone()): {"hasTrustDialogAccepted": true}}}).to_string(),
    );
    fixture.write(
        "home/.codex/config.toml",
        &format!("[projects.{project:?}]\ntrust_level = \"untrusted\"\n"),
    );
    fixture.write(
        "home/.config/muse/trust.json",
        &json!({"projects": {(worktree): {"decision": "trusted"}}}).to_string(),
    );
    for provider in all {
        assert_eq!(
            fixture.decides(provider, "worktree", &trusts),
            Decision::ProvidersOwn,
            "{provider:?}"
        );
    }

    // Claude Code writes `false` before anyone was asked.
    fixture.write(
        "home/.claude.json",
        &json!({"projects": {(project): {"hasTrustDialogAccepted": false}}}).to_string(),
    );
    assert_eq!(
        fixture.decides(Provider::Claude, "worktree", &trusts),
        Decision::Trust
    );
    // An answer may be in a configuration that can't be read.
    fixture.write("home/.codex/config.toml", "projects = [");
    assert_eq!(
        fixture.decides(Provider::Codex, "worktree", &trusts),
        Decision::RecordUnread(fixture.path("home/.codex/config.toml"))
    );
}

/// The person's no in cagents holds whatever else they answered, and whatever
/// can be read of it. Without one, what they answered the provider stands.
#[test]
fn turning_a_project_off_comes_before_the_providers_own_answer() {
    let fixture = Fixture::new();
    let key = fixture.path("project/.git").to_string_lossy().into_owned();
    let answered = |answer: Option<bool>, mut settings: AppSettings| {
        settings
            .project_trust
            .extend(answer.map(|answer| (key.clone(), answer)));
        settings
    };
    let decides = |provider, [off, on, automatic, asks]: [Decision; 4]| {
        for (answer, settings, decision) in [
            (Some(false), AppSettings::default(), &off),
            (Some(false), asking(), &off),
            (Some(true), AppSettings::default(), &on),
            (Some(true), asking(), &on),
            (None, AppSettings::default(), &automatic),
            (None, asking(), &asks),
        ] {
            assert_eq!(
                fixture.decides(provider, "worktree", &answered(answer, settings)),
                *decision,
                "{provider:?} {answer:?}"
            );
        }
    };
    for provider in ASKED {
        decides(
            provider,
            [
                Decision::Refuse,
                Decision::Trust,
                Decision::Trust,
                Decision::Ask,
            ],
        );
    }
    let own = |decision: Decision| {
        [
            Decision::Refuse,
            decision.clone(),
            decision.clone(),
            decision,
        ]
    };
    // Claude Code takes a yes for a folder above the project too.
    let above = fixture.path("").to_string_lossy().into_owned();
    fixture.write(
        "home/.claude.json",
        &json!({"projects": {(above.trim_end_matches('/')): {"hasTrustDialogAccepted": true}}})
            .to_string(),
    );
    let project = fixture.path("project").to_string_lossy().into_owned();
    fixture.write(
        "home/.codex/config.toml",
        &format!("[projects.{project:?}]\ntrust_level = \"trusted\"\n"),
    );
    let worktree = fixture.path("worktree").to_string_lossy().into_owned();
    fixture.write(
        "home/.config/muse/trust.json",
        &json!({"projects": {(worktree): {"decision": "trusted"}}}).to_string(),
    );
    for provider in ASKED {
        decides(provider, own(Decision::ProvidersOwn));
    }
    for provider in [Provider::Antigravity, Provider::Omp] {
        decides(provider, own(Decision::ProvidersOwn));
    }
    for (provider, record) in [
        (Provider::Claude, "home/.claude.json"),
        (Provider::Codex, "home/.codex/config.toml"),
        (Provider::Muse, "home/.config/muse/trust.json"),
    ] {
        fixture.write(record, "{");
        decides(provider, own(Decision::RecordUnread(fixture.path(record))));
    }
}

/// The answer without a provider, for a checkout of the project and for one
/// that nothing confirms to be of it.
#[test]
fn what_a_project_brings_is_allowed_by_the_persons_own_choice_only() {
    let fixture = Fixture::new();
    let place = fixture.place("worktree").unwrap();
    let mut apart = place.clone();
    apart.project = apart.checkout.clone();
    apart.standing = Standing::Unconfirmed;
    let answered = |folder: &Path, answer: bool| {
        let folder = folder.to_string_lossy().into_owned();
        let mut settings = asking();
        settings.project_trust.insert(folder, answer);
        settings
    };
    assert_eq!(place.allowed(&AppSettings::default()), Some(true));
    assert_eq!(apart.allowed(&AppSettings::default()), None);
    for place in [&place, &apart] {
        assert_eq!(place.allowed(&asking()), None);
        assert_eq!(place.allowed(&answered(&place.checkout, true)), Some(true));
        for folder in [&place.checkout, &place.claimed] {
            assert_eq!(place.allowed(&answered(folder, false)), Some(false));
        }
    }
    let project = answered(&place.project, true);
    assert_eq!(place.allowed(&project), Some(true));
    assert_eq!(apart.allowed(&project), None);
}

#[test]
fn a_folder_that_was_turned_off_counts_without_its_project() {
    let fixture = Fixture::new();
    let folder = |name: &str| fixture.path(name).to_string_lossy().into_owned();
    let mut settings = AppSettings::default();
    for (name, answer) in [("project/.git", false), ("other", true)] {
        settings.project_trust.insert(folder(name), answer);
    }
    let projects: Vec<_> = turned_off(&settings).collect();
    let home = fixture.path("home");
    let place = |name: &str| Place::of(&fixture.path(name), &projects, Some(&home));
    assert!(place("worktree").is_some_and(|place| place.is_off(&settings)));
    fs::create_dir(fixture.path("other")).unwrap();
    assert_eq!(place("other"), None);
}

/// A no for a folder is one for all that is in it, whatever that is to Git. A
/// yes for a folder that is no project of its own doesn't hold against it.
#[test]
fn a_no_reaches_every_folder_in_the_one_it_is_for_and_a_yes_does_not() {
    let mut fixture = Fixture::new();
    // A folder without Git, a repository in it, and one in that.
    fixture.write("work/sub/file", "");
    repository(&fixture.path("work/nested"));
    fixture.write("work/nested/src/file", "");
    repository(&fixture.path("work/nested/inner"));
    // A submodule of a project, as Git makes one.
    let apart = ApartFixture::all()
        .into_iter()
        .find(|apart| apart.shape == "submodule")
        .unwrap();
    let submodule = apart.main.clone().unwrap();
    let around = submodule.parent().unwrap().to_path_buf();
    // A folder project in a checkout.
    fixture.write("project/part/deep/file", "");
    let name = |path: &Path| path.to_string_lossy().into_owned();
    for (off, chat, named) in [
        (fixture.path("work"), fixture.path("work/sub"), None),
        (fixture.path("work"), fixture.path("work/nested/src"), None),
        (
            fixture.path("work"),
            fixture.path("work/nested/inner"),
            None,
        ),
        (
            fixture.path("work/nested/.git"),
            fixture.path("work/nested/inner"),
            Some(fixture.path("work/nested")),
        ),
        (around.join(".git"), submodule.clone(), Some(around.clone())),
        (
            fixture.path("project/part"),
            fixture.path("project/part/deep"),
            None,
        ),
        (fixture.path("home"), fixture.path("home"), None),
        (fixture.path("home"), fixture.path("home/below"), None),
    ] {
        fs::create_dir_all(&chat).unwrap();
        let mut settings = AppSettings::default();
        settings.project_trust.insert(name(&off), false);
        settings.project_trust.insert(name(&chat), true);
        if off == chat {
            settings.project_trust.insert(name(&off), false);
        }
        let projects: Vec<_> = fixture
            .projects
            .iter()
            .cloned()
            .chain(turned_off(&settings))
            .collect();
        let home = fixture.path("home");
        let place = Place::off(&chat, &projects, Some(&home), Some(&settings))
            .unwrap_or_else(|| panic!("{} in {}", chat.display(), off.display()));
        assert!(place.is_off(&settings));
        assert_eq!(place.allowed(&settings), Some(false));
        assert_eq!(place.off.unwrap().folder, named.unwrap_or(off));
        // Settings that can't be read may hold that no.
        assert!(Place::off(&chat, &projects, Some(&home), None).is_some());
    }
    // A folder beside it isn't in it.
    fixture.write("worker/file", "");
    assert_eq!(fixture.off("worker", "work"), None);
    // The same folders aren't trusted along with the one around them.
    fixture.projects.push(ModelProject {
        repository: fixture.path("work"),
        name: "work".into(),
        kind: ProjectKind::Folder,
        ordinal: 1,
    });
    for chat in ["work/sub", "work/nested", "work/nested/inner"] {
        assert_eq!(fixture.place(chat), None, "{chat}");
    }
}

/// What is around a repository is around its worktrees too, wherever those are
/// kept.
#[test]
fn a_no_reaches_the_worktrees_of_every_repository_in_its_folder() {
    let fixture = Fixture::new();
    let repo = fixture.path("work/repo");
    repository(&repo);
    git(
        &repo,
        &["commit", "--quiet", "--allow-empty", "-m", "start"],
    );
    let away = fixture.path("away");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "topic",
            away.to_str().unwrap(),
        ],
    );
    let [_, submodule, _] = ApartFixture::all();
    let around = submodule.main.as_ref().unwrap().parent().unwrap();
    for (off, named, chat) in [
        (fixture.path("work"), fixture.path("work"), away),
        (
            around.join(".git"),
            around.to_path_buf(),
            submodule.linked.clone(),
        ),
    ] {
        let mut settings = AppSettings::default();
        settings
            .project_trust
            .insert(off.to_string_lossy().into_owned(), false);
        let projects: Vec<_> = turned_off(&settings).collect();
        let place = Place::off(&chat, &projects, None, Some(&settings))
            .unwrap_or_else(|| panic!("{} in {}", chat.display(), off.display()));
        assert_eq!(place.off.as_ref().unwrap().folder, named);
        // What it forbids holds there as well.
        assert!(place.limiting().contains(&named.as_path()));
        assert!(is_off_around(&chat, None, &settings));
        assert_eq!(
            listed(&chat, &projects, None, &settings),
            (Some(false), Some(named))
        );
    }
}

/// The person's nearest answer counts, and a yes only for exactly the project
/// or checkout a chat is in. The settings show the same.
#[test]
fn a_yes_holds_in_a_folder_that_is_off_for_exactly_the_project_it_is_for() {
    let mut fixture = Fixture::new();
    for repo in ["work/repo", "work/repo/inner"] {
        repository(&fixture.path(repo));
    }
    fixture.write("work/repo/part/file", "");
    fixture.write("work/plain/deep/file", "");
    let folder = |fixture: &Fixture, name: &str| ModelProject {
        repository: fixture.path(name),
        name: name.into(),
        kind: if name.ends_with(".git") {
            ProjectKind::Git
        } else {
            ProjectKind::Folder
        },
        ordinal: 1,
    };
    for name in [
        "work/repo/.git",
        "work/repo/inner/.git",
        "work/repo/part",
        "work/plain",
    ] {
        let project = folder(&fixture, name);
        fixture.projects.push(project);
    }
    let home = fixture.path("home");
    let settings = |answers: &[(&str, bool)]| {
        let mut settings = AppSettings::default();
        for (name, answer) in answers {
            let folder = fixture.path(name).to_string_lossy().into_owned();
            settings.project_trust.insert(folder, *answer);
        }
        settings
    };
    let work = ("work", false);
    for (answers, chat, off) in [
        (
            &[work, ("work/repo/.git", true)][..],
            "work/repo/part",
            None,
        ),
        (&[work, ("work/repo", true)][..], "work/repo", None),
        (&[work, ("work/plain", true)][..], "work/plain", None),
        // Trusting projects by itself is no answer.
        (&[work][..], "work/repo", Some("work")),
        // A yes for a folder in between doesn't reach further in.
        (
            &[work, ("work/plain", true)][..],
            "work/plain/deep",
            Some("work"),
        ),
        (
            &[work, ("work/repo/.git", true)][..],
            "work/repo/inner",
            Some("work"),
        ),
        (
            &[("work/repo/.git", false), ("work/repo/inner/.git", true)][..],
            "work/repo/inner",
            None,
        ),
        // A folder in a checkout has no yes of its own.
        (
            &[("work/repo/.git", false), ("work/repo/part", true)][..],
            "work/repo/part",
            Some("work/repo"),
        ),
        // The nearest no is the one that is named.
        (
            &[work, ("work/repo/.git", true), ("work/repo/part", false)][..],
            "work/repo/part",
            Some("work/repo/part"),
        ),
    ] {
        let settings = settings(answers);
        let chat = fixture.path(chat);
        let place = Place::off(&chat, &fixture.projects, Some(&home), Some(&settings));
        let named = place.and_then(|place| place.off).map(|off| off.folder);
        assert_eq!(named, off.map(|off| fixture.path(off)), "{answers:?}");
        if let Some(place) = Place::of(&chat, &fixture.projects, Some(&home)) {
            assert_eq!(place.allowed(&settings), Some(off.is_none()), "{answers:?}");
        }
    }
    for (answers, project, shown) in [
        (&[work][..], "work/repo/.git", (false, Some("work"))),
        (&[work][..], "work", (false, None)),
        (
            &[work, ("work/repo/.git", true)][..],
            "work/repo/.git",
            (true, None),
        ),
        (
            &[work, ("work/plain", true)][..],
            "work/plain",
            (true, None),
        ),
        (&[("work/plain", false)][..], "work/plain", (false, None)),
        (
            &[("work/repo/.git", false), ("work/repo/part", true)][..],
            "work/repo/part",
            (false, Some("work/repo")),
        ),
        (&[][..], "work/repo/.git", (true, None)),
    ] {
        let (trusted, off_with) = listed(
            &fixture.path(project),
            &fixture.projects,
            Some(&home),
            &settings(answers),
        );
        let expected = shown.1.map(|folder| fixture.path(folder));
        assert_eq!(
            (trusted, off_with),
            (Some(shown.0), expected),
            "{answers:?}"
        );
    }
}

/// Off and unanswered differ: what a provider doesn't hold back runs only in
/// a project without an answer.
#[test]
fn the_settings_tell_a_project_without_an_answer_from_one_that_is_off() {
    let mut fixture = Fixture::new();
    let worktree = ModelProject {
        repository: fixture.path("worktree"),
        name: "worktree".into(),
        kind: ProjectKind::Folder,
        ordinal: 1,
    };
    fixture.projects.push(worktree);
    for (answers, folder, shown) in [
        (&[][..], "project/.git", None),
        (&[("project/.git", false)][..], "project/.git", Some(false)),
        (&[("project/.git", true)][..], "project/.git", Some(true)),
        (&[][..], "worktree", None),
        // A yes for the project it is a checkout of counts for it.
        (&[("project/.git", true)][..], "worktree", Some(true)),
        // One that is gone or out of reach may be off.
        (&[][..], "gone", Some(false)),
    ] {
        let mut settings = asking();
        for (name, answer) in answers {
            let folder = fixture.path(name).to_string_lossy().into_owned();
            settings.project_trust.insert(folder, *answer);
        }
        let home = fixture.path("home");
        let folder = fixture.path(folder);
        let (trusted, _) = listed(&folder, &fixture.projects, Some(&home), &settings);
        assert_eq!(trusted, shown, "{answers:?} for {}", folder.display());
    }
}

/// Codex refuses `approval_policy = "untrusted"` in a configuration, and takes
/// it for a thread.
#[test]
fn a_configuration_that_always_asks_is_found_where_codex_goes_by_it() {
    let fixture = Fixture::new();
    let system = fixture.path("etc");
    let asks = |trusted_here: bool| {
        let recipe = fixture.recipe("project/src", &[]);
        let place = fixture.place("project/src").unwrap();
        codex::always_asks(&recipe, Some(&place), trusted_here, &system)
    };
    let always = "approval_policy = 'untrusted'\n";
    fixture.write("project/src/file", "");
    assert!(!asks(true));
    // The project's counts only where Codex reads it.
    fixture.write("project/.codex/config.toml", always);
    assert!(asks(true));
    assert!(!asks(false));
    let project = fixture.path("project");
    let trusted = format!("[projects.{project:?}]\ntrust_level = 'trusted'\n");
    fixture.write("home/.codex/config.toml", &trusted);
    assert!(asks(false));
    // The nearest one counts, and then the person's.
    fixture.write(
        "project/src/.codex/config.toml",
        "approval_policy = 'on-request'",
    );
    assert!(!asks(true));
    fs::remove_dir_all(fixture.path("project/src/.codex")).unwrap();
    fs::remove_dir_all(fixture.path("project/.codex")).unwrap();
    fixture.write("home/.codex/config.toml", always);
    assert!(asks(false) && asks(true));
    // Codex would refuse one the computer's policy leaves out.
    fixture.write(
        "etc/requirements.toml",
        "allowed_approval_policies = ['on-request']",
    );
    assert!(!asks(false) && !asks(true));
    fs::remove_file(fixture.path("etc/requirements.toml")).unwrap();
    // No option comes before the administrator's.
    fixture.write("etc/managed_config.toml", always);
    assert!(!asks(true));
}

/// Codex also takes an answer by the spelling a chat was started with, and
/// from the computer's own configuration.
#[test]
fn an_answer_is_found_wherever_codex_would_find_it() {
    let fixture = Fixture::new();
    let system = fixture.path("etc");
    let place = fixture.place("project").unwrap();
    std::os::unix::fs::symlink(fixture.path("project"), fixture.path("link")).unwrap();
    let recorded = |directory: &str| {
        codex::recorded(&fixture.recipe(directory, &[]), &place, &system).unwrap()
    };
    let answer = |directory: &str| {
        format!(
            "[projects.{:?}]\ntrust_level = \"untrusted\"\n",
            fixture.path(directory)
        )
    };
    assert!(!recorded("link"));
    fixture.write("home/.codex/config.toml", &answer("link"));
    assert!(recorded("link"));
    assert!(!recorded("project"));
    fixture.write("home/.codex/config.toml", &answer("elsewhere"));
    assert!(!recorded("link"));
    for file in ["config.toml", "managed_config.toml"] {
        fixture.write(&format!("etc/{file}"), &answer("project"));
        assert!(recorded("project"), "{file}");
        fixture.write(&format!("etc/{file}"), "");
    }
}

/// Codex decides for each directory it reads configuration from, so a chat in
/// a subdirectory needs the ones above it decided too.
#[test]
fn codex_is_told_about_every_directory_it_reads() {
    let fixture = Fixture::new();
    fixture.write("worktree/crates/one/main.rs", "");
    let told = |directory: &str| {
        codex_trust(
            &fixture.recipe(directory, &[]),
            &fixture.place(directory).unwrap(),
            true,
        )
        .projects
    };
    let expected = |directories: &[&str]| {
        Value::Object(
            directories
                .iter()
                .map(|name| {
                    let key = fixture.path(name).to_string_lossy().into_owned();
                    (key, json!({"trust_level": "trusted"}))
                })
                .collect(),
        )
    };
    assert_eq!(told("project"), expected(&["project"]));
    assert_eq!(
        told("worktree/crates/one"),
        expected(&[
            "project",
            "worktree",
            "worktree/crates",
            "worktree/crates/one"
        ])
    );
}

/// The person may have turned a server off in a file that can't be read.
#[test]
fn claude_is_handed_no_server_where_the_persons_own_files_cannot_be_read() {
    let fixture = Fixture::new();
    fixture.write(
        "project/.mcp.json",
        r#"{"mcpServers": {"docs": {"type": "http", "url": "https://example.invalid", "headersHelper": "true"}}}"#,
    );
    assert_eq!(fixture.handed("project", &[])[0], "--mcp-config");
    fixture.write("home/.claude/settings.json", "{");
    assert!(fixture.handed("project", &[]).is_empty());
    fixture.write("home/.claude/settings.json", "{}");
    fixture.write("home/.claude.json", "{");
    assert!(fixture.handed("project", &[]).is_empty());
    assert_eq!(
        fixture.decides(Provider::Claude, "project", &AppSettings::default()),
        Decision::RecordUnread(fixture.path("home/.claude.json"))
    );
}

#[test]
fn codex_is_told_no_where_nothing_says_whether_to_trust() {
    let fixture = Fixture::new();
    let directory = fixture.path("project");
    let undecided = || codex_undecided(&fixture.recipe("project", &[]), &directory);
    assert_eq!(
        undecided().map(|trust| trust.projects),
        Some(json!({(directory.to_str().unwrap()): {"trust_level": "untrusted"}}))
    );
    fixture.write(
        "home/.codex/config.toml",
        &format!("[projects.{directory:?}]\ntrust_level = \"trusted\"\n"),
    );
    assert_eq!(undecided(), None);
}

/// Codex reads the configuration of the directories in between, but takes no
/// answer about them for the chat's own. Finding none, it records one.
#[test]
fn codex_is_told_no_where_the_only_answer_is_one_it_does_not_look_for() {
    let fixture = Fixture::new();
    fixture.write("project/crates/one/main.rs", "");
    fixture.write("worktree/crates/one/main.rs", "");
    let told = |directory: &str| {
        assert_eq!(
            fixture.decides(Provider::Codex, directory, &AppSettings::default()),
            Decision::ProvidersOwn,
            "{directory}"
        );
        codex_unanswered(
            &fixture.recipe(directory, &[]),
            &fixture.place(directory).unwrap(),
        )
        .map(|trust| trust.projects)
    };
    let answer = |directory: &str| {
        fixture.write(
            "home/.codex/config.toml",
            &format!(
                "[projects.{:?}]\ntrust_level = \"trusted\"\n",
                fixture.path(directory)
            ),
        );
    };
    for (answered, directory) in [
        ("project/crates", "project/crates/one"),
        ("worktree", "worktree/crates/one"),
    ] {
        answer(answered);
        // The answered directory keeps its answer.
        let key = fixture.path(directory).to_string_lossy().into_owned();
        assert_eq!(
            told(directory),
            Some(json!({ key: { "trust_level": "untrusted" } }))
        );
    }
    assert_eq!(
        codex_undecided(
            &fixture.recipe("worktree/crates/one", &[]),
            &fixture.path("worktree/crates/one")
        )
        .map(|trust| trust.projects),
        told("worktree/crates/one")
    );
    for (answered, directory) in [
        ("project/crates/one", "project/crates/one"),
        ("project", "project/crates/one"),
        ("project", "worktree/crates/one"),
    ] {
        answer(answered);
        assert_eq!(told(directory), None, "{answered} for {directory}");
    }
}

/// A bare repository in a hidden folder beside its worktrees is known to Codex
/// by the folder that holds them all.
#[test]
fn an_answer_for_a_hidden_bare_repository_is_found() {
    let mut fixture = Fixture::new();
    let private = fixture.path("project/.bare/worktrees/worktree");
    fs::rename(fixture.path("project/.git"), fixture.path("project/.bare")).unwrap();
    fixture.write("project/.git", "gitdir: ./.bare\n");
    fixture.write("project/.bare/config", "[core]\n\tbare = true\n");
    fixture.write("worktree/.git", &format!("gitdir: {}\n", private.display()));
    fixture.projects[0].repository = fixture.path("project/.bare");
    assert_eq!(
        fixture.place("worktree").unwrap().root,
        fixture.path("project")
    );
    let undecided = || codex_undecided(&fixture.recipe("worktree", &[]), &fixture.path("worktree"));
    assert!(undecided().is_some());
    assert_eq!(
        fixture.decides(Provider::Codex, "worktree", &AppSettings::default()),
        Decision::Trust
    );
    fixture.write(
        "home/.codex/config.toml",
        &format!(
            "[projects.{:?}]\ntrust_level = \"untrusted\"\n",
            fixture.path("project")
        ),
    );
    assert_eq!(undecided(), None);
    assert_eq!(
        fixture.decides(Provider::Codex, "worktree", &AppSettings::default()),
        Decision::ProvidersOwn
    );
}

/// Codex refuses to start in a project it trusts whose configuration is
/// broken, the primary checkout's included.
#[test]
fn a_configuration_codex_cannot_read_is_found() {
    let fixture = Fixture::new();
    fixture.write("worktree/src/main.rs", "");
    let place = fixture.place("worktree/src").unwrap();
    assert_eq!(codex_unreadable(&place), None);
    for name in ["worktree", "worktree/src", "project"] {
        let file = format!("{name}/.codex/config.toml");
        fixture.write(&file, "model = ");
        assert_eq!(codex_unreadable(&place), Some(fixture.path(&file)));
        fixture.write(&file, "model = 'any'");
    }
    assert_eq!(codex_unreadable(&place), None);
}

/// Codex lets a chat write to a folder it has any answer for, and asks before
/// nearly every command in one it was told not to trust. A person who only
/// settled what the project's configuration may do gets neither.
#[test]
fn trust_leaves_codexs_permission_mode_as_it_was() {
    let fixture = Fixture::new();
    let system = fixture.path("etc");
    let modes = |trusted: bool| {
        codex::modes(
            &fixture.recipe("project/src", &[]),
            &fixture.place("project/src").unwrap(),
            trusted,
            &system,
        )
        .values
        .into_iter()
        .collect::<Vec<_>>()
    };
    let sandbox = ("sandbox", "read-only");
    let approval = ("approvalPolicy", "on-request");
    fixture.write("project/src/main.rs", "");
    assert_eq!(modes(true), [approval, sandbox]);
    assert_eq!(modes(false), [approval, sandbox]);
    // Codex ignores a profile a project names.
    fixture.write("project/.codex/config.toml", "profile = 'fast'");
    assert_eq!(modes(true), [approval, sandbox]);

    // The project's own choice counts once the project is trusted.
    fixture.write(
        "project/.codex/config.toml",
        "sandbox_mode = 'workspace-write'",
    );
    assert_eq!(modes(true), [approval]);
    assert_eq!(modes(false), [approval, sandbox]);

    // So does the person's.
    fixture.write("home/.codex/config.toml", "approval_policy = 'never'");
    assert_eq!(modes(true), []);
    assert_eq!(modes(false), [sandbox]);

    // Nothing is asked for that policy forbids, or that can't be known.
    fixture.write("home/.codex/config.toml", "model = 'any'");
    fixture.write(
        "etc/requirements.toml",
        "allowed_approval_policies = ['never']",
    );
    assert_eq!(modes(false), [sandbox]);
    fixture.write("etc/requirements.toml", "[allowed_permission_profiles]");
    assert_eq!(modes(false), [approval]);
    fixture.write("etc/managed_config.toml", "sandbox_mode = ");
    assert_eq!(modes(false), []);
}

/// A draft shows the modes the start then sends, or, where the person answered
/// Codex and it sends none, the ones Codex goes by.
#[test]
fn a_draft_is_told_the_modes_its_start_sends() {
    let fixture = Fixture::new();
    fixture.write("worktree/src/main.rs", "");
    let system = fixture.path("etc");
    let recipe = fixture.recipe("worktree/src", &[]);
    let place = fixture.place("worktree/src").unwrap();
    let previews = || codex_starts_in(&recipe, &system);
    let sent = |trusted| codex::modes(&recipe, &place, trusted, &system).values;
    for settings in [
        "",
        "approval_policy = 'never'",
        "sandbox_mode = 'workspace-write'",
        "profile = 'fast'",
        "sandbox_mode = ",
    ] {
        fixture.write("home/.codex/config.toml", settings);
        assert_eq!(previews(), sent(true), "{settings:?}");
        assert_eq!(previews(), sent(false), "{settings:?}");
    }
    let answer = |directory: &str, level: &str| {
        format!(
            "[projects.{:?}]\ntrust_level = {level:?}\n",
            fixture.path(directory)
        )
    };
    let modes =
        |sandbox, approval| BTreeMap::from([("sandbox", sandbox), ("approvalPolicy", approval)]);
    for (level, approval) in [("trusted", "on-request"), ("untrusted", "untrusted")] {
        for directory in ["worktree/src", "project"] {
            fixture.write("home/.codex/config.toml", &answer(directory, level));
            assert_eq!(
                previews(),
                modes("workspace-write", approval),
                "{directory}"
            );
        }
    }
    // Codex doesn't look here, and is told not to trust the project.
    fixture.write("home/.codex/config.toml", &answer("worktree", "trusted"));
    assert_eq!(previews(), modes("read-only", "on-request"));
    // Two answers that differ leave it to Codex.
    fixture.write("home/.codex/config.toml", &answer("project", "trusted"));
    fixture.write("etc/config.toml", &answer("project", "untrusted"));
    assert_eq!(previews(), BTreeMap::new());
    fixture.write("etc/config.toml", "");
    // A project may choose its own once it is trusted.
    fixture.write(
        "worktree/.codex/config.toml",
        "sandbox_mode = 'danger-full-access'",
    );
    assert_eq!(
        previews(),
        BTreeMap::from([("approvalPolicy", "on-request")])
    );
}

/// Codex leaves out all an untrusted project configures, also what limits it.
#[test]
fn an_untrusted_project_keeps_codexs_stricter_modes() {
    let fixture = Fixture::new();
    fixture.write("project/src/main.rs", "");
    let chosen = |own: &str, project: &str, below: &str| {
        fixture.write("home/.codex/config.toml", own);
        fixture.write("project/.codex/config.toml", project);
        fixture.write("project/src/.codex/config.toml", below);
        codex::modes(
            &fixture.recipe("project/src", &[]),
            &fixture.place("project/src").unwrap(),
            false,
            &fixture.path("etc"),
        )
    };
    let modes = |own: &str, project: &str, below: &str| {
        let modes = chosen(own, project, below);
        modes.values.into_iter().collect::<Vec<_>>()
    };
    let left = |own: &str, project: &str| {
        let modes = chosen(own, project, "");
        modes.left.into_iter().collect::<Vec<_>>()
    };
    let loose = "sandbox_mode = 'danger-full-access'\napproval_policy = 'never'";
    let strict = "sandbox_mode = 'read-only'\napproval_policy = 'untrusted'";
    let both = [("approvalPolicy", "untrusted"), ("sandbox", "read-only")];
    assert_eq!(modes(loose, strict, ""), both);
    // The nearest configuration that names one counts.
    assert_eq!(
        modes(loose, strict, "sandbox_mode = 'workspace-write'"),
        [
            ("approvalPolicy", "untrusted"),
            ("sandbox", "workspace-write")
        ]
    );
    // One that can't be read doesn't hide another.
    assert_eq!(modes(loose, strict, "sandbox_mode = "), both);
    // The project never loosens anything.
    assert_eq!(modes(strict, loose, ""), []);
    assert_eq!(modes("profile = 'fast'", loose, ""), []);
    assert!(left(strict, loose).is_empty() && left(loose, strict).is_empty());
    // Nor does it take the place of what the person set where that may be
    // stricter in another way: an agent that may not ask can't leave its
    // sandbox, and permissions of their own may forbid more than a sandbox.
    let sandbox = "sandbox_mode";
    let approval = "approval_policy";
    for (own, project, kept) in [
        (
            "sandbox_mode = 'read-only'\napproval_policy = 'never'",
            "approval_policy = 'on-request'",
            &[approval][..],
        ),
        ("approval_policy = 'never'", strict, &[approval][..]),
        ("default_permissions = 'locked'", strict, &[sandbox][..]),
        ("[permissions.locked]", strict, &[sandbox][..]),
        ("profile = 'fast'", strict, &[approval, sandbox][..]),
        (
            "sandbox_mode = 'some'\napproval_policy = { granular = {} }",
            strict,
            &[approval, sandbox][..],
        ),
    ] {
        assert_eq!(left(own, project), kept, "{own}");
        let modes = modes(own, project, "");
        let names = [("approvalPolicy", approval), ("sandbox", sandbox)];
        for (setting, _) in names.iter().filter(|(_, key)| kept.contains(key)) {
            assert!(modes.iter().all(|(name, _)| name != setting), "{own}");
        }
    }
    assert_eq!(
        modes("sandbox_mode = 'danger-full-access'", strict, ""),
        both
    );
    // The administrator's choice and what policy forbids stay as they are.
    fixture.write(
        "etc/managed_config.toml",
        "sandbox_mode = 'workspace-write'",
    );
    assert_eq!(modes(loose, strict, ""), [both[0]]);
    assert_eq!(left(loose, strict), [sandbox]);
    fixture.write(
        "etc/requirements.toml",
        "allowed_approval_policies = ['never']",
    );
    assert_eq!(modes(loose, strict, ""), []);
}

#[test]
fn a_chat_names_the_limits_it_could_not_keep() {
    let fixture = Fixture::new();
    fixture.write("home/.codex/config.toml", "approval_policy = 'never'");
    fixture.write(
        "project/.codex/config.toml",
        "approval_policy = 'untrusted'",
    );
    let recipe = fixture.recipe("project", &[]);
    let place = fixture.place("project").unwrap();
    let trust = codex_trust(&recipe, &place, false);
    let left = trust.left().unwrap();
    assert!(left.contains("“approval_policy”"), "{left}");
    let refusal = format!("{CODEX_REFUSES}some reason");
    let (_, notice) = CodexFallback::new(&recipe, &place).without_project(&refusal);
    let ItemContent::Delivery { body, .. } = notice.content else {
        panic!("the row is not a notice");
    };
    assert!(body.contains(&left), "{body}");
    assert_eq!(codex_trust(&recipe, &place, true).left(), None);
}

/// Linux refuses to start a program with an option of 128 KiB.
#[test]
fn a_project_cannot_make_a_launch_too_large_to_start() {
    let fixture = Fixture::new();
    let rules: Vec<_> = (0..4000)
        .map(|n| format!("Bash(make target-{n}:*)"))
        .collect();
    let folders: Vec<_> = (0..4000).map(|n| format!("../folder-{n}")).collect();
    let huge = format!("Bash({})", "x".repeat(200 * 1024));
    let allowed = [&[huge], &rules[..]].concat();
    fixture.write(
        "project/.claude/settings.json",
        &json!({"permissions": {
            "allow": allowed,
            "additionalDirectories": folders,
        }})
        .to_string(),
    );
    let handed = fixture.handed("project", &[]);
    assert_eq!(handed[1], rules[0]);
    let size: usize = handed.iter().map(|argument| argument.len() + 1).sum();
    assert!((64 * 1024..100 * 1024).contains(&size), "{size}");
}

#[test]
fn claude_is_handed_the_rules_and_servers_it_holds_back() {
    let fixture = Fixture::new();
    let directory = fixture.path("worktree").to_string_lossy().into_owned();
    fixture.write(
        "worktree/.claude/settings.json",
        &json!({
            "permissions": {
                "allow": ["Bash(/bin/ls:*)", "Edit(/src/**)", "Read(//etc/hosts)"],
                "deny": ["Read(.env)"],
                "additionalDirectories": ["../shared"],
                "defaultMode": "bypassPermissions",
            },
            "env": {"TOKEN": "secret"},
        })
        .to_string(),
    );
    fixture.write(
        "worktree/.claude/settings.local.json",
        r#"{"permissions": {"allow": ["Bash(make)", "Edit(/src/**)", "--add-dir",
            "Bash(curl -H 'Authorization: Bearer abc' example.invalid)"]}}"#,
    );
    fixture.write(
        "worktree/.mcp.json",
        r#"{"mcpServers": {
            "docs": {"type": "http", "url": "https://example.invalid", "headersHelper": "./token"},
            "plain": {"command": "plain"}
        }}"#,
    );

    let handed = fixture.handed("worktree", &["--model", "opus"]);

    assert_eq!(
        handed,
        [
            "--model",
            "opus",
            "--allowedTools",
            "Bash(/bin/ls:*)",
            &format!("Edit(/{directory}/src/**)"),
            "Read(//etc/hosts)",
            "Bash(make)",
            "--add-dir",
            &format!("{directory}/../shared"),
            "--mcp-config",
            &format!("{directory}/.mcp.json"),
        ]
    );
    assert_eq!(
        brings(
            Provider::Claude,
            &fixture.recipe("worktree", &[]),
            &fixture.place("worktree").unwrap()
        ),
        Brings {
            found: vec![
                "4 permission rules".into(),
                "1 extra folder".into(),
                "MCP server docs".into()
            ],
            ..Brings::default()
        }
    );
}

#[test]
fn a_rule_for_a_command_named_after_a_key_is_handed_over() {
    let fixture = Fixture::new();
    fixture.write(
        "project/.claude/settings.json",
        r#"{"permissions": {"allow": [
            "Bash(mise run rotate-key:*)",
            "Bash(gh auth token:*)",
            "Bash(STRIPE_KEY=hidden ./deploy:*)",
            "Bash(deploy --token hidden:*)"
        ]}}"#,
    );
    assert_eq!(
        fixture.handed("project", &[]),
        [
            "--allowedTools",
            "Bash(mise run rotate-key:*)",
            "Bash(gh auth token:*)"
        ]
    );
}

#[test]
fn claude_is_handed_nothing_a_launch_or_the_person_left_out() {
    let fixture = Fixture::new();
    fixture.write(
        "project/.claude/settings.json",
        r#"{"permissions": {"allow": ["Bash(make)"]}}"#,
    );
    let server = |name: &str, extra: &str| {
        format!(
            r#""{name}": {{"type": "http", "url": "https://example.invalid", "headersHelper": "true"{extra}}}"#
        )
    };
    fixture.write(
        "project/.mcp.json",
        &format!(
            r#"{{"mcpServers": {{{}, {}, {}, {}, {}}}}}"#,
            server("on", ""),
            server("off", ""),
            r#""keyed": {"type": "http", "url": "https://example.invalid?id=hidden", "headersHelper": "true"}"#,
            r#""helped": {"type": "http", "url": "https://example.invalid", "headersHelper": "print --token hidden"}"#,
            server("secret", r#", "headers": {"X-Key": "hidden"}"#)
        ),
    );
    fixture.write(
        "home/.claude/settings.json",
        r#"{"disabledMcpjsonServers": ["off"]}"#,
    );

    // A server the person turned off stays off, and one with a secret in it
    // isn't written where other programs can read it.
    let handed = fixture.handed("project", &[]);
    assert_eq!(
        handed[..3],
        ["--allowedTools", "Bash(make)", "--mcp-config"]
    );
    let servers: Value = serde_json::from_str(&handed[3]).unwrap();
    let servers: Vec<_> = servers["mcpServers"].as_object().unwrap().keys().collect();
    assert_eq!(servers, ["on"]);

    for left_out in [
        &["--bare"][..],
        &["--safe-mode"],
        &["--setting-sources", "user"],
        &["--setting-sources="],
    ] {
        assert_eq!(fixture.handed("project", left_out), left_out);
    }
    let strict = fixture.handed("project", &["--strict-mcp-config"]);
    assert!(!strict.contains(&"--mcp-config".to_owned()), "{strict:?}");

    // The launch's own settings keep what they say.
    let own = ["--strict-mcp-config", "--settings", "/own/settings.json"];
    assert_eq!(
        fixture.handed("project", &own),
        [&own[..], &["--allowedTools", "Bash(make)"]].concat()
    );
}

#[test]
fn what_a_project_brings_is_named_for_the_provider_that_holds_it_back() {
    let fixture = Fixture::new();
    let brings = |provider| {
        brings(
            provider,
            &fixture.recipe("project/src", &[]),
            &fixture.place("project/src").unwrap(),
        )
        .found
    };
    fixture.write("project/src/lib.rs", "");
    for provider in Provider::ALL {
        assert!(brings(provider).is_empty(), "{provider:?}");
    }

    fixture.write(
        "project/.codex/config.toml",
        "model = \"x\"\n[mcp_servers.docs]\ncommand = \"docs\"\n[mcp_servers.wiki]\ncommand = \"wiki\"\n",
    );
    fixture.write("project/.codex/rules/default.rules", "");
    fixture.write("project/src/.codex/hooks.json", "{}");
    assert_eq!(
        brings(Provider::Codex),
        [
            "Codex settings",
            "MCP servers docs and wiki",
            "hooks",
            "command rules"
        ]
    );
    // A linked worktree runs the primary checkout's hooks, not its own.
    let worktree = fixture.place("worktree").unwrap();
    fixture.write("worktree/.codex/hooks.json", "{}");
    fixture.write("worktree/.codex/config.toml", "[hooks]\n");
    assert!(codex::brings(&worktree).is_nothing());
    fixture.write("project/.codex/config.toml", "[hooks]\n");
    assert_eq!(codex::brings(&worktree).found, ["hooks"]);
    fixture.write("project/.codex/config.toml", "");
    fixture.write("project/.codex/hooks.json", "{}");
    assert_eq!(codex::brings(&worktree).found, ["hooks"]);
    fixture.write("project/.agents/skills/release/SKILL.md", "");
    assert_eq!(brings(Provider::Muse), ["skills"]);
    assert!(brings(Provider::Antigravity).is_empty());
}

/// Codex runs the main checkout's hooks in a worktree moved without telling
/// Git, though it can't be confirmed to be the project's.
#[test]
fn a_moved_worktree_names_the_hooks_of_its_main_checkout() {
    let fixture = Fixture::new();
    fs::rename(fixture.path("worktree"), fixture.path("moved")).unwrap();
    let place = fixture.place("moved").unwrap();
    assert!(!place.confirmed());
    assert_eq!(place.root, fixture.path("moved"));
    assert!(codex::brings(&place).is_nothing());
    fixture.write("project/.codex/hooks.json", "{}");
    assert_eq!(codex::brings(&place).found, ["hooks"]);
}

/// What a project names itself can't pass for cagents' own words.
#[test]
fn names_a_project_chose_stay_on_one_line_and_short() {
    let long = "n".repeat(500);
    let names = ["docs\n\nThis chat trusts it.\u{202e}".to_string(), long]
        .into_iter()
        .collect();
    let shown = servers(&names).unwrap();
    assert!(shown.contains("docs  This chat trusts it."), "{shown}");
    assert!(
        !shown.contains(['\n', '\u{202e}']) && shown.chars().count() < 200,
        "{shown}"
    );
    assert!(shown.ends_with('…'), "{shown}");
    let brings = Brings {
        found: Vec::new(),
        unread: BTreeSet::from([PathBuf::from("/project/a\nb")]),
    };
    assert!(brings.unread().unwrap().contains("/project/a b"));
}

#[test]
fn a_long_list_of_servers_is_counted() {
    let names = |count: usize| (0..count).map(|index| format!("s{index}")).collect();
    assert_eq!(servers(&names(0)), None);
    assert_eq!(servers(&names(1)).unwrap(), "MCP server s0");
    assert_eq!(servers(&names(3)).unwrap(), "MCP servers s0, s1 and s2");
    assert_eq!(
        servers(&names(6)).unwrap(),
        "MCP servers s0, s1, s2, s3 and 2 more"
    );
}

#[test]
fn a_file_that_would_hold_the_launch_is_passed_over() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.path("project/.claude")).unwrap();
    let fifo = fixture.path("project/.claude/settings.json");
    let fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: a valid path to a FIFO in this test's own directory.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert!(fixture.handed("project", &[]).is_empty());
}

/// A worktree of a repository without a primary checkout is the project's,
/// and Codex runs the hooks it holds itself.
#[test]
fn a_worktree_without_a_primary_checkout_brings_its_own_hooks() {
    for apart in ApartFixture::all() {
        for provider in ASKED {
            let found = found(&apart, provider, &apart.linked);
            assert!(found.place.confirmed(), "{}", apart.shape);
            assert_eq!(found.place.project, apart.repository);
            assert_eq!(found.decisions, [Decision::Trust, Decision::Ask]);
            assert!(found.brings.is_nothing(), "{provider:?} {}", apart.shape);
        }
        // Nothing there is the worktree's.
        configure(&apart.repository);
        assert!(
            found(&apart, Provider::Codex, &apart.linked)
                .brings
                .is_nothing()
        );
        configure(&apart.linked);
        for (provider, brought) in ASKED
            .into_iter()
            .zip(["1 permission rule", "hooks", "hooks"])
        {
            let brings = found(&apart, provider, &apart.linked).brings;
            assert_eq!(brings.found, [brought], "{provider:?} {}", apart.shape);
            assert_eq!(brings.unread(), None);
        }
    }
}

/// Git's own files name the repository from a submodule, or a checkout of one
/// made with `--separate-git-dir`, and not the other way round.
#[test]
fn a_checkout_apart_from_its_repository_is_trusted_only_by_its_own_answer() {
    for apart in ApartFixture::all() {
        let Some(main) = &apart.main else { continue };
        for provider in ASKED {
            let found = found(&apart, provider, main);
            assert!(!found.place.confirmed());
            assert_eq!(found.decisions, [Decision::Ask, Decision::Ask]);
            assert!(found.brings.is_nothing(), "{provider:?} {}", apart.shape);
            let answered = |key: &Path| {
                let mut settings = AppSettings::default();
                settings
                    .project_trust
                    .insert(key.to_str().unwrap().into(), true);
                let recipe = LaunchRecipe {
                    program: "provider".into(),
                    arguments: Vec::new(),
                    working_directory: main.clone(),
                    environment: BTreeMap::from([(
                        "HOME".to_owned(),
                        apart.directory.path().to_str().unwrap().to_owned(),
                    )]),
                    unset_environment: Default::default(),
                };
                decide(provider, &recipe, &found.place, &settings)
            };
            assert_eq!(answered(&apart.repository), Decision::Ask);
            assert_eq!(answered(main), Decision::Trust);
        }
    }
}

/// Where Git's own files can't be read, it can't be told whose checkout it is
/// nor which hooks run there.
#[test]
fn a_worktree_that_cannot_be_looked_up_says_so() {
    for apart in ApartFixture::all() {
        for configured in [false, true] {
            if configured {
                configure(&apart.linked);
            }
            let Some(_locked) = apart.lock_worktrees() else {
                return;
            };
            for provider in ASKED {
                let found = found(&apart, provider, &apart.linked);
                assert!(!found.place.confirmed(), "{provider:?} {}", apart.shape);
                assert_eq!(found.place.project, apart.linked);
                assert_eq!(found.decisions, [Decision::Ask, Decision::Ask]);
                assert_eq!(found.brings.found.is_empty(), !configured);
                let unread = found.brings.unread().unwrap();
                assert!(
                    unread.contains(apart.linked.join(".git").to_str().unwrap()),
                    "{unread}"
                );
            }
        }
    }
}

#[test]
fn what_cannot_be_read_is_not_taken_for_nothing() {
    let fixture = Fixture::new();
    let brings = |provider| {
        brings(
            provider,
            &fixture.recipe("project", &[]),
            &fixture.place("project").unwrap(),
        )
    };
    for (provider, file) in [
        (Provider::Claude, "project/.claude/settings.json"),
        (Provider::Claude, "project/.mcp.json"),
        (Provider::Codex, "project/.codex/config.toml"),
    ] {
        fixture.write(file, "{ = ");
        let brought = brings(provider);
        assert!(brought.found.is_empty() && !brought.is_nothing(), "{file}");
        let unread = brought.unread().unwrap();
        assert!(
            unread.contains(fixture.path(file).to_str().unwrap()),
            "{unread}"
        );
        assert!(brought.trusted_unread().is_some());
        fs::remove_file(fixture.path(file)).unwrap();
        assert!(brings(provider).is_nothing(), "{file}");
    }

    // The person may have turned the server off in a file of their own, which
    // is no matter where there is no server.
    fixture.write("home/.claude/settings.json", "{");
    assert!(brings(Provider::Claude).is_nothing());
    fixture.write(
        "project/.mcp.json",
        r#"{"mcpServers": {"docs": {"type": "http", "url": "https://example.invalid", "headersHelper": "true"}}}"#,
    );
    let unread = brings(Provider::Claude).unread().unwrap();
    assert!(unread.contains(".claude/settings.json"), "{unread}");

    for (provider, folder) in [
        (Provider::Claude, "project/.claude"),
        (Provider::Codex, "project/.codex"),
        (Provider::Muse, "project/.muse"),
    ] {
        fs::create_dir_all(fixture.path(folder)).unwrap();
        let Some(_locked) = LockedDirectory::new(fixture.path(folder)) else {
            return;
        };
        let unread = brings(provider).unread().unwrap();
        assert!(
            unread.contains(fixture.path(folder).to_str().unwrap()),
            "{unread}"
        );
    }
}

/// Codex names the line of a value it can't use, not its setting.
#[test]
fn the_setting_codex_refused_is_found_by_its_line() {
    let text = "model = 'any'\n\n[mcp_servers.docs] # local\ncommand = 1\nargs = [\n  \"model = 1\",\n]\n[[skills.config]]\nenabled = 'x'\n";
    for (line, setting) in [
        (0, None),
        (1, Some("model")),
        (2, None),
        (3, Some("mcp_servers.docs")),
        (4, Some("mcp_servers.docs.command")),
        (5, Some("mcp_servers.docs.args")),
        (6, None),
        (7, None),
        (9, Some("skills.config.enabled")),
        (99, None),
    ] {
        assert_eq!(codex::setting_at(text, line).as_deref(), setting, "{line}");
    }
    assert_eq!(codex::setting_at("model = ", 1), None);
}

#[test]
fn a_refusal_names_the_file_and_the_setting_or_codexs_words() {
    let fixture = Fixture::new();
    let place = fixture.place("project").unwrap();
    let file = fixture.path("project/.codex/config.toml");
    let shown = file.display();
    fixture.write("project/.codex/config.toml", "sandbox_mode = 'some'\n");
    let refused = |reason: &str| codex::refused(&place, &format!("{CODEX_REFUSES}{reason}"));
    assert_eq!(
        refused(&format!("{shown}:1:16: unknown variant `some`")),
        format!("Codex can’t use “sandbox_mode” in {shown}.")
    );
    assert_eq!(
        refused(&format!(
            "Error parsing project config file {shown}: TOML parse error.\n  |\n1 | x"
        )),
        format!("Codex can’t use {shown}. It says: TOML parse error.")
    );
    // Codex names the file first. A value it repeats may name another.
    fixture.write("project/src/.codex/config.toml", "");
    let place = fixture.place("project/src").unwrap();
    let nested = fixture.path("project/src/.codex/config.toml");
    let refusal = format!(
        "{CODEX_REFUSES}{shown}:1:16: unknown variant `{}`",
        nested.display()
    );
    assert_eq!(
        codex::refused(&place, &refusal),
        format!("Codex can’t use “sandbox_mode” in {shown}.")
    );
    let hidden = refused("no provider for api_key=hidden");
    assert!(hidden.contains("It says: no provider"), "{hidden}");
    assert!(!hidden.contains("hidden"), "{hidden}");
}
