use super::{super::facts::when_human, *};
use cagents::{
    agent::Provider,
    agent_execution::{Spec, Target},
    automations::{
        DirectoryIdentity, Precheck, PromptScope, ProposalSummary, Schedule, SchedulePattern,
        SessionMode, When,
    },
    model::TerminalId,
};

/// A daemon with `projects` open and the saved `bots`, that
/// answers each other request with `reply`.
struct Stub<F> {
    projects: Vec<PathBuf>,
    bots: Vec<cagents::automations::Summary>,
    reply: F,
}

impl<F: FnMut(Request) -> Result<Response, ControlError>> Daemon for Stub<F> {
    fn send(&mut self, request: Request) -> Result<Response, ControlError> {
        if matches!(request, Request::List { .. }) {
            return Ok(Response::Listed(self.bots.clone()));
        }
        (self.reply)(request)
    }

    fn projects(&mut self) -> Result<Vec<PathBuf>, ControlError> {
        Ok(self.projects.clone())
    }

    fn title(&mut self, _asker: Lineage) -> Option<String> {
        Some("Tidy the backlog".into())
    }

    fn account(&mut self, _id: &AccountId) -> Option<String> {
        Some("claude Work".into())
    }
}

fn stub<F: FnMut(Request) -> Result<Response, ControlError>>(reply: F) -> Stub<F> {
    Stub {
        projects: Vec::new(),
        bots: Vec::new(),
        reply,
    }
}

fn refused(message: &str) -> ControlError {
    ControlError::Remote {
        code: ProtocolErrorCode::InvalidRequest,
        message: message.into(),
        retryable: false,
    }
}

fn proposal(state: ProposalState) -> Proposal {
    let definition = Definition {
        name: "Weekday recap".into(),
        prompt: "Review the project.\nWrite a summary.".into(),
        agent: Spec {
            provider: Provider::Claude,
            account: Some("claude/system".parse().unwrap()),
            target: Target {
                repository: "/work/project/.git".into(),
                directory: "/work/project/docs".into(),
                placement: Some(Placement::Channel(cagents::model::ChannelId::new())),
            },
            surface: Surface::Chat,
            model: Some("haiku".into()),
            permission_mode: Some("bypassPermissions".into()),
            reasoning_effort: Some("low".into()),
        },
        when: When::Schedule(Schedule {
            pattern: SchedulePattern::Weekdays {
                hour: 8,
                minute: 30,
            },
            timezone: "America/Vancouver".into(),
        }),
        session_mode: SessionMode::Reuse,
        reuse_minutes: Some(45),
        account_chosen: true,
        precheck: Some(Precheck {
            command: "git fetch".into(),
            timeout_seconds: 30,
        }),
        visibility: Some(Visibility::Headfull),
        builtin: None,
        bot: Default::default(),
        command: None,
    };
    Proposal {
        id: Uuid::from_u128(1),
        revision: 2,
        owner: Origin::Child {
            parent: Lineage(TerminalId::new()),
        },
        requested: definition.clone(),
        definition,
        target_identity: DirectoryIdentity {
            device: 1,
            inode: 2,
        },
        channel_title: Some("Releases".into()),
        changes: None,
        created_ms: 60_000,
        state,
    }
}

fn view(by_agent: bool, width: usize) -> View {
    View {
        by_agent,
        now_ms: 120_000,
        width,
    }
}

fn approved() -> ProposalState {
    ProposalState::Approved {
        target: Uuid::from_u128(9),
        revision: 1,
    }
}

#[test]
fn a_request_shows_everything_approving_it_would_allow() {
    let proposal = proposal(ProposalState::Pending);
    let id = proposal.id;
    let output = show_from(
        id,
        false,
        120,
        &mut stub(|request| {
            assert_eq!(request, Request::Proposal { id });
            Ok(Response::Proposal(Box::new(proposal.clone())))
        }),
    )
    .unwrap();
    assert_eq!(output.command, "automation.proposals");
    assert_eq!(output.data["proposal"], json!(proposal));
    for line in [
        format!("{id} · revision 2 · Waiting for your answer").as_str(),
        "Name: Weekday recap",
        "Runs: Weekdays at 08:30 (America/Vancouver)",
        "Each run: Continues the same chat, starting a new one after 45 minutes idle",
        "Agent: Claude Code, in a chat",
        "Account: claude Work",
        "Model: haiku",
        "Reasoning effort: low",
        "Permissions: YOLO (Skip approval checks)",
        "Project: /work/project",
        "Directory: /work/project/docs",
        "Shown in: Channel Releases",
        "Command to run first (up to 30 seconds):",
        "  git fetch",
        "Instructions:",
        "  Review the project.",
        "  Write a summary.",
    ] {
        assert!(
            output.human.lines().any(|shown| shown == line),
            "missing {line:?}: {}",
            output.human
        );
    }
    assert!(
        output.human.contains("\nAsked by: “Tidy the backlog” ("),
        "{}",
        output.human
    );
    let at = |heading: &str| output.human.find(heading).unwrap();
    assert!(at("\nCommand to run first") < at("\nInstructions:"));
    for verb in ["approve", "decline"] {
        assert!(
            output
                .human
                .contains(&format!("automation {verb} {id} --revision 2`")),
            "{}",
            output.human
        );
    }
}

