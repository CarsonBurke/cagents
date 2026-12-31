//! A `cagents` invocation an agent ran, read back with the CLI's own grammar.
//!
//! Parsing with [`Cli`] rather than matching words means a transcript reads
//! `cagents send --file notes.md peer` exactly as the command did, flags,
//! aliases and all, and stops recognizing a form the moment the CLI does.

use super::{
    grammar::{agents::PromptArgs, messages::MessageArgs, *},
    transcript_output,
};
use crate::chat::coordination::{
    Act, Delegate, Kind, Outbound, OutboundKind, Outcome, Spawn, Text,
};
use clap::{CommandFactory, FromArgMatches};
use serde::Deserialize;
use serde_json::Value;
use std::cell::RefCell;
use std::path::PathBuf;

thread_local! {
    /// The grammar, kept once: building it is most of what a parse costs,
    /// and a transcript is read again on every change. Each parse builds the
    /// commands it reaches in place and keeps them built.
    static GRAMMAR: RefCell<clap::Command> = RefCell::new(Cli::command());
}

/// `argv`, starting at the `cagents` word, as the CLI parses it. `None` for
/// a command the CLI would reject.
fn parse_cli(argv: &[String]) -> Option<Cli> {
    GRAMMAR.with_borrow_mut(|grammar| {
        let matches = grammar.try_get_matches_from_mut(argv).ok()?;
        Cli::from_arg_matches(&matches).ok()
    })
}

/// Whether `argv`, starting at the `cagents` word, reads standard input, as
/// each command that reads text, a body or a definition decides it does.
pub(crate) fn reads_stdin(argv: &[String]) -> bool {
    let Some(cli) = parse_cli(argv) else {
        return false;
    };
    match &cli.command {
        TopCommand::Send(send) => send.message.reads_stdin(),
        TopCommand::Ask(ask) => ask.send.message.reads_stdin(),
        TopCommand::Reply(reply) => reply.message.reads_stdin(),
        TopCommand::Agent {
            command: AgentCommand::Spawn { prompt, .. } | AgentCommand::Send { prompt, .. },
        } => prompt.reads_stdin(),
        TopCommand::Terminal {
            command: TerminalCommand::Write { text, file, .. },
        } => {
            text.as_deref().is_some_and(standard_input)
                || file.as_deref().is_some_and(standard_input)
        }
        TopCommand::Linear(linear) => linear.reads_stdin(),
        TopCommand::Automation { command } => command.reads_stdin(),
        TopCommand::Command { command } => command.reads_stdin(),
        _ => false,
    }
}

/// What `argv`, starting at the `cagents` word, does, `stdin` being what the
/// shell line shows it reading. `None` for a command the CLI would reject.
pub(crate) fn coordination(argv: &[String], stdin: Text) -> Option<Kind> {
    let cli = parse_cli(argv)?;
    // As the CLI's `read_text` reads it: standard input for a lone `-`, given
    // as the text itself or as the file's name.
    let text = |inline: Option<String>, file: Option<PathBuf>| match (inline, file) {
        (Some(inline), _) if standard_input(&inline) => stdin.clone(),
        (Some(inline), _) => Text::Inline(inline),
        (None, Some(path)) if standard_input(&path) => stdin.clone(),
        (None, Some(path)) => Text::File(path.display().to_string()),
        (None, None) => Text::Unseen,
    };
    let message = |kind, to: String, body: MessageArgs, waits| {
        Kind::Message(Outbound {
            kind,
            to,
            body: text(body.text, body.file),
            summary: String::new(),
            waits,
        })
    };
    let prompt = |prompt: PromptArgs| match prompt.flag {
        Some(flag) => Text::Inline(flag),
        None => text(prompt.text, prompt.prompt_file),
    };
    Some(match cli.command {
        TopCommand::Send(send) => message(OutboundKind::Send, send.to, send.message, false),
        TopCommand::Ask(ask) => message(OutboundKind::Ask, ask.send.to, ask.send.message, true),
        TopCommand::Reply(reply) => {
            message(OutboundKind::Reply, reply.id, reply.message, reply.wait)
        }
        TopCommand::Inbox(inbox) => Kind::Act(Act::Inbox { waits: inbox.wait }),
        TopCommand::Sessions(_) => Kind::Act(Act::Sessions),
        TopCommand::Whoami(_) => Kind::Act(Act::Whoami),
        TopCommand::Artifact {
            command: ArtifactCommand::Show { file, title },
        } => Kind::Artifact(crate::chat::coordination::Artifact {
            file: file.display().to_string(),
            // As the CLI keeps it, so the card says the same while it saves.
            title: title
                .map(|title| crate::artifact::clean_title(&title))
                .filter(|title| !title.is_empty()),
        }),
        TopCommand::Linear(linear) => {
            let (verb, subject) = linear.describe();
            Kind::Act(Act::Linear { verb, subject })
        }
        TopCommand::Agent { command } => match command {
            AgentCommand::Spawn {
                prompt: given,
                name,
                provider,
                directory,
                model,
                reasoning_effort,
                channel,
                wait,
                ..
            } => Kind::Spawn(Spawn {
                agents: vec![Delegate {
                    name: name.unwrap_or_default(),
                    kind: String::new(),
                    description: String::new(),
                    prompt: prompt(given),
                }],
                brief: String::new(),
                provider: provider
                    .map(|provider| provider.executable().to_owned())
                    .unwrap_or_default(),
                model: model.unwrap_or_default(),
                effort: reasoning_effort.unwrap_or_default(),
                directory: directory
                    .map(|directory| directory.display().to_string())
                    .unwrap_or_default(),
                channel: known(channel.as_ref()),
                placement: known(channel.as_ref()).map(crate::agent_execution::Placement::Channel),
                waits: wait.wait,
            }),
            AgentCommand::Send {
                agent,
                prompt: given,
                wait,
                ..
            } => Kind::Message(Outbound {
                kind: OutboundKind::Prompt,
                to: agent,
                body: prompt(given),
                summary: String::new(),
                waits: wait.wait,
            }),
            AgentCommand::Status { agents, .. } => Kind::Act(Act::Status { agents }),
            AgentCommand::List { .. } => Kind::Act(Act::Agents),
            AgentCommand::Wait { handles, .. } => Kind::Act(Act::Wait { agents: handles }),
            AgentCommand::Requests { agent, .. } => Kind::Act(Act::Requests { agent }),
            AgentCommand::Answer {
                agent,
                request,
                action,
                ..
            } => Kind::Act(Act::Answer {
                agent,
                request,
                action,
            }),
            AgentCommand::Interrupt { agent, .. } => Kind::Act(Act::Interrupt { agent }),
            AgentCommand::Close { agents, .. } if agents.is_empty() => {
                Kind::Act(Act::Cli("agent close --interrupted".to_owned()))
            }
            AgentCommand::Close { agents, .. } => Kind::Act(Act::Close { agents }),
            AgentCommand::Set { .. } => Kind::Act(Act::Cli(subcommand_path(argv))),
            AgentCommand::Console { .. } => return None,
        },
        // The rest manage the application rather than other agents, and are
        // named by the subcommand words the agent typed.
        _ => Kind::Act(Act::Cli(subcommand_path(argv))),
    })
}

