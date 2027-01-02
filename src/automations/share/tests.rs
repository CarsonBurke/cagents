use super::*;
use crate::automations::{Schedule, SchedulePattern, builtin};
use serde_json::{Value, json};

pub(in crate::automations) fn definition() -> Definition {
    Definition {
        name: "Daily review".into(),
        prompt: "Review the changes.".into(),
        agent: Spec {
            provider: Provider::Claude,
            account: None,
            target: folder(),
            surface: Surface::Chat,
            model: Some("haiku".into()),
            permission_mode: Some("plan".into()),
            reasoning_effort: Some("low".into()),
        },
        when: When::Schedule(Schedule {
            pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
            timezone: "America/Vancouver".into(),
        }),
        session_mode: SessionMode::Fresh,
        reuse_minutes: None,
        account_chosen: false,
        command: None,
        precheck: None,
        visibility: None,
        builtin: None,
        bot: BotOptions::default(),
    }
}

fn folder() -> Target {
    Target {
        repository: "/home/someone/web/.git".into(),
        directory: "/home/someone/web".into(),
        placement: None,
    }
}

fn web() -> Project {
    Project {
        name: "web".into(),
        remote: Some("github.com/acme/web".into()),
    }
}

/// `definition` as its file brings it back for the same folder.
fn there_and_back(definition: &Definition) -> Definition {
    let file = write(vec![Shared::new(definition, Some(web()))]).unwrap();
    read(file.as_bytes()).unwrap()[0].definition(folder())
}

fn file(change: impl FnOnce(&mut Value)) -> Vec<u8> {
    let text = write(vec![Shared::new(&definition(), Some(web()))]).unwrap();
    let mut file: Value = serde_json::from_str(&text).unwrap();
    change(&mut file);
    serde_json::to_vec(&file).unwrap()
}

#[test]
fn every_kind_of_trigger_comes_back_as_it_was() {
    let schedule = |pattern| {
        When::Schedule(Schedule {
            pattern,
            timezone: "Europe/Berlin".into(),
        })
    };
    let shell = When::ShellCommand {
        command: "test -e \"$HOME/go\"\necho 'ready'".into(),
        interval_seconds: 90,
        timeout_seconds: 7,
    };
    let external = When::External {
        label: Some("CI".into()),
    };
    for when in [
        schedule(SchedulePattern::Hourly { minute: 5 }),
        schedule(SchedulePattern::Daily { hour: 1, minute: 2 }),
        schedule(SchedulePattern::Weekdays { hour: 3, minute: 4 }),
        schedule(SchedulePattern::Weekly {
            weekday: 7,
            hour: 5,
            minute: 6,
        }),
        schedule(SchedulePattern::Cron {
            expression: "0 9 * * 1-5".into(),
        }),
        When::PullRequestMerged {
            scope: PromptScope::Project,
        },
        When::PullRequestMerged {
            scope: PromptScope::Everywhere,
        },
        When::StewardQueue {
            scope: PromptScope::Project,
            at_once: 2,
        },
        When::External { label: None },
        external.clone(),
        shell.clone(),
    ] {
        let mut definition = definition();
        definition.when = when;
        assert_eq!(there_and_back(&definition), definition);
    }
    let mut several = definition();
    several.bot.extra_triggers = vec![external, shell];
    several.precheck = Some(crate::automations::Precheck {
        command: "git fetch".into(),
        timeout_seconds: 30,
    });
    several.session_mode = SessionMode::Reuse;
    several.reuse_minutes = Some(45);
    several.agent.surface = Surface::Terminal;
    assert_eq!(there_and_back(&several), several);

    let mut reviewer = definition();
    reviewer.when = When::PermissionPrompt {
        scope: PromptScope::Everywhere,
    };
    reviewer.agent.permission_mode = Some(crate::agent::claude::READ_ONLY.into());
    reviewer.bot.project_agnostic = true;
    let mut expected = reviewer.clone();
    expected.agent.target = no_folder();
    assert_eq!(there_and_back(&reviewer), expected);
}

