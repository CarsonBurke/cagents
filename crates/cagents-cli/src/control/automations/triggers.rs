//! A bot's triggers by their IDs: listing them, and adding, changing and
//! removing one, which leaves the others as they are.
use super::*;
use cagents::automations::{TriggerId, When};

/// What starts `definition`'s bot, each trigger with its ID where it has more
/// than one to tell apart.
pub(super) fn starts(definition: &Definition) -> Vec<String> {
    if definition.bot.extra_triggers.is_empty() {
        lines([("Starts".to_owned(), &definition.when)])
    } else {
        human(definition)
    }
}

/// Every trigger of `definition` with its ID.
fn human(definition: &Definition) -> Vec<String> {
    lines(
        definition
            .triggers()
            .map(|(id, when)| (format!("Trigger {id}"), when)),
    )
}

/// A line for each of `named`, and all of a command.
fn lines<'a>(named: impl IntoIterator<Item = (String, &'a When)>) -> Vec<String> {
    let mut lines = Vec::new();
    for (name, when) in named {
        let mut starts = format!("{name}: {}", when_human(when));
        if when.scope() == Some(cagents::automations::PromptScope::Everywhere) {
            starts.push_str(", in every project");
        }
        lines.push(starts);
        if let When::ShellCommand {
            command,
            interval_seconds,
            timeout_seconds,
        } = when
        {
            lines.push(shell_trigger_human(
                command,
                *interval_seconds,
                *timeout_seconds,
            ));
        }
    }
    lines
}

pub(super) fn list(id: Uuid, context: &ServiceRequestContext) -> Result<CommandOutput, AppError> {
    let saved = saved(&mut context.connect()?, id, context)?;
    let triggers: Vec<_> = saved
        .definition
        .triggers()
        .map(|(id, when)| json!({"id": id, "trigger": when}))
        .collect();
    let mut lines = vec![format!(
        "{}\trevision {}\t{}",
        saved.id,
        saved.revision,
        hidden_text::shown_line(&saved.definition.name)
    )];
    lines.extend(human(&saved.definition));
    Ok(CommandOutput {
        command: "automation.triggers",
        data: json!({"id": saved.id, "revision": saved.revision, "triggers": triggers}),
        human: lines.join("\n"),
    })
}

pub(super) fn add(
    id: Uuid,
    revision: u64,
    file: &Path,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    change(id, revision, "automation.add-trigger", context, |bot| {
        let added = bot.add_trigger(read(file)?).map_err(refused)?;
        Ok((added, "added"))
    })
}

pub(super) fn edit(
    id: Uuid,
    trigger: TriggerId,
    revision: u64,
    file: &Path,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    change(id, revision, "automation.edit-trigger", context, |bot| {
        bot.edit_trigger(trigger, read(file)?).map_err(refused)?;
        Ok((trigger, "changed"))
    })
}

pub(super) fn remove(
    id: Uuid,
    trigger: TriggerId,
    revision: u64,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    change(id, revision, "automation.remove-trigger", context, |bot| {
        bot.remove_trigger(trigger).map_err(refused)?;
        Ok((trigger, "removed"))
    })
}