/// What a command's `output` says about the step `kind` describes.
pub(crate) fn outcome(kind: &Kind, output: &str) -> Outcome {
    if let Some(outcome) = json_outcome(kind, output) {
        return outcome;
    }
    Outcome {
        // A failure prints as `cagents: …` just before the command exits.
        // So do an ask's sent line, when its wait times out, and notices
        // about the CLI's own diagnostics, which say nothing of the step.
        error: output
            .lines()
            .rev()
            .filter(|line| transcript_output::read_sent_line(line).is_none())
            .filter_map(|line| line.strip_prefix("cagents: "))
            .find(|line| {
                ![
                    crate::diagnostics::GAP_NOTICE,
                    crate::diagnostics::FAILURE_NOTICE,
                ]
                .contains(line)
            })
            .map(str::to_owned),
        ..read(kind, output)
    }
}

/// A successful launch reply is authoritative about resolved defaults. Human
/// output only identifies a provider after waiting; model/channel stay unknown.
pub(crate) fn enrich(kind: &mut Kind, outcome: &Outcome) {
    let (Kind::Spawn(spawn), Some(run)) = (kind, &outcome.run) else {
        return;
    };
    if !run.provider.is_empty() {
        spawn.provider.clone_from(&run.provider);
    }
    if !run.model.is_empty() {
        spawn.model.clone_from(&run.model);
    }
    if !run.effort.is_empty() {
        spawn.effort.clone_from(&run.effort);
    }
    if let Some(placement) = &run.placement {
        spawn.placement = Some(placement.clone());
        spawn.channel = run.channel;
    } else if run.channel.is_some() {
        spawn.channel = run.channel;
    }
}