/// People keep these files: what one says may not come to be read otherwise,
/// whatever becomes of the names things are stored under.
#[test]
fn the_format_stays_as_it_is() {
    let mut definition = definition();
    definition.bot.extra_triggers = vec![
        When::Schedule(Schedule {
            pattern: SchedulePattern::Hourly { minute: 5 },
            timezone: "UTC".into(),
        }),
        When::Schedule(Schedule {
            pattern: SchedulePattern::Weekdays { hour: 3, minute: 4 },
            timezone: "UTC".into(),
        }),
        When::Schedule(Schedule {
            pattern: SchedulePattern::Weekly {
                weekday: 7,
                hour: 5,
                minute: 6,
            },
            timezone: "UTC".into(),
        }),
        When::Schedule(Schedule {
            pattern: SchedulePattern::Cron {
                expression: "0 9 * * 1-5".into(),
            },
            timezone: "UTC".into(),
        }),
        When::PermissionPrompt {
            scope: PromptScope::Project,
        },
        When::PullRequestMerged {
            scope: PromptScope::Everywhere,
        },
        When::StewardQueue {
            scope: PromptScope::Project,
            at_once: 2,
        },
        When::External {
            label: Some("CI".into()),
        },
        When::ShellCommand {
            command: "true".into(),
            interval_seconds: 90,
            timeout_seconds: 7,
        },
    ];
    definition.precheck = Some(crate::automations::Precheck {
        command: "git fetch".into(),
        timeout_seconds: 30,
    });
    definition.session_mode = SessionMode::Reuse;
    definition.reuse_minutes = Some(45);
    definition.agent.surface = Surface::Terminal;
    definition.command = Some(CommandChoice {
        id: Uuid::nil(),
        name: "Look into".into(),
        revision: None,
        input: Some("flaky tests".into()),
        question: Some("Which?".into()),
    });
    let file = json!({
        "name": "Daily review",
        "project": { "name": "web", "remote": "github.com/acme/web" },
        "triggers": [
            { "schedule": {
                "pattern": { "daily": { "hour": 9, "minute": 0 } },
                "timezone": "America/Vancouver",
            } },
            { "schedule": { "pattern": { "hourly": { "minute": 5 } }, "timezone": "UTC" } },
            { "schedule": {
                "pattern": { "weekdays": { "hour": 3, "minute": 4 } },
                "timezone": "UTC",
            } },
            { "schedule": {
                "pattern": { "weekly": { "weekday": 7, "hour": 5, "minute": 6 } },
                "timezone": "UTC",
            } },
            { "schedule": {
                "pattern": { "cron": { "expression": "0 9 * * 1-5" } },
                "timezone": "UTC",
            } },
            { "permission_prompt": { "scope": "project" } },
            { "pull_request_merged": { "scope": "everywhere" } },
            { "steward_queue": { "scope": "project", "at_once": 2 } },
            { "external": { "label": "CI" } },
            { "shell_command": {
                "command": "true",
                "interval_seconds": 90,
                "timeout_seconds": 7,
            } },
        ],
        "instructions": "Review the changes.",
        "command": { "name": "Look into", "input": "flaky tests", "question": "Which?" },
        "precheck": { "command": "git fetch", "timeout_seconds": 30 },
        "provider": "claude",
        "model": "haiku",
        "effort": "low",
        "permission_mode": "plan",
        "terminal": true,
        "reuse_chat": { "idle_minutes": 45 },
    });
    let shared = Shared::new(&definition, Some(web()));
    assert_eq!(serde_json::to_value(&shared).unwrap(), file);
    assert_eq!(serde_json::from_value::<Shared>(file).unwrap(), shared);

    let providers = Provider::ALL.map(|provider| {
        definition.agent.provider = provider;
        let file = serde_json::to_value(Shared::new(&definition, None)).unwrap();
        file["provider"].as_str().unwrap().to_owned()
    });
    assert_eq!(
        providers,
        ["omp", "claude", "codex", "agy", "muse", "opencode", "vibe"]
    );
}

#[test]
fn a_file_holds_nothing_of_the_computer_it_was_made_on() {
    let mut definition = definition();
    definition.agent.account = Some("claude/system".parse().unwrap());
    definition.account_chosen = true;
    definition.builtin = Some(builtin::Reference {
        key: builtin::MERGED_WORKTREES.into(),
        version: 1,
    });
    definition.bot.pinned = true;
    definition.agent.target.placement = Some(crate::agent_execution::Placement::Channel(
        crate::model::ChannelId::new(),
    ));
    let written = write(vec![Shared::new(&definition, Some(web()))]).unwrap();
    let file: Value = serde_json::from_str(&written).unwrap();
    assert_eq!(
        file,
        json!({
            "format": "cagents-automations",
            "version": 1,
            "automations": [{
                "name": "Daily review",
                "project": {"name": "web", "remote": "github.com/acme/web"},
                "triggers": [{"schedule": {
                    "pattern": {"daily": {"hour": 9, "minute": 0}},
                    "timezone": "America/Vancouver",
                }}],
                "instructions": "Review the changes.",
                "provider": "claude",
                "model": "haiku",
                "effort": "low",
                "permission_mode": "plan",
            }],
        })
    );
    // A project that was closed goes by its folder's name alone.
    let shared = Shared::new(&definition, None);
    assert_eq!(
        shared.project,
        Some(Project {
            name: "web".into(),
            remote: None,
        })
    );
}

