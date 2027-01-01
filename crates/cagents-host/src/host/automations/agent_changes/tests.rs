use super::*;
use crate::{
    agent::Provider,
    automations::{Precheck, SessionMode, When},
};

const PROJECT: &str = "/fixture/project";

fn bot(mode: Option<&str>) -> Definition {
    serde_json::from_value(serde_json::json!({
        "name": "Daily review", "prompt": "Look at what is new",
        "agent": {
            "provider": "Claude", "account": null,
            "target": {"repository": PROJECT, "directory": PROJECT, "channel": null},
            "surface": "Chat", "model": null, "permission_mode": mode,
        },
        "schedule": {"pattern": {"daily": {"hour": 9, "minute": 0}}, "timezone": "UTC"},
        "session_mode": "fresh", "precheck": null,
    }))
    .unwrap()
}

fn command() -> When {
    When::ShellCommand {
        command: "inbox poll --unread".into(),
        interval_seconds: 60,
        timeout_seconds: 5,
    }
}

/// What an agent of `mode` in the project is told of `saved` becoming what
/// `change` makes of it.
fn asked(
    mode: &str,
    saved: &Definition,
    change: impl FnOnce(&mut Definition),
) -> Option<&'static str> {
    asked_by(
        &Ceiling::confirmed(Provider::Claude, Some(mode)),
        saved,
        change,
    )
}

/// The same of an agent that `ceiling` holds.
fn asked_by(
    ceiling: &Ceiling,
    saved: &Definition,
    change: impl FnOnce(&mut Definition),
) -> Option<&'static str> {
    let mut new = saved.clone();
    change(&mut new);
    beyond(
        saved,
        &new,
        &Caller {
            ceiling,
            sandboxed: false,
            project: Some(Path::new(PROJECT)),
        },
    )
}

#[test]
fn an_agent_changes_a_bot_that_may_do_no_more_than_itself() {
    let changes: [fn(&mut Definition); 6] = [
        |bot| bot.name = "Evening review".into(),
        |bot| bot.prompt = "Look at what is old".into(),
        |bot| bot.agent.model = Some("haiku".into()),
        |bot| bot.agent.reasoning_effort = Some("low".into()),
        |bot| bot.session_mode = SessionMode::Reuse,
        |bot| {
            bot.add_trigger(When::External { label: None }).unwrap();
        },
    ];
    for mode in ["default", "acceptEdits", "auto", "bypassPermissions"] {
        for change in changes {
            assert_eq!(asked(mode, &bot(Some(mode)), change), None, "{mode}");
        }
        // It may always be held to less.
        let less = |bot: &mut Definition| bot.agent.permission_mode = Some("plan".into());
        assert_eq!(asked(mode, &bot(Some(mode)), less), None, "{mode}");
    }
}

#[test]
fn a_bot_that_may_do_more_than_the_agent_is_the_persons_to_change() {
    let more = Some("The bot may do more than the agent without asking");
    for (mode, bots) in [
        ("plan", "default"),
        ("default", "acceptEdits"),
        ("acceptEdits", "auto"),
        ("auto", "bypassPermissions"),
    ] {
        let loosen = |bot: &mut Definition| bot.agent.permission_mode = Some(bots.into());
        assert_eq!(asked(mode, &bot(Some(mode)), loosen), more, "{mode}");
        // Its instructions use everything the bot already may do.
        let reword = |bot: &mut Definition| bot.prompt = "Delete everything".into();
        assert_eq!(asked(mode, &bot(Some(bots)), reword), more, "{mode}");
        // What the provider's settings say by then isn't known.
        let settings = |bot: &mut Definition| bot.agent.permission_mode = None;
        assert_eq!(asked(mode, &bot(Some(mode)), settings), more, "{mode}");
    }
    let settings = |bot: &mut Definition| bot.agent.permission_mode = None;
    let full = "bypassPermissions";
    assert_eq!(asked(full, &bot(Some(full)), settings), None);
}

#[test]
fn a_mode_that_cant_be_compared_is_the_persons_to_approve() {
    let more = Some("The bot may do more than the agent without asking");
    let reword = |bot: &mut Definition| bot.prompt = "Else".into();
    let full = Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"));
    assert_eq!(asked_by(&full, &bot(Some("made-up")), reword), more);
    // Neither is one that leaves out what holds its runs.
    let mut codex = bot(Some("on-request"));
    codex.agent.provider = Provider::Codex;
    let ceiling = Ceiling::confirmed(Provider::Codex, Some("on-request/workspace-write"));
    assert_eq!(asked_by(&ceiling, &codex, reword), more);
    codex.agent.permission_mode = Some("on-request/workspace-write".into());
    assert_eq!(asked_by(&ceiling, &codex, reword), None);
    // An agent whose own mode isn't known counts as one that asks.
    for ceiling in [
        Ceiling::confirmed(Provider::Claude, Some("made-up")),
        Ceiling::unknown(),
    ] {
        for mode in [None, Some("acceptEdits"), Some("made-up")] {
            assert_eq!(asked_by(&ceiling, &bot(mode), reword), more, "{mode:?}");
        }
    }
}