#[test]
fn a_request_cannot_redraw_the_terminal_and_an_answered_one_offers_no_answer() {
    let mut proposal = proposal(approved());
    proposal.definition.prompt = "Safe\u{1b}[2K\rhidden\u{202e}".into();
    proposal.definition.agent.account = None;
    proposal.definition.agent.permission_mode = None;
    let human = proposal_human(&proposal, "You", "Auto", &[], &view(false, 120));
    assert!(
        human.contains(r"  Safe\u{1b}[2K\u{d}hidden\u{202e}"),
        "{human}"
    );
    assert!(human.contains("Asked by: You, 1 min ago"), "{human}");
    assert!(
        human.contains("Permissions: The agent's default"),
        "{human}"
    );
    assert!(human.contains("Approved as automation"), "{human}");
    assert!(!human.contains("--revision"), "{human}");
}

#[test]
fn a_request_writes_out_what_does_not_show_and_says_so_once_above_it() {
    let mut proposal = proposal(ProposalState::Pending);
    let shown =
        |proposal: &Proposal| proposal_human(proposal, "You", "Auto", &[], &view(false, 120));
    assert!(!shown(&proposal).contains(NOTE));
    proposal.definition.name = "Recap\u{200b}\nPermissions: Ask".into();
    proposal.definition.prompt = "Read.\u{e0041}\n\tThen stop.\r\n".into();
    proposal.definition.precheck = Some(Precheck {
        command: "git\u{2060} fetch &&\n\techo\u{a0}'\\t'".into(),
        timeout_seconds: 30,
    });
    let human = shown(&proposal);
    assert_eq!(human.lines().nth(1), Some(NOTE), "{human}");
    assert_eq!(human.matches(NOTE).count(), 1, "{human}");
    for line in [
        r"Name: Recap\u{200b}\u{a}Permissions: Ask",
        r"  git\u{2060} fetch &&",
        "  \techo\\u{a0}'\\t'",
        r"  Read.\u{e0041}",
        "  \tThen stop.",
    ] {
        assert!(human.lines().any(|shown| shown == line), "{line}: {human}");
    }
    // Hidden text in the prompt alone is said too.
    proposal.definition.name = "Recap".into();
    proposal.definition.precheck = None;
    assert_eq!(shown(&proposal).lines().nth(1), Some(NOTE));
}

#[test]
fn the_listing_writes_out_names_and_keeps_json_raw() {
    let mut daemon = stub(|_| {
        Ok(Response::Proposals(
            ["Tag\u{e0041}", "Second\u{200b}"]
                .into_iter()
                .zip(1..)
                .map(|(name, id)| ProposalSummary {
                    id: Uuid::from_u128(id),
                    revision: 1,
                    repository: "/work/project/.git".into(),
                    name: name.into(),
                    changes: None,
                })
                .collect(),
        ))
    });
    daemon.projects = vec!["/work/project/.git".into()];
    let output = list_from(&mut daemon).unwrap();
    assert_eq!(output.data["proposals"][0]["name"], "Tag\u{e0041}");
    assert!(output.human.contains(r"Tag\u{e0041}"), "{}", output.human);
    assert!(output.human.contains(r"Second\u{200b}"), "{}", output.human);
    assert_eq!(output.human.matches(NOTE).count(), 1, "{}", output.human);
    assert!(
        output.human.contains(&format!("\n{NOTE}\nhint: ")),
        "{}",
        output.human
    );
}