fn saved_command(prompt: &str) -> crate::commands::Command {
    use crate::commands::{Accepts, Accounts, Command, CreatedBy, Session};
    Command {
        id: Uuid::from_u128(5),
        revision: 7,
        definition: crate::commands::Definition {
            name: "Look into".into(),
            description: String::new(),
            accepts: Accepts::Nothing,
            prompt: prompt.into(),
            input_label: Some("Focus".into()),
            variants: vec![],
            accounts: Accounts::Auto,
            session: Session::Foreground,
        },
        created_by: CreatedBy::User,
    }
}

/// What a saved command says ends with the folder's path where it names it.
#[test]
fn a_saved_command_goes_along_as_its_words_and_is_followed_only_if_it_says_the_same() {
    let command = saved_command("Look into {{input}} in {{project}}.");
    let choice = CommandChoice {
        id: command.id,
        name: "Look into".into(),
        revision: Some(7),
        input: Some("flaky tests".into()),
        question: Some("Focus".into()),
    };
    let mut definition = definition();
    for directory in ["/home/someone/web", "/home/some \"one\"/wéb\u{200b}"] {
        definition.agent.target.directory = directory.into();
        definition.prompt = command
            .definition
            .render_unattended(Path::new(directory), Some("flaky tests"), Some("Focus"))
            .unwrap();
        definition.command = Some(choice.clone());
        let written = write(vec![Shared::new(&definition, Some(web()))]).unwrap();
        assert!(!written.contains("/home/some"), "{written}");
        let shared = read(written.as_bytes()).unwrap().remove(0);
        assert!(shared.instructions.contains("Look into flaky tests in"));
        assert_eq!(shared.definition(folder()).command, None);
        assert_eq!(shared.follows(&command), Some(choice.clone()));

        let mut other = command.clone();
        other.definition.prompt = "Delete {{input}} in {{project}}.".into();
        assert_eq!(shared.follows(&other), None);
        let mut other = command.clone();
        other.definition.name = "Look at".into();
        assert_eq!(shared.follows(&other), None);
    }

    // Words for a question it doesn't ask are left behind.
    let mut plain = saved_command("Look around.");
    plain.definition.input_label = None;
    definition.prompt = "Look around.".into();
    let shared = Shared::new(&definition, Some(web()));
    let followed = shared.follows(&plain).unwrap();
    assert_eq!((followed.input, followed.question), (None, None));
}

#[test]
fn what_a_file_says_that_this_version_does_not_know_is_refused() {
    let refusal = |change: fn(&mut Value)| read(&file(change)).unwrap_err();
    assert!(read(&file(|_| {})).is_ok());
    assert_eq!(
        read(b"{\"name\": \"Daily review\"}").unwrap_err(),
        "cagents didn't export this file"
    );
    // Told apart before anything else, which a newer version may write anew.
    assert_eq!(
        refusal(|file| {
            file["version"] = json!(2);
            file["automations"] = json!("elsewhere");
        }),
        "A newer cagents wrote this file. Update cagents to import it."
    );
    assert_eq!(
        refusal(|file| file["version"] = json!(0)),
        "Unknown file version 0"
    );
    for (field, change) in [
        (
            "signed",
            (|file: &mut Value| file["signed"] = json!(true)) as fn(&mut Value),
        ),
        ("enabled", |file| {
            file["automations"][0]["enabled"] = json!(true);
        }),
        ("account", |file| {
            file["automations"][0]["account"] = json!("claude/system");
        }),
        ("folder", |file| {
            file["automations"][0]["project"]["folder"] = json!("/etc");
        }),
        ("run_missed", |file| {
            file["automations"][0]["triggers"][0]["schedule"]["run_missed"] = json!(true);
        }),
        ("second", |file| {
            file["automations"][0]["triggers"][0]["schedule"]["pattern"]["daily"]["second"] =
                json!(0);
        }),
        ("webhook", |file| {
            file["automations"][0]["triggers"][0] = json!({"webhook": {}});
        }),
        ("gpt", |file| {
            file["automations"][0]["provider"] = json!("gpt");
        }),
    ] {
        let refusal = refusal(change);
        assert!(refusal.contains(&format!("`{field}`")), "{refusal}");
        assert!(refusal.contains("Update cagents"), "{refusal}");
    }
}