/// Recognize only the CLI's complete envelope, not arbitrary JSON in an
/// agent's result or a later command's output. Typed wire objects preserve the
/// same IDs, enum values and optional defaults as the CLI's own replies.
fn json_outcome(kind: &Kind, output: &str) -> Option<Outcome> {
    let envelope: Value = serde_json::from_str(output.trim()).ok()?;
    if !envelope["ok"].as_bool()? {
        let message = envelope["error"]["message"].as_str()?;
        // Timeout errors can include a sent receipt even though waiting failed.
        let mut result = read(kind, message);
        result.error = Some(message.to_owned());
        return Some(result);
    }
    let expected = match kind {
        Kind::Spawn(_) => "agent.spawn",
        Kind::Message(message) => match message.kind {
            OutboundKind::Prompt => "agent.send",
            OutboundKind::Send => "send",
            OutboundKind::Ask => "ask",
            OutboundKind::Reply => "reply",
            OutboundKind::Report => return None,
        },
        Kind::Act(Act::Status { .. }) => "agent.status",
        Kind::Act(Act::Wait { .. }) => "agent.wait",
        Kind::Act(Act::Inbox { .. }) => "inbox",
        Kind::Artifact(_) => "artifact.show",
        Kind::Act(Act::Cli(path)) => changes_a_bot(path)?,
        _ => return None,
    };
    if envelope["command"].as_str()? != expected {
        return None;
    }
    let data = &envelope["data"];
    if let Kind::Artifact(_) = kind {
        return Some(Outcome {
            artifact: serde_json::from_value(data["artifact"].clone()).ok(),
            ..Outcome::default()
        });
    }
    if matches!(kind, Kind::Act(Act::Cli(_))) {
        let changed = data["automation"].clone();
        return Some(Outcome {
            bot: serde_json::from_value(changed).ok().and_then(changed_bot),
            ..Outcome::default()
        });
    }
    let run_data = if expected == "agent.wait" {
        if matches!(kind, Kind::Act(Act::Wait { agents }) if agents.len() == 1) {
            data.get("results")
                .and_then(Value::as_array)
                .filter(|results| results.len() == 1)
                .and_then(|results| results.first())
                .unwrap_or(data)
        } else {
            data
        }
    } else {
        data
    };
    let run = run_data
        .get("agent")
        .zip(run_data.get("run"))
        .and_then(|(agent, run)| {
            let agent: Launched = serde_json::from_value(agent.clone()).ok()?;
            let run: crate::agent_execution::Run = serde_json::from_value(run.clone()).ok()?;
            if run.agent != agent.id {
                return None;
            }
            let channel = match &agent.placement {
                crate::agent_execution::Placement::Channel(id) => Some(*id),
                crate::agent_execution::Placement::Worktree { .. } => None,
            };
            let placement = Some(agent.placement);
            Some(crate::chat::coordination::Run {
                agent: crate::agent_execution::mailbox::short(agent.id),
                provider: agent.spec.provider.executable().to_owned(),
                model: agent.spec.model.unwrap_or_default(),
                effort: agent.spec.reasoning_effort.unwrap_or_default(),
                channel,
                placement,
                placed_in: data
                    .get("placed_in")
                    .and_then(|placed| serde_json::from_value(placed.clone()).ok()),
                state: Some(run.state),
                timed_out: data["timed_out"].as_bool().unwrap_or(false),
                result: run.result.text,
            })
        });
    let receipt = matches!(expected, "send" | "ask" | "reply")
        .then(|| serde_json::from_value::<crate::agent_execution::mailbox::Sent>(data.clone()).ok())
        .flatten()
        .map(|sent| {
            use crate::chat::coordination::{Arrival, Receipt};
            let recipient = &data["recipient"];
            let live = recipient
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| id.parse().ok())
                .filter(|_| recipient["exited"].as_bool() != Some(true))
                .map(|id| (id, recipient["title"].as_str()));
            // How an agent recipient took it; absent from older output.
            let agent = data
                .get("agent")
                .cloned()
                .and_then(|agent| {
                    serde_json::from_value::<Option<crate::agent_execution::mailbox::Handoff>>(
                        agent,
                    )
                    .ok()
                })
                .flatten();
            Receipt {
                message: crate::agent_execution::mailbox::short(sent.message.id),
                recipient: transcript_output::receipt_recipient_label(&sent, live),
                arrival: Arrival::of(
                    &sent,
                    agent.as_ref(),
                    recipient
                        .get("state")
                        .and_then(|state| serde_json::from_value(state.clone()).ok()),
                    // Absent from older output.
                    data.get("taken")
                        .and_then(|taken| serde_json::from_value(taken.clone()).ok())
                        .flatten(),
                ),
            }
        });
    let messages = data
        .get(
            if matches!(
                kind,
                Kind::Message(Outbound {
                    kind: OutboundKind::Send | OutboundKind::Ask | OutboundKind::Reply,
                    ..
                })
            ) {
                "replies"
            } else {
                "messages"
            },
        )
        .and_then(|messages| {
            serde_json::from_value::<Vec<crate::agent_execution::mailbox::Message>>(
                messages.clone(),
            )
            .ok()
        })
        .unwrap_or_default()
        .into_iter()
        .map(|message| crate::chat::coordination::Received {
            id: crate::agent_execution::mailbox::short(message.id),
            from: message.from.label(),
            body: message.body,
        })
        .collect();
    Some(Outcome {
        run,
        receipt,
        messages,
        ..Outcome::default()
    })
}

/// The fields of a reply's agent record that say how its run was launched.
/// Only these are read, so the rest of the record, such as a hosted
/// session's launch recipe whose environment the CLI no longer prints, may
/// change without hiding the run.
#[derive(Deserialize)]
struct Launched {
    id: crate::model::AgentId,
    spec: LaunchedSpec,
    #[serde(
        alias = "channel",
        deserialize_with = "crate::agent_execution::placement_from_legacy"
    )]
    placement: crate::agent_execution::Placement,
}

#[derive(Deserialize)]
struct LaunchedSpec {
    provider: crate::agent::Provider,
    model: Option<String>,
    reasoning_effort: Option<String>,
}

/// What the reply of the command at `path` is called, if it changes a saved bot.
fn changes_a_bot(path: &str) -> Option<&'static str> {
    Some(match path {
        "automation edit" => "automation.edit",
        "automation disable" => "automation.disable",
        "automation add-trigger" => "automation.add-trigger",
        "automation edit-trigger" => "automation.edit-trigger",
        "automation remove-trigger" => "automation.remove-trigger",
        _ => return None,
    })
}

fn changed_bot(
    automation: crate::automations::Automation,
) -> Option<crate::chat::coordination::ChangedBot> {
    let change = automation.changed_by?;
    let now = automation.definition;
    Some(crate::chat::coordination::ChangedBot {
        id: automation.id,
        did: change.did(&now).to_owned(),
        settings: crate::automations::difference::changed_settings(&change.saved, &now),
        name: now.name,
    })
}