#[test]
fn an_answer_notes_only_a_name_that_was_written_out() {
    for (accept, state) in [(true, approved()), (false, ProposalState::Declined)] {
        let mut proposal = proposal(state);
        proposal.definition.prompt = "Read.\u{200b}".into();
        let answered = |proposal: &Proposal| {
            resolve_with(
                proposal.id,
                2,
                accept,
                &mut stub(|_| Ok(Response::Proposal(Box::new(proposal.clone())))),
            )
            .unwrap()
        };
        assert!(!answered(&proposal).human.contains(NOTE));
        proposal.definition.name = "Recap\u{200b}".into();
        let output = answered(&proposal);
        assert!(
            output.human.contains(r"“Recap\u{200b}”"),
            "{}",
            output.human
        );
        assert_eq!(output.human.matches(NOTE).count(), 1, "{}", output.human);
        assert_eq!(output.data["proposal"], json!(proposal));
    }
}

#[test]
fn padded_text_cannot_pass_for_a_fact() {
    let mut proposal = proposal(ProposalState::Pending);
    let padding = " ".repeat(200);
    proposal.definition.name = format!("Recap{padding}Permissions: Ask");
    proposal.definition.prompt = format!("Review.{padding}Permissions: Ask");
    let human = proposal_human(&proposal, "You", "Auto", &[], &view(false, 80));
    assert!(human.contains("Name: Recap \n  \\u{20}\\u{20}"), "{human}");
    let facts: Vec<_> = human
        .lines()
        .filter(|line| line.starts_with("Permissions:"))
        .collect();
    assert_eq!(facts, ["Permissions: YOLO (Skip approval checks)"]);
    assert!(
        human
            .lines()
            .any(|line| line.starts_with("  ") && line.trim() == "Permissions: Ask"),
        "{human}"
    );
}

#[test]
fn a_path_shows_every_space_even_where_it_wraps() {
    let mut proposal = proposal(ProposalState::Pending);
    let target = &mut proposal.definition.agent.target;
    target.repository = "/work/a  b/.git".into();
    target.directory = "/work/a  b/docs".into();
    target.placement = Some(Placement::Worktree {
        repository: "/work/a  b/.git".into(),
        path: "/work/c   d".into(),
    });
    let human = proposal_human(&proposal, "You", "Auto", &[], &view(false, 120));
    for line in [
        r"Project: /work/a \u{20}b",
        r"Directory: /work/a \u{20}b/docs",
        r"Shown in: Worktree /work/c \u{20}\u{20}d",
    ] {
        assert!(human.lines().any(|shown| shown == line), "{line}: {human}");
    }
    let directory = format!("/work/{}  end", "a   b ".repeat(20));
    proposal.definition.agent.target.directory = directory.clone().into();
    let human = proposal_human(&proposal, "You", "Auto", &[], &view(false, 60));
    let (_, wrapped) = human.split_once("Directory: ").unwrap();
    let (wrapped, _) = wrapped.split_once("\nShown in: ").unwrap();
    assert!(wrapped.contains('\n'), "{human}");
    assert_eq!(Some(wrapped.replace("\n  ", "")), reveal_line(&directory));
}

/// Only what differs on an edit, and the whole bot when turning a disabled bot
/// on, with what the bot may do always said.
#[test]
fn a_request_to_change_a_bot_shows_what_differs() {
    let mut asked = proposal(ProposalState::Pending);
    let mut saved = asked.definition.clone();
    saved.name = "Saved name".into();
    saved.agent.permission_mode = Some("default".into());
    saved.prompt = "Review the project.\nWrite a letter.".into();
    asked.changes = Some(Box::new(ProposedChange {
        automation: Uuid::from_u128(9),
        revision: 4,
        saved: saved.clone(),
        turns_on: false,
        turns_off: false,
        because: "The bot may do more than the agent without asking".into(),
    }));
    let human = proposal_human(&asked, "You", "Auto", &[], &view(false, 120));
    for said in [
        "Name: Saved name",
        &format!("Changes: bot {} at revision 4", Uuid::from_u128(9)),
        "Needs you: The bot may do more than the agent without asking",
        "Write a letter.",
        "Write a summary.",
        "makes the change",
    ] {
        assert!(human.contains(said), "{said}: {human}");
    }
    assert!(human.contains("ermissions"), "{human}");
    assert!(!human.contains("Directory: "), "{human}");

    // Turning a disabled bot on shows the whole bot (directory, triggers, prompt).
    let mut turn_on = asked.clone();
    turn_on.changes.as_mut().unwrap().turns_on = true;
    let human = proposal_human(&turn_on, "You", "Auto", &[], &view(false, 120));
    for said in [
        "Name: Saved name",
        "Turns it on: yes",
        "Directory: ",
        "makes the change and turns it on",
    ] {
        assert!(human.contains(said), "{said}: {human}");
    }

    // One that would be turned off says that, and changes nothing else.
    let mut off = asked.clone();
    let change = off.changes.as_mut().unwrap();
    (change.turns_on, change.turns_off) = (false, true);
    change.saved = off.definition.clone();
    let human = proposal_human(&off, "You", "Auto", &[], &view(false, 120));
    assert!(human.contains("Turns it off: yes"), "{human}");
    assert!(human.contains("--revision 1  turns it off"), "{human}");
    assert!(!human.contains("Turns it on"), "{human}");
    // What it may do is said even where that stays as it was.
    asked.changes.as_mut().unwrap().saved.agent = asked.definition.agent.clone();
    let human = proposal_human(&asked, "You", "Auto", &[], &view(false, 120));
    assert!(human.contains("ermissions"), "{human}");
}