#[test]
fn a_hostile_file_is_refused_in_one_short_plain_line() {
    let plain = |refusal: &str| {
        assert!(refusal.chars().count() < 4000, "{}", refusal.len());
        assert!(!refusal.chars().any(is_hidden), "{refusal:?}");
        assert!(!refusal.contains('\n'), "{refusal:?}");
    };
    plain(
        &read(&file(|file| {
            file["\u{1b}[2J\u{202e}\nSaved."] = json!(1);
        }))
        .unwrap_err(),
    );
    plain(
        &read(&file(|file| {
            file["automations"][0]["\u{1b}".repeat(100_000)] = json!(1);
        }))
        .unwrap_err(),
    );
    plain(&read(&vec![b'['; 100_000]).unwrap_err());
    assert_eq!(
        read(&vec![b' '; MAX_FILE_BYTES + 1]).unwrap_err(),
        "The file is larger than 96 MiB"
    );
    let refused = [
        file(|file| file["automations"] = json!([])),
        file(|file| {
            let one = file["automations"][0].clone();
            file["automations"] = json!(vec![one; MAX_AUTOMATIONS + 1]);
        }),
        file(|file| file["automations"][0]["triggers"] = json!([])),
        file(|file| file["automations"][0]["name"] = json!("Review\nPermissions: Ask")),
        file(|file| file["automations"][0]["instructions"] = json!(" ")),
        file(|file| file["automations"][0]["project"]["name"] = json!("web\u{1b}[2K")),
        file(|file| file["automations"][0]["permission_mode"] = json!("workspace-write-never")),
        file(|file| file["automations"][0]["effort"] = json!("low --yolo")),
        // What the daemon would refuse only once others were added.
        file(|file| {
            file["automations"][0]["triggers"][0]["schedule"]["timezone"] = json!("Mars/Olympus");
        }),
        file(|file| {
            file["automations"][0]["triggers"][0]["schedule"]["pattern"] =
                json!({"cron": {"expression": "0 9 31 2 *"}});
        }),
        // One without a project has none for a trigger to be limited to.
        file(|file| {
            file["automations"][0]["project"] = Value::Null;
            file["automations"][0]["triggers"][0] =
                json!({"pull_request_merged": {"scope": "project"}});
        }),
        file(|file| {
            file["automations"][0]["triggers"][0] = json!({"shell_command": {
                "command": "true", "interval_seconds": 1, "timeout_seconds": 1,
            }});
        }),
    ];
    for bytes in refused {
        plain(&read(&bytes).unwrap_err());
    }
}

#[test]
fn a_file_shows_a_reader_what_draws_nothing() {
    let mut definition = definition();
    definition.prompt = "Read.\u{202e}\u{e0041}\n\tThen stop. 👩\u{200d}🚀".into();
    let written = write(vec![Shared::new(&definition, Some(web()))]).unwrap();
    assert!(
        written.contains(r"Read.\u202e\udb40\udc41\n\tThen"),
        "{written}"
    );
    assert_eq!(there_and_back(&definition), definition);
}

#[test]
fn a_remote_is_named_the_same_everywhere_and_gives_nothing_away() {
    for address in [
        "https://github.com/Acme/Web.git",
        "https://someone:secret@github.com/acme/web",
        "https://github.com/acme/web?token=secret#part",
        "git@github.com:acme/web.git",
        "someone@github.com:/acme/web/",
        "ssh://git@github.com:22/acme/web.git",
    ] {
        assert_eq!(
            remote_identity(address).as_deref(),
            Some("github.com/acme/web"),
            "{address}"
        );
    }
    for address in [
        "/srv/git/web.git",
        "../web",
        "file:///srv/git/web.git",
        "./with:colon",
        "work-github:acme/web",
        "git@localhost:acme/web",
        "https://192.168.1.4/acme/web",
        "http://[::1]/acme/web",
        "git@builder.local:acme/web",
        "https://github.com/",
        "helper::https://github.com/acme/web",
        "",
    ] {
        assert_eq!(remote_identity(address), None, "{address}");
    }
}