fn read(kind: &Kind, output: &str) -> Outcome {
    match kind {
        // A prompt or a spawn starts a run, and prints it ahead of any
        // messages that arrived while the command waited on it.
        Kind::Message(Outbound {
            kind: OutboundKind::Prompt,
            ..
        })
        | Kind::Spawn(_) => Outcome {
            run: transcript_output::read_run(output.trim_start()),
            messages: arrived(output),
            ..Outcome::default()
        },
        Kind::Message(_) => Outcome {
            receipt: output.lines().find_map(transcript_output::read_sent_line),
            messages: transcript_output::read_messages(output),
            ..Outcome::default()
        },
        Kind::Act(Act::Status { .. }) => Outcome {
            run: transcript_output::read_run(output.trim_start()),
            ..Outcome::default()
        },
        Kind::Act(Act::Wait { .. }) => Outcome {
            run: transcript_output::read_run(output.trim_start()),
            messages: arrived(output),
            ..Outcome::default()
        },
        Kind::Act(Act::Inbox { .. }) => Outcome {
            messages: transcript_output::read_messages(output),
            ..Outcome::default()
        },
        Kind::Artifact(_) => Outcome {
            artifact: crate::artifact::read_shown(output),
            ..Outcome::default()
        },
        Kind::Act(Act::Cli(path)) if changes_a_bot(path).is_some() => Outcome {
            bot: transcript_output::read_changed_bot(output),
            ..Outcome::default()
        },
        Kind::Act(_) | Kind::Plan(_) => Outcome::default(),
    }
}

/// The messages after a wait's run statuses, which a run's own result could
/// otherwise be mistaken for.
fn arrived(output: &str) -> Vec<crate::chat::coordination::Received> {
    output
        .split_once(transcript_output::ARRIVED)
        .map_or_else(Vec::new, |(_, arrived)| {
            transcript_output::read_messages(arrived)
        })
}

/// The channel an ID names. A title's is known once the reply says it.
fn known(channel: Option<&Handle<crate::model::ChannelId>>) -> Option<crate::model::ChannelId> {
    match channel? {
        Handle::Id(id) => Some(*id),
        Handle::Named(_) => None,
    }
}

/// The leading subcommand words of `argv`, such as `terminal list`. It reads
/// the commands [`parse_cli`] built parsing the same `argv`.
fn subcommand_path(argv: &[String]) -> String {
    let mut path = Vec::new();
    GRAMMAR.with_borrow(|grammar| {
        let mut command = grammar;
        for word in argv.iter().skip(1).filter(|word| !word.starts_with('-')) {
            let Some(next) = command.find_subcommand(word) else {
                break;
            };
            path.push(next.get_name().to_owned());
            command = next;
        }
    });
    path.join(" ")
}

#[cfg(test)]
mod tests {
    use super::transcript_output;
    use crate::chat::coordination::{Act, Kind, OutboundKind, Text};

    fn parse(line: &str, stdin: Option<&str>) -> Option<Kind> {
        let argv: Vec<String> = line.split(' ').map(str::to_owned).collect();
        let stdin = stdin.map_or(Text::Unseen, |stdin| Text::Inline(stdin.into()));
        super::coordination(&argv, stdin)
    }

    #[test]
    fn messages_carry_their_recipient_body_and_whether_they_wait() {
        let Some(Kind::Message(sent)) = parse("cagents send 95fcd1b9 hello", None) else {
            panic!("a send is a message");
        };
        assert_eq!(
            (sent.kind, sent.to.as_str(), sent.body, sent.waits),
            (
                OutboundKind::Send,
                "95fcd1b9",
                Text::Inline("hello".into()),
                false
            )
        );
        let Some(Kind::Message(asked)) = parse("cagents ask parent - --timeout 30", Some("hi\n"))
        else {
            panic!("an ask is a message");
        };
        assert_eq!(
            (asked.kind, asked.body, asked.waits),
            (OutboundKind::Ask, Text::Inline("hi\n".into()), true)
        );
        let Some(Kind::Message(replied)) = parse("cagents reply 45d4 --file /tmp/a.md", None)
        else {
            panic!("a reply is a message");
        };
        assert_eq!(replied.body, Text::File("/tmp/a.md".into()));
        assert_eq!(
            parse("cagents send peer -", None).map(|kind| match kind {
                Kind::Message(message) => message.body,
                _ => Text::Unseen,
            }),
            Some(Text::Unseen)
        );
    }

    #[test]
    fn spawns_read_their_options_and_prompt() {
        let Some(Kind::Spawn(spawn)) = parse(
            "cagents agent spawn --name reviewer --provider codex --reasoning-effort low --wait Review",
            None,
        ) else {
            panic!("a spawn");
        };
        assert_eq!(spawn.agents[0].name, "reviewer");
        assert_eq!(spawn.agents[0].prompt, Text::Inline("Review".into()));
        assert_eq!(
            (spawn.provider.as_str(), spawn.effort.as_str(), spawn.waits),
            ("codex", "low", true)
        );
    }