#[test]
fn an_agent_reads_its_own_request_without_being_asked_to_answer() {
    let human = proposal_human(
        &proposal(ProposalState::Pending),
        "Chat",
        "Auto",
        &[],
        &view(true, 120),
    );
    assert!(human.contains("Waiting for the user's answer"), "{human}");
    assert!(!human.contains("--revision"), "{human}");
}

#[test]
fn what_starts_the_runs_is_said_for_every_kind() {
    let cron = When::Schedule(Schedule {
        pattern: SchedulePattern::Cron {
            expression: "*/15 9-17 * * 1-5".into(),
        },
        timezone: "UTC".into(),
    });
    assert_eq!(
        when_human(&cron),
        "Every 15 min from 09:00 to 17:45 on weekdays (UTC), cron */15 9-17 * * 1-5"
    );
    let irregular = When::Schedule(Schedule {
        pattern: SchedulePattern::Cron {
            expression: "0 9 31 * *".into(),
        },
        timezone: "UTC".into(),
    });
    assert_eq!(when_human(&irregular), "Cron 0 9 31 * * (UTC)");
    let weekly = When::Schedule(Schedule {
        pattern: SchedulePattern::Weekly {
            weekday: 7,
            hour: 9,
            minute: 5,
        },
        timezone: "UTC".into(),
    });
    assert_eq!(when_human(&weekly), "Every Sunday at 09:05 (UTC)");
    let queue = |at_once| {
        when_human(&When::StewardQueue {
            scope: PromptScope::Everywhere,
            at_once,
        })
    };
    assert_eq!(queue(1), "When the steward queue has items");
    assert_eq!(
        queue(3),
        "When the steward queue has items, up to 3 at once"
    );
}

#[test]
fn the_listing_reads_every_page_of_every_open_project_and_bots_own_folder() {
    let summary = |id: u128, repository: &Path| ProposalSummary {
        id: Uuid::from_u128(id),
        revision: 1,
        repository: repository.into(),
        name: format!("Request {id}"),
        changes: None,
    };
    let first = PathBuf::from("/work/first/.git");
    let second = PathBuf::from("/work/second/.git");
    let full = MAX_HISTORY_PAGE as u128;
    let mut asked = Vec::new();
    let mut daemon = stub(|request| {
        let Request::PendingProposals {
            repository,
            after,
            limit,
        } = request
        else {
            panic!("unexpected request: {request:?}");
        };
        assert_eq!(limit, MAX_HISTORY_PAGE);
        let page: Vec<_> = match (repository == first, after) {
            (true, None) => (1..=full).map(|id| summary(id, &first)).collect(),
            (true, Some(_)) => vec![summary(full + 1, &first)],
            (false, _) => vec![summary(full + 2, &second)],
        };
        asked.push((repository, after));
        Ok(Response::Proposals(page))
    });
    daemon.projects = vec![first.clone(), second.clone()];
    daemon.bots = [true, false]
        .into_iter()
        .map(|own| {
            serde_json::from_value(json!({
                "id": Uuid::from_u128(7), "revision": 1, "name": "Own", "provider": "Claude",
                "directory": "/bots/own", "enabled": true, "next": null, "active_firing": null,
                "last_state": null, "blocked": null, "project_agnostic": own,
            }))
            .unwrap()
        })
        .collect();
    let output = list_from(&mut daemon).unwrap();
    assert_eq!(
        asked,
        [
            (first.clone(), None),
            (first.clone(), Some(Uuid::from_u128(full))),
            (second.clone(), None),
            (PathBuf::from("/bots/own"), None),
        ]
    );
    assert_eq!(
        output.data["proposals"].as_array().unwrap().len(),
        MAX_HISTORY_PAGE + 3
    );
    let mut lines = output.human.lines();
    assert_eq!(
        lines.next().unwrap().split_whitespace().collect::<Vec<_>>(),
        ["PROPOSAL", "REVISION", "NAME", "PROJECT"]
    );
    assert!(lines.next().unwrap().ends_with("Request 1    /work/first"));
    assert!(
        output.human.ends_with(&format!(
            "automation proposals {}` shows what the first asks for",
            Uuid::from_u128(1)
        )),
        "{}",
        output.human
    );
}