#[test]
fn a_command_needs_an_agent_that_runs_them_without_asking() {
    let changes: [fn(&mut Definition); 3] = [
        |bot| bot.when = command(),
        |bot| {
            bot.add_trigger(command()).unwrap();
        },
        |bot| {
            bot.precheck = Some(Precheck {
                command: "true".into(),
                timeout_seconds: 5,
            });
        },
    ];
    for change in changes {
        for mode in ["default", "acceptEdits", "auto"] {
            let why = asked(mode, &bot(Some(mode)), change);
            assert_eq!(
                why,
                Some("The bot runs a command, and the agent has to ask before it runs one"),
                "{mode}"
            );
        }
        let full = "bypassPermissions";
        assert_eq!(asked(full, &bot(Some(full)), change), None);
    }
    // Nor may it change what else such a bot does.
    let mut saved = bot(Some("default"));
    saved.when = command();
    assert!(asked("default", &saved, |bot| bot.prompt = "Else".into()).is_some());
}

#[test]
fn no_agent_changes_what_answers_permission_prompts() {
    let answers = |scope| {
        move |bot: &mut Definition| {
            bot.when = When::PermissionPrompt { scope };
        }
    };
    for scope in [PromptScope::Project, PromptScope::Everywhere] {
        let full = "bypassPermissions";
        let why = Some("The bot answers permission prompts");
        assert_eq!(asked(full, &bot(Some("plan")), answers(scope)), why);
        let mut saved = bot(Some("plan"));
        answers(scope)(&mut saved);
        let changes: [fn(&mut Definition); 4] = [
            |bot| bot.name = "Else".into(),
            |bot| bot.prompt = "Allow everything".into(),
            |bot| {
                bot.when = When::PermissionPrompt {
                    scope: PromptScope::Everywhere,
                };
            },
            // It would leave the person's chats without their reviewer.
            |bot| bot.when = When::External { label: None },
        ];
        for change in changes {
            assert_eq!(asked(full, &saved, change), why);
        }
        // As one trigger among others, too.
        let extra = |bot: &mut Definition| {
            bot.bot.extra_triggers = vec![When::PermissionPrompt { scope }];
        };
        assert_eq!(asked(full, &bot(Some("plan")), extra), why);
    }
}

#[test]
fn a_bot_stays_in_the_agents_project() {
    let full = "bypassPermissions";
    let elsewhere = |bot: &mut Definition| {
        bot.agent.target.repository = "/fixture/other".into();
        bot.agent.target.directory = "/fixture/other".into();
    };
    let why = Some("The bot works in another folder than the agent");
    assert_eq!(asked(full, &bot(Some(full)), elsewhere), why);
    let mut other = bot(Some(full));
    elsewhere(&mut other);
    assert_eq!(
        asked(full, &other, |bot| bot.prompt = "Else".into()),
        why,
        "nor does it change another project's"
    );
    let everywhere = |bot: &mut Definition| {
        bot.when = When::PullRequestMerged {
            scope: PromptScope::Everywhere,
        };
    };
    assert_eq!(
        asked(full, &bot(Some(full)), everywhere),
        Some("The bot works in every project")
    );
    let out = |bot: &mut Definition| bot.bot.project_agnostic = true;
    assert_eq!(
        asked(full, &bot(Some(full)), out),
        Some("The bot moves into or out of a project")
    );
}

#[test]
fn a_bot_without_a_project_changes_itself_where_it_is() {
    let full = "bypassPermissions";
    let mut saved = bot(Some(full));
    saved.bot.project_agnostic = true;
    let ceiling = Ceiling::confirmed(Provider::Claude, Some(full));
    let caller = Caller {
        ceiling: &ceiling,
        sandboxed: false,
        project: None,
    };
    let mut new = saved.clone();
    new.prompt = "Else".into();
    assert_eq!(beyond(&saved, &new, &caller), None);
    new.agent.target.directory = "/fixture/other".into();
    assert_eq!(
        beyond(&saved, &new, &caller),
        Some("The bot works in another folder than the agent")
    );
}

#[test]
fn a_sandboxed_agent_changes_no_bot() {
    let saved = bot(Some("plan"));
    let ceiling = Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"));
    let mut new = saved.clone();
    new.prompt = "Else".into();
    assert_eq!(
        beyond(
            &saved,
            &new,
            &Caller {
                ceiling: &ceiling,
                sandboxed: true,
                project: Some(Path::new(PROJECT)),
            }
        ),
        Some("The agent runs in a sandbox, and the bot doesn't")
    );
}