    #[test]
    fn other_commands_are_named_and_invalid_ones_are_not_recognized() {
        assert_eq!(
            parse("cagents ls --all", None),
            Some(Kind::Act(Act::Sessions))
        );
        assert_eq!(
            parse("cagents agent wait a b --any", None),
            Some(Kind::Act(Act::Wait {
                agents: vec!["a".into(), "b".into()]
            }))
        );
        assert_eq!(
            parse("cagents agent status a b", None),
            Some(Kind::Act(Act::Status {
                agents: vec!["a".into(), "b".into()]
            }))
        );
        assert_eq!(
            parse("cagents agent requests", None),
            Some(Kind::Act(Act::Requests { agent: None }))
        );
        assert_eq!(
            parse("cagents agent close --interrupted", None),
            Some(Kind::Act(Act::Cli("agent close --interrupted".into())))
        );
        // Global options read the same before or after the subcommand.
        for line in [
            "cagents --json terminal list",
            "cagents terminal --json list",
            "cagents terminal list --json --no-start",
        ] {
            assert_eq!(
                parse(line, None),
                Some(Kind::Act(Act::Cli("terminal list".into()))),
                "{line}"
            );
        }
        assert!(matches!(
            parse("cagents agent spawn Review --json", None),
            Some(Kind::Spawn(_))
        ));
        assert_eq!(
            parse("cagents linear issue CAG-12 --full", None),
            Some(Kind::Act(Act::Linear {
                verb: "Read ticket",
                subject: "CAG-12".into()
            }))
        );
        assert_eq!(parse("cagents send", None), None);
        // Standard input is read only for `-`, as the CLI reads it.
        assert_eq!(
            parse("cagents send peer", Some("hi\n")).map(|kind| match kind {
                Kind::Message(message) => message.body,
                _ => Text::Inline(String::new()),
            }),
            Some(Text::Unseen)
        );
        assert_eq!(parse("cagents agent console x", None), None);
        assert_eq!(parse("cagents --help", None), None);
    }

    /// A command that changed a bot says so as text and as JSON, and one that
    /// only asked the person to, or whose bot nobody else changed, doesn't.
    #[test]
    fn a_change_to_a_bot_reads_what_was_changed() {
        use crate::automations::{AgentChange, Definition};
        let now: Definition = serde_json::from_value(serde_json::json!({
            "name": "Daily “review”: main", "prompt": "Look at what is new",
            "agent": {
                "provider": "Claude", "account": null,
                "target": {"repository": "/repo", "directory": "/repo", "channel": null},
                "surface": "Chat", "model": "haiku", "permission_mode": "plan",
            },
            "schedule": {"pattern": {"daily": {"hour": 9, "minute": 0}}, "timezone": "UTC"},
            "session_mode": "fresh", "precheck": null,
        }))
        .unwrap();
        let mut saved = now.clone();
        saved.prompt = "Look at what is old".into();
        saved.agent.model = None;
        let mut change = AgentChange {
            by: serde_json::from_value(serde_json::json!(uuid::Uuid::from_u128(7))).unwrap(),
            name: "Tidy “up”: 5 min ago".into(),
            at_ms: 0,
            with_others: false,
            with_approved: false,
            saved: Box::new(saved),
            turned_off: false,
        };
        let id = uuid::Uuid::from_u128(3);
        let edit = format!("cagents automation edit {id} --revision 1 --definition -");
        let edit = parse(&edit, None).unwrap();
        let read = |change: &AgentChange, now: &Definition| {
            let line = transcript_output::changed_bot_line(change, now, "just now");
            let text = format!("{id}\t2\tOn\n{}\n{line}\n", now.name);
            super::outcome(&edit, &text).bot
        };
        let bot = read(&change, &now).unwrap();
        assert_eq!((bot.id, bot.name.as_str()), (id, now.name.as_str()));
        assert_eq!(bot.did, "Changed");
        assert_eq!(bot.settings, "model, instructions");
        change.with_others = true;
        assert_eq!(read(&change, &now).unwrap(), bot);
        change.turned_off = true;
        assert_eq!(read(&change, &now).unwrap().did, "Changed and turned off");
        change.saved = Box::new(now.clone());
        let bot = read(&change, &now).unwrap();
        assert_eq!(
            (bot.did.as_str(), bot.settings.as_str()),
            ("Turned off", "")
        );

        let edit = parse(&format!("cagents bot edit {id} --revision 1"), None).unwrap();
        for unchanged in ["", &format!("{id}\t2\tOn\nReview\n"), "Asked the user"] {
            assert_eq!(super::outcome(&edit, unchanged).bot, None);
        }
        // Reading a bot changes nothing, whoever changed it before.
        let show = parse(&format!("cagents automation show {id}"), None).unwrap();
        let line = transcript_output::changed_bot_line(&change, &now, "just now");
        let text = format!("{id}\t2\tOn\nReview\n{line}\n");
        assert_eq!(super::outcome(&show, &text).bot, None);
    }