#[test]
fn an_answer_carries_the_revision_that_was_read() {
    for (accept, state, said) in [
        (true, approved(), "Approved “Weekday recap” as automation "),
        (
            false,
            ProposalState::Declined,
            "Declined “Weekday recap”. Nothing was scheduled.",
        ),
    ] {
        let proposal = proposal(state);
        let id = proposal.id;
        let output = resolve_with(
            id,
            2,
            accept,
            &mut stub(|request| {
                assert_eq!(
                    request,
                    Request::ResolveProposal {
                        id,
                        revision: 2,
                        approved: accept,
                    }
                );
                Ok(Response::Proposal(Box::new(proposal.clone())))
            }),
        )
        .unwrap();
        assert!(output.human.starts_with(said), "{}", output.human);
        assert_eq!(output.data["proposal"], json!(proposal));
    }
}

#[test]
fn a_stale_revision_says_to_look_again_and_other_refusals_are_kept() {
    let current = proposal(ProposalState::Pending);
    let id = current.id;
    let answer = |revision| {
        let mut daemon = stub(|request| match request {
            Request::ResolveProposal { .. } => Err(refused("Fixture refusal")),
            Request::Proposal { .. } => Ok(Response::Proposal(Box::new(current.clone()))),
            other => panic!("unexpected request: {other:?}"),
        });
        match resolve_with(id, revision, true, &mut daemon) {
            Ok(_) => panic!("a refused answer must fail"),
            Err(error) => error,
        }
    };
    let stale = answer(1);
    assert_eq!(stale.kind, "automation_proposal_changed");
    assert!(
        stale
            .message
            .starts_with("This request is at revision 2, not 1. Look at it again with `"),
        "{}",
        stale.message
    );
    assert!(
        stale
            .message
            .contains(&format!("automation proposals {id}`"))
    );
    assert_eq!(stale.details.unwrap()["current_revision"], 2);
    assert_eq!(answer(2).message, "Fixture refusal");
}

#[test]
fn an_answer_that_came_too_late_fails_rather_than_seeming_to_hold() {
    for (accept, state, said) in [
        (true, ProposalState::Declined, "already declined"),
        (false, approved(), "already approved"),
    ] {
        let proposal = proposal(state);
        let mut daemon = stub(|_| Ok(Response::Proposal(Box::new(proposal.clone()))));
        let Err(error) = resolve_with(proposal.id, 2, accept, &mut daemon) else {
            panic!("the opposite answer must fail");
        };
        assert_eq!(error.kind, "automation_proposal_decided");
        assert!(error.message.contains(said), "{}", error.message);
    }
}

#[test]
fn an_answer_needs_a_request_and_its_revision() {
    let id = Uuid::from_u128(1).to_string();
    let parse = |arguments: &[&str]| {
        Cli::try_parse_from(
            ["cagents", "automation"]
                .into_iter()
                .chain(arguments.iter().copied()),
        )
        .map(|cli| match cli.command {
            TopCommand::Automation { command } => command,
            other => panic!("unexpected command: {other:?}"),
        })
    };
    for verb in ["approve", "decline"] {
        assert!(parse(&[verb]).is_err());
        assert!(parse(&[verb, &id]).is_err());
    }
    assert!(matches!(
        parse(&["approve", &id, "--revision", "3"]).unwrap(),
        AutomationCommand::Approve { id: given, revision: 3 } if given == Uuid::from_u128(1)
    ));
    assert!(matches!(
        parse(&["decline", &id, "--revision", "3"]).unwrap(),
        AutomationCommand::Decline { id: given, revision: 3 } if given == Uuid::from_u128(1)
    ));
    assert!(matches!(
        parse(&["proposals"]).unwrap(),
        AutomationCommand::Proposals { id: None }
    ));
    assert!(matches!(
        parse(&["proposals", &id]).unwrap(),
        AutomationCommand::Proposals { id: Some(given) } if given == Uuid::from_u128(1)
    ));
}