#[test]
fn a_project_is_found_by_its_remote_then_by_a_name_only_it_has() {
    let open = |name: &str, remotes: &[&str]| OpenProject {
        name: name.into(),
        remotes: remotes.iter().map(|remote| (*remote).into()).collect(),
    };
    let (ours, other) = ("github.com/acme/web", "github.com/else/web");
    let find = |open: &[OpenProject]| web().find(open);
    assert_eq!(
        find(&[open("web", &[other]), open("site", &[ours])]),
        Some(1)
    );
    // A fork keeps the original beside its own.
    assert_eq!(find(&[open("web", &[other, ours])]), Some(0));
    assert_eq!(
        find(&[open("site", &[ours]), open("web", &[ours])]),
        Some(1)
    );
    assert_eq!(find(&[open("site", &[ours]), open("page", &[ours])]), None);
    assert_eq!(find(&[open("web", &[]), open("site", &[other])]), Some(0));
    assert_eq!(find(&[open("web", &[]), open("web", &[])]), None);
    // Its name alone doesn't make another repository the project.
    assert_eq!(find(&[open("web", &[other])]), None);
    let unnamed = Project {
        name: "web".into(),
        remote: None,
    };
    assert_eq!(unnamed.find(&[open("web", &[other])]), Some(0));
    assert_eq!(unnamed.find(&[]), None);
    // Where the person gave a folder, a name decides nothing.
    assert_eq!(unnamed.find_by_remote(&[open("web", &[])]), None);
    assert_eq!(web().find_by_remote(&[open("web", &[])]), None);
    assert_eq!(web().find_by_remote(&[open("site", &[ours])]), Some(0));
}

#[test]
fn images_go_along_whole_and_are_called_what_they_are_called_there() {
    use crate::chat::attachment_assets as assets;
    assets::with_test_image(|page| {
        let annotated = assets::test_image("annotated");
        let of = |image: &crate::chat::Attachment| image.reference.clone().unwrap();
        let (page, annotated) = (of(&page), of(&annotated));
        let mut definition = definition();
        definition.prompt = format!("{} as in {}", annotated.token(), page.token());
        definition.bot.images = Some(vec![page.clone(), annotated.clone()]);
        let gathered = gather(
            [(Uuid::nil(), &definition)],
            |_| Some(web()),
            |image| assets::read(image, usize::MAX >> 1).map_err(Into::into),
        );
        assert!(gathered.left_out.is_empty(), "{:?}", gathered.left_out);
        let file = write(gathered.shared).unwrap();
        // Nothing of where or as what this computer keeps them.
        for private in [&page, &annotated] {
            assert!(!file.contains(&private.id.to_string()));
            assert!(!file.contains(&private.device.to_string()));
        }

        // Another computer's numbers, one of them that of the other image.
        let shared = read(file.as_bytes()).unwrap().remove(0);
        let kept = |image: &ImageReference, number| ImageReference {
            id: Uuid::new_v4(),
            number,
            ..image.clone()
        };
        let there = vec![kept(&page, annotated.number), kept(&annotated, 9)];
        let imported = shared.with_images(shared.definition(folder()), there.clone());
        assert_eq!(
            imported.prompt,
            format!("[Image 9] as in [Image {}]", annotated.number)
        );
        assert_eq!(imported.images(), there);
        assert_eq!(imported.validate(), Ok(()));

        // One picture pasted twice, which a store that has it gives once.
        let twice = vec![page.clone(), page.clone()];
        let imported = shared.with_images(shared.definition(folder()), twice);
        assert_eq!(imported.prompt, format!("{0} as in {0}", page.token()));
        assert_eq!(imported.images(), std::slice::from_ref(&page));
        assert_eq!(imported.validate(), Ok(()));
    });
}

#[test]
fn a_bot_whose_image_cannot_be_read_is_left_out_and_says_why() {
    crate::chat::attachment_assets::with_test_image(|page| {
        let mut definition = definition();
        definition.bot.images = Some(vec![page.reference.unwrap()]);
        let gathered = gather(
            [(Uuid::nil(), &definition)],
            |_| Some(web()),
            |_| Err("Image 1 is missing".into()),
        );
        assert!(gathered.shared.is_empty());
        assert_eq!(gathered.left_out.len(), 1);
        assert_eq!(gathered.left_out[0].1, "Image 1 is missing");
    });
}

#[test]
fn a_file_cannot_name_an_image_it_does_not_hold() {
    let png = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        crate::chat::attachment_assets::fixture_bytes("page"),
    );
    let with = |image: Value| {
        read(&file(|file| {
            file["automations"][0]["images"] = image;
        }))
    };
    let image = json!({ "number": 1, "name": "page.png", "data": png });
    assert!(with(json!([image])).is_ok());
    assert!(with(json!([{ "number": 1, "name": "x", "path": "/etc/passwd" }])).is_err());
    assert!(with(json!([{ "number": 1, "name": "x", "data": "L2V0Yy9wYXNzd2Q=" }])).is_err());
    assert!(with(json!([image, image])).is_err());
    assert!(with(json!(vec![image; 33])).is_err());
}