/// Saves the bot `id` as `apply` has it, which says of which trigger it did
/// what.
fn change(
    id: Uuid,
    revision: u64,
    command: &'static str,
    context: &ServiceRequestContext,
    apply: impl FnOnce(&mut Definition) -> Result<(TriggerId, &'static str), AppError>,
) -> Result<CommandOutput, AppError> {
    let mut client = context.connect()?;
    let before = saved(&mut client, id, context)?;
    let mut definition = before.definition;
    let (trigger, done) = apply(&mut definition)?;
    definition.validate().map_err(refused)?;
    let reply = client
        .automation_with_visibility(
            context.authority.clone(),
            Request::Edit {
                id,
                revision,
                definition,
            },
        )
        .map_err(protocol_error)?;
    if let Response::Proposal(proposal) = reply {
        return Ok(CommandOutput {
            command,
            human: format!("{}\t{}", proposal.id, asked_human(&proposal)),
            data: json!({"proposal": proposal, "trigger": trigger}),
        });
    }
    let after = automation(reply)?;
    let mut said = format!("Trigger {trigger} {done}.");
    if before.enabled && !after.enabled {
        said.push_str(" The bot is now paused.");
    }
    if after.held().next().is_some() {
        said.push_str(" Its run under way goes on.");
    }
    let human = automation_human(&after, true, context.hosted_agent(), now_ms());
    Ok(CommandOutput {
        command,
        data: json!({"automation": after, "trigger": trigger}),
        human: format!("{said}\n{human}"),
    })
}

fn saved(
    client: &mut ControlClient,
    id: Uuid,
    context: &ServiceRequestContext,
) -> Result<Automation, AppError> {
    client
        .automation_with_visibility(context.authority.clone(), Request::Show { id })
        .map_err(protocol_error)
        .and_then(automation)
}

fn automation(reply: Response) -> Result<Automation, AppError> {
    match reply {
        Response::Automation(automation) => Ok(*automation),
        _ => Err(AppError::new(
            "protocol",
            "The background service did not return the saved bot",
        )),
    }
}

fn refused(message: String) -> AppError {
    AppError::new("automation_trigger", message)
}

/// The trigger in the file at `path`, refusing a field triggers don't have.
fn read(path: &Path) -> Result<When, AppError> {
    let invalid = |error: serde_json::Error| {
        refused(format!(
            "{error}. `{} bot add-trigger --help` shows a trigger of each kind",
            crate::control::format::program()
        ))
    };
    let read = || {
        let bytes = definition_bytes(path, "automation_trigger", "trigger")?;
        let when: When = serde_json::from_slice(&bytes).map_err(invalid)?;
        let mut known = serde_json::to_value(&when).map_err(invalid)?;
        for (trigger, optional) in [("external", "label"), ("new_candidates", "schedule")] {
            if let Some(trigger) = known.get_mut(trigger).and_then(Value::as_object_mut) {
                trigger.entry(optional).or_insert(Value::Null);
            }
        }
        refuse_unknown_fields(&bytes, &known, "automation_trigger")?;
        Ok(when)
    };
    read().map_err(|error| in_definition(path, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_text(text: &str) -> Result<When, AppError> {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), text).unwrap();
        read(file.path())
    }

    #[test]
    fn the_help_shows_a_trigger_of_every_kind() {
        use clap::Parser;
        for command in ["add-trigger", "edit-trigger"] {
            let Err(help) =
                crate::control::Cli::try_parse_from(["cagents", "bot", command, "--help"])
            else {
                panic!("--help prints the help");
            };
            let help = help.to_string();
            let shown: Vec<_> = help
                .lines()
                .filter(|line| line.starts_with('{'))
                .map(|line| read_text(line).unwrap_or_else(|error| panic!("{}", error.message)))
                .collect();
            assert_eq!(shown.len(), 8, "{help}");
            let mut kinds: Vec<_> = shown.iter().map(std::mem::discriminant).collect();
            kinds.dedup();
            assert_eq!(kinds.len(), 7, "{help}");
            let mut bot = crate::control::automations::tests::test_definition();
            for when in shown {
                bot.add_trigger(when).unwrap();
            }
            bot.validate().unwrap();
        }
    }

    #[test]
    fn a_trigger_with_a_field_it_does_not_have_is_refused() {
        let external = read_text(r#"{"external": {}}"#).unwrap();
        assert_eq!(external, When::External { label: None });
        for (text, refusal) in [
            (
                r#"{"external": {"name": "CI"}}"#,
                "Unknown field \"name\" in external. It takes label",
            ),
            (
                r#"{"shell_command": {"command": "true", "interval": 60}}"#,
                "Unknown field \"interval\" in shell_command",
            ),
            (r#"{"hourly": {}}"#, "bot add-trigger --help"),
        ] {
            let error = read_text(text).unwrap_err();
            assert!(error.message.contains(refusal), "{}", error.message);
        }
    }

    #[test]
    fn each_trigger_is_listed_with_its_id() {
        let mut bot = crate::control::automations::tests::test_definition();
        bot.when = When::External { label: None };
        let command = bot
            .add_trigger(When::ShellCommand {
                command: "true\u{202e}".into(),
                interval_seconds: 60,
                timeout_seconds: 5,
            })
            .unwrap();
        let named = bot
            .add_trigger(When::External {
                label: Some("CI".into()),
            })
            .unwrap();
        bot.remove_trigger(1).unwrap();
        assert_eq!((command, named), (2, 3));
        bot.add_trigger(When::PullRequestMerged {
            scope: cagents::automations::PromptScope::Everywhere,
        })
        .unwrap();
        let lines = human(&bot);
        assert!(lines[0].starts_with("Trigger 2: "), "{lines:?}");
        assert!(lines[1].ends_with("\n    true\\u{202e}"), "{lines:?}");
        assert!(
            lines[2].starts_with("Trigger 3: ") && lines[2].contains("CI"),
            "{lines:?}"
        );
        assert_eq!(
            lines[3],
            "Trigger 4: When a pull request merges, in every project"
        );
        assert_eq!(starts(&bot), lines);

        // The only one needs no telling apart, whatever its ID.
        for trigger in [2, 4] {
            bot.remove_trigger(trigger).unwrap();
        }
        assert_eq!(bot.triggers().next().unwrap().0, 3);
        let [only] = &starts(&bot)[..] else {
            panic!("{:?}", starts(&bot));
        };
        assert!(only.starts_with("Starts: "), "{only}");
        assert!(human(&bot)[0].starts_with("Trigger 3: "));
    }
}