    fn json_run(command: &str, model: Option<&str>) -> serde_json::Value {
        use crate::agent_execution::{
            Agent, Origin, ResultSummary, Run, Spec, State, Surface, Target,
        };
        let agent = Agent {
            name: Some("reviewer".into()),
            id: crate::model::AgentId::new(),
            origin: Origin::User,
            spec: Spec {
                provider: crate::agent::Provider::Codex,
                account: None,
                target: Target {
                    repository: "/repo".into(),
                    directory: "/repo".into(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: model.map(str::to_owned),
                permission_mode: None,
                reasoning_effort: Some("low".into()),
            },
            placement: crate::agent_execution::Placement::Channel(crate::model::ChannelId::new()),
            session: None,
            console: None,
            created_ms: 0,
            closed: false,
        };
        let run = Run {
            id: crate::model::RunId::new(),
            agent: agent.id,
            state: State::Succeeded,
            revision: 1,
            accepted_ms: 0,
            started_ms: Some(1),
            finished_ms: Some(2),
            provider_key: None,
            result: ResultSummary {
                text: "Reviewed.".into(),
                ..Default::default()
            },
        };
        serde_json::json!({"ok": true, "command": command, "data": {"agent": agent, "run": run, "timed_out": false}})
    }

    #[test]
    fn single_handle_wait_reads_the_normalized_results_array() {
        let wait = parse("cagents --json agent wait reviewer", None).unwrap();
        let original = json_run("agent.wait", Some("gpt-6-luna"));
        let output = serde_json::json!({"ok": true, "command": "agent.wait", "data": {
            "results": [{"agent": original["data"]["agent"], "run": original["data"]["run"], "outcome": "succeeded"}],
            "timed_out": false, "ended_by": "runs", "outcome": "succeeded", "unresolved_runs": []
        }});
        let result = super::outcome(&wait, &output.to_string());
        let run = result.run.unwrap();
        assert_eq!(run.result, "Reviewed.");
        assert_eq!(run.state, Some(crate::agent_execution::State::Succeeded));
        assert_eq!(run.model, "gpt-6-luna");
        let multiple = parse("cagents --json agent wait reviewer implementer", None).unwrap();
        let mut partial = output;
        partial["data"]["unresolved_runs"] = serde_json::json!(["second-run"]);
        partial["data"]["timed_out"] = serde_json::json!(true);
        assert!(
            super::outcome(&multiple, &partial.to_string())
                .run
                .is_none()
        );
    }

    #[test]
    fn json_run_resolves_launch_metadata_without_inventing_unknown_defaults() {
        let mut spawn = parse("cagents --json agent spawn Review", None).unwrap();
        let reply = json_run("agent.spawn", Some("gpt-6-luna"));
        let result = super::outcome(&spawn, &reply.to_string());
        let run = result.run.as_ref().unwrap();
        assert_eq!(run.model, "gpt-6-luna");
        assert_eq!(run.provider, "codex");
        assert_eq!(run.result, "Reviewed.");
        assert_eq!(run.state, Some(crate::agent_execution::State::Succeeded));
        super::enrich(&mut spawn, &result);
        let Kind::Spawn(spawn) = spawn else { panic!() };
        assert_eq!(spawn.channel, run.channel);
        assert!(spawn.channel.is_some());
        assert_eq!(
            (
                spawn.provider.as_str(),
                spawn.model.as_str(),
                spawn.effort.as_str()
            ),
            ("codex", "gpt-6-luna", "low")
        );

        let mut unknown = parse("cagents --json agent spawn Review", None).unwrap();
        let result = super::outcome(&unknown, &json_run("agent.spawn", None).to_string());
        super::enrich(&mut unknown, &result);
        let Kind::Spawn(unknown) = unknown else {
            panic!()
        };
        assert!(unknown.model.is_empty());
        let human = parse("cagents agent spawn Review", None).unwrap();
        let result = super::outcome(&human, "Accepted agent 1a2b3c4d run 5e6f7a8b");
        assert!(result.run.unwrap().channel.is_none());
    }

    /// Status, spawn and wait print the agent's record without its launch
    /// environments, and its run is read from what remains.
    #[test]
    fn json_run_reads_a_record_without_launch_environments() {
        let status = parse("cagents --json agent status reviewer", None).unwrap();
        let mut reply = json_run("agent.status", Some("gpt-6-luna"));
        let mut agent =
            crate::agent_execution::Agent::fixture_placed_in(crate::model::ChannelId::new());
        agent.id = reply["data"]["agent"]["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        reply["data"]["agent"] = serde_json::to_value(&agent).unwrap();
        reply["data"]["agent"]["session"] = serde_json::json!({"Chat": {"launch": {"recipe": {
            "program": "claude", "arguments": [], "working_directory": "/repo"
        }}}});
        let run = super::outcome(&status, &reply.to_string()).run.unwrap();
        assert_eq!(run.provider, "claude");
        assert_eq!(run.result, "Reviewed.");
        assert_eq!(run.channel, agent.channel());
    }

    #[test]
    fn accepted_worktree_scope_is_reported_without_an_invented_channel() {
        let mut parsed = parse("cagents --json agent spawn Review", None).unwrap();
        let mut reply = json_run("agent.spawn", None);
        let scope = crate::agent_execution::Placement::Worktree {
            repository: "/repo".into(),
            path: "/repo/worktree".into(),
        };
        reply["data"]["agent"]["placement"] = serde_json::to_value(&scope).unwrap();
        let outcome = super::outcome(&parsed, &reply.to_string());
        assert_eq!(outcome.run.as_ref().unwrap().placement, Some(scope.clone()));
        assert!(outcome.run.as_ref().unwrap().channel.is_none());
        super::enrich(&mut parsed, &outcome);
        let Kind::Spawn(spawn) = parsed else {
            unreachable!()
        };
        assert_eq!(spawn.placement, Some(scope));
        assert!(spawn.channel.is_none());
    }

    #[test]
    fn spawn_preserves_explicit_channel_and_model_before_a_reply_arrives() {
        let channel = crate::model::ChannelId::new();
        let Kind::Spawn(spawn) = parse(
            &format!("cagents agent spawn --channel {channel} --model gpt-6-luna Review"),
            None,
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(spawn.channel, Some(channel));
        assert_eq!(spawn.model, "gpt-6-luna");
        assert!(spawn.provider.is_empty());

        // Only the reply says which channel a title named.
        let Kind::Spawn(named) =
            parse("cagents agent spawn --channel research Review", None).unwrap()
        else {
            panic!()
        };
        assert!(named.channel.is_none() && named.placement.is_none());
    }

    #[test]
    fn json_run_rejects_another_commands_reply_and_mismatched_agent_identity() {
        let spawn = parse("cagents --json agent spawn Review", None).unwrap();
        let mut reply = json_run("agent.status", Some("gpt-6-luna"));
        assert!(super::outcome(&spawn, &reply.to_string()).run.is_none());
        reply["command"] = "agent.spawn".into();
        reply["data"]["run"]["agent"] = serde_json::json!(crate::model::AgentId::new());
        assert!(super::outcome(&spawn, &reply.to_string()).run.is_none());
    }

    #[test]
    fn json_receipts_name_the_live_successor_and_fall_back_to_the_message_address() {
        use crate::chat::coordination::Arrival;
        use serde_json::{Value, json};

        let send = parse("cagents --json send d7f07b0d hi", None).unwrap();
        let mut output = json!({
            "ok": true,
            "command": "send",
            "data": {
                "message": {
                    "id": "45d4828a-0000-4000-8000-000000000000",
                    "from": {"lineage": null, "session": null, "title": null},
                    "to": {
                        "lineage": "7ced022f-0000-4000-8000-000000000000",
                        "session": null,
                        "title": "Previous title"
                    },
                    "reply_to": null,
                    "body": "hi",
                    "wait_until_ms": null,
                    "state": "Pending",
                    "created_ms": 0
                },
                "reach": "Conversation",
                "recipient": {
                    "id": "d7f07b0d-0000-4000-8000-000000000000",
                    "title": "Fix login",
                    "state": "Limited"
                }
            }
        });
        let read = |output: &Value| super::outcome(&send, &output.to_string()).receipt.unwrap();
        let receipt = read(&output);
        assert_eq!(receipt.recipient, r#"session d7f07b0d "Fix login""#);
        assert_eq!(receipt.message, "45d4828a");
        assert_eq!(receipt.arrival, Arrival::WhenIdle);

        let address = r#"session 7ced022f "Previous title""#;
        output["data"]["recipient"]["title"] = Value::Null;
        assert_eq!(
            read(&output).recipient,
            r#"session d7f07b0d "Previous title""#
        );
        output["data"]["recipient"]["exited"] = json!(true);
        assert_eq!(read(&output).recipient, address);
        output["data"]["recipient"]["exited"] = json!(false);
        output["data"]["reach"] = json!("Offline");
        let receipt = read(&output);
        assert_eq!(receipt.recipient, address);
        assert_eq!(receipt.arrival, Arrival::NextSession);

        output["data"]["reach"] = json!("Conversation");
        output["data"]["recipient"]["id"] = json!("invalid");
        assert_eq!(read(&output).recipient, address);
        output["data"].as_object_mut().unwrap().remove("recipient");
        assert_eq!(read(&output).recipient, address);
    }

    #[test]
    fn json_receipts_say_how_a_conversation_already_received_a_message() {
        use crate::chat::coordination::Arrival;
        use serde_json::json;

        let send = parse("cagents --json send d7f07b0d hi", None).unwrap();
        let mut output = json!({
            "ok": true,
            "command": "send",
            "data": {
                "message": {
                    "id": "45d4828a-0000-4000-8000-000000000000",
                    "from": {"lineage": null, "session": null, "title": null},
                    "to": {
                        "lineage": "d7f07b0d-0000-4000-8000-000000000000",
                        "session": "d7f07b0d-0000-4000-8000-000000000000",
                        "title": "Fix login"
                    },
                    "reply_to": null,
                    "body": "hi",
                    "wait_until_ms": null,
                    "state": "Delivered",
                    "created_ms": 0
                },
                "reach": "Conversation",
                "recipient": {
                    "id": "d7f07b0d-0000-4000-8000-000000000000",
                    "title": "Fix login",
                    "state": "Working"
                }
            }
        });
        let arrival = |output: &serde_json::Value| {
            super::outcome(&send, &output.to_string())
                .receipt
                .unwrap()
                .arrival
        };
        assert_eq!(arrival(&output), Arrival::Steered);
        output["data"]["recipient"]["state"] = json!("Idle");
        assert_eq!(arrival(&output), Arrival::Prompted);
        // Older output names no state; the conversation has it all the same.
        output["data"].as_object_mut().unwrap().remove("recipient");
        assert_eq!(arrival(&output), Arrival::Prompted);
        output["data"]["message"]["state"] = json!("Pending");
        assert_eq!(arrival(&output), Arrival::WhenIdle);
    }

    #[test]
    fn json_receipts_replies_and_failures_follow_the_cli_wire_objects() {
        use crate::agent_execution::mailbox::{Message, Party, Reach, State};
        let message = Message {
            id: crate::model::MessageId::new(),
            from: Party::user(),
            to: Party::user(),
            reply_to: None,
            body: "Can you review?".into(),
            wait_until_ms: None,
            state: State::Pending,
            created_ms: 0,
        };
        let ask = parse("cagents --json ask peer hi", None).unwrap();
        let output = serde_json::json!({"ok": true, "command": "ask", "data": {"message": message, "reach": Reach::Inbox, "replies": [message]}});
        let result = super::outcome(&ask, &output.to_string());
        assert_eq!(
            result.receipt.unwrap().arrival,
            crate::chat::coordination::Arrival::User
        );
        assert_eq!(result.messages[0].body, "Can you review?");
        let inbox = parse("cagents --json inbox", None).unwrap();
        let output =
            serde_json::json!({"ok": true, "command": "inbox", "data": {"messages": [message]}});
        assert_eq!(
            super::outcome(&inbox, &output.to_string()).messages[0].body,
            "Can you review?"
        );
        let failed = serde_json::json!({"ok":false,"error":{"kind":"handle","message":"No such recipient","details":null}});
        assert_eq!(
            super::outcome(&ask, &failed.to_string()).error.as_deref(),
            Some("No such recipient")
        );
        let timed_out = serde_json::json!({"ok":false,"error":{"kind":"timeout","message":"Sent 45d4828a to session 95fcd1b9; it arrives as soon as that conversation is idle\nNo reply within 30 s."}});
        assert!(
            super::outcome(&ask, &timed_out.to_string())
                .receipt
                .is_some()
        );
    }

    #[test]
    fn a_spawn_reads_its_run_from_what_the_cli_printed() {
        let spawn = parse("cagents agent spawn hi", None).unwrap();
        let accepted = super::outcome(&spawn, "Accepted agent 1a2b3c4d run 5e6f7a8b\n");
        assert_eq!(accepted.run.unwrap().agent, "1a2b3c4d");
        let waited = super::outcome(
            &spawn,
            "agent 1a2b3c4d (codex) run 5e6f7a8b Succeeded\n\nAll green.\n\n\nMessages arrived while waiting:\n\nab12  from the user\n  hi\n\nhint: `cagents reply ab12 MESSAGE` answers it; `cagents agent wait 1a2b3c4d` waits again",
        );
        let run = waited.run.unwrap();
        assert_eq!(run.provider, "codex");
        assert!(run.model.is_empty());
        assert!(run.channel.is_none());
        assert_eq!(run.state, Some(crate::agent_execution::State::Succeeded));
        assert_eq!(run.result, "All green.");
        assert_eq!(waited.messages.len(), 1);
        // A wait that messages ended before the run answered has no result.
        let interrupted = super::outcome(
            &spawn,
            "agent 1a2b3c4d (codex) run 5e6f7a8b Waiting\nhint: `cagents agent requests 1a2b3c4d` lists what it asks\n\nMessages arrived while waiting:\n\nab12  from the user\n  hi\n\nhint: `cagents reply ab12 MESSAGE` answers it; `cagents agent wait 1a2b3c4d` waits again",
        );
        assert_eq!(interrupted.run.unwrap().result, "");
        assert_eq!(interrupted.messages[0].body, "hi");
    }

    #[test]
    fn a_prompt_to_an_agent_reads_the_run_it_started() {
        let prompt = parse("cagents agent send 1a2b3c4d --wait Continue", None).unwrap();
        let outcome = super::outcome(
            &prompt,
            "agent 1a2b3c4d (claude) run 5e6f7a8b Succeeded\n\nDone.",
        );
        assert_eq!(outcome.run.unwrap().result, "Done.");
        assert_eq!(outcome.receipt, None);

        // With every agent slot taken it says at once that it waits for one.
        let outcome = super::outcome(
            &prompt,
            "Accepted agent 1a2b3c4d run 5e6f7a8b; no agent slot is free\nhint: `cagents agent list` shows them\nagent 1a2b3c4d (claude) run 5e6f7a8b Succeeded\n\nDone.",
        );
        let run = outcome.run.unwrap();
        assert_eq!(run.state, Some(crate::agent_execution::State::Succeeded));
        assert_eq!(run.result, "Done.");
    }

    #[test]
    fn an_ask_that_timed_out_still_reads_as_sent() {
        let ask = parse("cagents ask peer hi", None).unwrap();
        let outcome = super::outcome(
            &ask,
            "cagents: Sent 45d4828a to session 95fcd1b9; it arrives as soon as that conversation is idle\nNo reply within 30 s.",
        );
        assert_eq!(outcome.receipt.unwrap().message, "45d4828a");
    }

    #[test]
    fn a_shown_page_reads_its_kept_copy_from_either_output() {
        use crate::chat::coordination::Artifact;
        let Some(kind @ Kind::Artifact(_)) =
            parse("cagents artifact show out/report.html --title Bytes", None)
        else {
            panic!("a page");
        };
        assert_eq!(
            kind,
            Kind::Artifact(Artifact {
                file: "out/report.html".into(),
                title: Some("Bytes".into()),
            })
        );
        let shown = crate::artifact::Shown {
            id: uuid::Uuid::from_u128(5),
            title: "Bytes".into(),
            path: "/d/artifacts/x.html".into(),
            bytes: 2048,
        };
        let human = super::outcome(&kind, &crate::artifact::shown_lines(&shown));
        assert_eq!(human.artifact.as_ref(), Some(&shown));
        let json = serde_json::json!({
            "ok": true, "command": "artifact.show", "data": { "artifact": shown },
        });
        assert_eq!(
            super::outcome(&kind, &json.to_string()).artifact,
            Some(shown)
        );
        let refused = super::outcome(&kind, "cagents: The page is empty.");
        assert_eq!(
            (refused.artifact, refused.error.as_deref()),
            (None, Some("The page is empty."))
        );
        let Some(Kind::Artifact(untitled)) = parse("cagents artifact show /tmp/a.html", None)
        else {
            panic!("a page");
        };
        assert_eq!(untitled.given_title(), "a.html");
        // A title is said as the CLI keeps it: one line, and absent if blank.
        let titled = |title: &str| {
            let argv =
                ["cagents", "artifact", "show", "a.html", "--title", title].map(str::to_owned);
            match super::coordination(&argv, Text::Unseen) {
                Some(Kind::Artifact(artifact)) => artifact,
                other => panic!("a page, not {other:?}"),
            }
        };
        assert_eq!(titled("  Bytes \n   saved ").given_title(), "Bytes saved");
        let blank = titled(" ");
        assert_eq!((blank.given_title(), blank.title), ("a.html".into(), None));
    }
}
