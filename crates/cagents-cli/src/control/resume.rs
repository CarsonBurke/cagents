//! `cagents resume`: reopen the conversations of sessions whose provider
//! stopped, as each pane's Resume does in the app, from a shell that has no
//! window, such as a headless machine's after a reboot.
use super::*;
use cagents::agent_execution::{
    Operation, Reply,
    directory::Scope as Sessions,
    resume::{Resumed, Scope, Stopped, StoppedSessions},
};

/// What became of one named session.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Resumed(Resumed),
    Failed { session: String, reason: String },
}

pub(super) fn resume(arguments: ResumeArgs) -> Result<CommandOutput, AppError> {
    let mut client = control_daemon_client()?;
    let authority = effective_authority();
    let mut request = |operation| client.agent(authority.clone(), operation);
    let program = format::program();
    // What a scope finds is on this computer; what someone typed may not be.
    let typed = !arguments.sessions.is_empty();
    let named: Vec<String> = match scope(&arguments)? {
        None if !arguments.list && !arguments.sessions.is_empty() => arguments.sessions,
        scope => {
            // Nothing named, or --list, shows what a resume would try.
            let listing = arguments.list || scope.is_none();
            if !listing && arguments.limit.is_some() {
                return Err(AppError::new(
                    "resume",
                    "--limit limits a listing, and a resume resumes every stopped chat in scope; add --list to list them",
                ));
            }
            let scope = scope.unwrap_or(Scope::Sessions(Sessions::All));
            let found = match request(Operation::Stopped(scope.clone())).map_err(protocol_error)? {
                Reply::Stopped(found) => found,
                _ => {
                    return Err(AppError::new(
                        "resume",
                        "Unexpected reply from the background service",
                    ));
                }
            };
            if listing {
                return Ok(listed(
                    &found,
                    &scope_flag(&arguments),
                    &program,
                    arguments.limit,
                ));
            }
            found
                .sessions
                .into_iter()
                .map(|Stopped { id, .. }| id.to_string())
                .collect()
        }
    };
    // One at a time, in order: each start is admitted against the daemon's
    // capacity as the one before it settles. A refusal fails only its own
    // session; a lost connection or timeout leaves the rest untried, and
    // what already resumed is still reported.
    let mut results = Vec::with_capacity(named.len());
    let mut lost: Option<String> = None;
    for session in named {
        if let Some(reason) = &lost {
            results.push(Outcome::Failed {
                session,
                reason: format!("Not tried (connection lost): {reason}"),
            });
            continue;
        }
        results.push(match request(Operation::Resume(session.clone())) {
            Ok(Reply::Resumed(mut resumed)) => {
                if let Some(note) = &mut resumed.note {
                    format::qualify_diagnostic(note);
                }
                Outcome::Resumed(resumed)
            }
            Ok(_) => Outcome::Failed {
                session,
                reason: "Unexpected reply from the background service".into(),
            },
            Err(ControlError::Remote { mut message, .. }) => {
                format::qualify_diagnostic(&mut message);
                Outcome::Failed { session, reason: message }
            }
            Err(error) => {
                let error = protocol_error(error);
                lost = Some(error.message.clone());
                Outcome::Failed {
                    session,
                    reason: format!(
                        "{}; the background service may still be starting it, so check with `{program} resume --list` before trying again",
                        error.message
                    ),
                }
            }
        });
    }
    if typed {
        // Each refusal fails only its own session, so the command as a whole
        // has no error that could say where else one of them runs. Asking
        // takes a connection of its own, once this one is done.
        drop(client);
        for result in &mut results {
            if let Outcome::Failed { session, reason } = result {
                device_handles::elsewhere(reason, std::slice::from_ref(session));
            }
        }
    }
    Ok(output(&results, &program))
}

/// The scope flag the person gave, as the command that resumes that scope
/// spells it.
fn scope_flag(arguments: &ResumeArgs) -> String {
    if let Some(channel) = &arguments.channel {
        return if channel.is_empty() {
            "--channel".into()
        } else {
            format!("--channel {}", format::shell_word(channel))
        };
    }
    match &arguments.project {
        Some(project) => format!(
            "--project {}",
            format::shell_word(&project.to_string_lossy())
        ),
        None => "--all".into(),
    }
}

/// What a resume of the scope `flag` names would try, and what only the app
/// can reopen.
fn listed(
    found: &StoppedSessions,
    flag: &str,
    program: &str,
    limit: Option<usize>,
) -> CommandOutput {
    // Scripts get every session unless they ask for fewer.
    let shown = match limit {
        Some(_) => super::budget::rows(limit).min(found.sessions.len()),
        None => found.sessions.len(),
    };
    let rows: Vec<Value> = found.sessions[..shown]
        .iter()
        .map(|stopped| {
            json!({
                "session": stopped.id,
                "provider": stopped.provider.executable(),
                "title": stopped.title,
                "agent": stopped.agent,
                "failure": stopped.failure,
            })
        })
        .collect();
    CommandOutput {
        command: "resume",
        human: if super::human_output() {
            listed_human(found, flag, program, limit, super::budget::line_width())
        } else {
            String::new()
        },
        data: match limit {
            Some(_) => json!({
                "stopped": rows,
                "in_app_only": found.in_app_only,
                "omitted": found.sessions.len() - shown,
            }),
            None => json!({
                "stopped": rows,
                "in_app_only": found.in_app_only,
            }),
        },
    }
}

/// What [`listed`] prints: at most `limit` sessions, as `--limit` gives
/// it, each with why it stopped in a line, then how to see and resume the
/// rest.
fn listed_human(
    found: &StoppedSessions,
    flag: &str,
    program: &str,
    limit: Option<usize>,
    width: usize,
) -> String {
    let mut lines = Vec::new();
    match found.sessions.len() {
        0 => lines.push("No stopped chats to resume.".to_owned()),
        1 => lines.push("1 stopped chat can be resumed:".to_owned()),
        count => lines.push(format!("{count} stopped chats can be resumed:")),
    }
    let shown = super::budget::rows(limit).min(found.sessions.len());
    let all_ids: Vec<String> = found
        .sessions
        .iter()
        .map(|stopped| stopped.id.to_string())
        .collect();
    let id_len = format::abbreviation_among(
        all_ids[..shown].iter().map(String::as_str),
        all_ids.iter().map(String::as_str),
    );
    for (stopped, id) in found.sessions[..shown].iter().zip(&all_ids[..shown]) {
        let mut line = format!(
            "  {}  {}",
            format::prefix(id, id_len),
            stopped.provider.label()
        );
        if let Some(title) = &stopped.title {
            line.push_str(", ");
            line.push_str(&format::plain(title));
        }
        lines.push(format::clip(&line, width));
        if let Some(failure) = &stopped.failure {
            lines.push(format::clip(
                &format!("      Stopped: {}", format::plain(failure)),
                width,
            ));
        }
    }
    lines.extend(super::budget::more(
        found.sessions.len() - shown,
        ["stopped chat", "stopped chats"],
        "",
    ));
    // Set apart from the line counting those left out of the page.
    let besides = if found.sessions.is_empty() {
        ""
    } else {
        "Besides these, "
    };
    match found.in_app_only {
        0 => {}
        1 => lines.push(format!(
            "{besides}1 can be resumed only from its pane in the app."
        )),
        count => lines.push(format!(
            "{besides}{count} can be resumed only from their panes in the app."
        )),
    }
    if !found.sessions.is_empty() {
        let mut steps = Vec::new();
        if shown < found.sessions.len() {
            steps.push((
                format!("{program} resume --list {flag} --limit 0"),
                "lists them all",
            ));
        }
        steps.push((format!("{program} resume SESSION"), "resumes one"));
        steps.push((format!("{program} resume {flag}"), "resumes all of them"));
        lines.push(format::hint(&steps));
    }
    lines.join("\n")
}

/// The scope a flag names, or `None` when sessions are named one by one.
fn scope(arguments: &ResumeArgs) -> Result<Option<Scope>, AppError> {
    if let Some(channel) = &arguments.channel {
        return Ok(Some(Scope::Channel(super::channels::named_scope(channel)?)));
    }
    if arguments.all {
        return Ok(Some(Scope::Sessions(Sessions::All)));
    }
    match &arguments.project {
        Some(project) => Ok(Some(Scope::Sessions(Sessions::Project(
            super::project_argument(project.clone())?,
        )))),
        None => Ok(None),
    }
}

fn output(results: &[Outcome], program: &str) -> CommandOutput {
    let failed = results
        .iter()
        .any(|result| matches!(result, Outcome::Failed { .. }));
    let rows: Vec<Value> = results.iter().map(row).collect();
    CommandOutput {
        command: "resume",
        human: if super::human_output() {
            human(results, program)
        } else {
            String::new()
        },
        data: json!({
            "sessions": rows,
            "outcome": if failed { "failed" } else { "succeeded" },
        }),
    }
}

fn row(result: &Outcome) -> Value {
    match result {
        Outcome::Resumed(resumed) => json!({
            "session": resumed.stopped,
            "running": resumed.session,
            "provider": resumed.provider.executable(),
            "title": resumed.title,
            "agent": resumed.agent,
            "state": if resumed.already_running {
                "already_running"
            } else if resumed.starting {
                "starting"
            } else {
                "resumed"
            },
            "note": resumed.note,
        }),
        Outcome::Failed { session, reason } => json!({
            "session": session,
            "state": "failed",
            "error": reason,
        }),
    }
}

fn human(results: &[Outcome], program: &str) -> String {
    if results.is_empty() {
        return "No stopped chats to resume.".into();
    }
    let mut lines = Vec::new();
    for result in results {
        match result {
            Outcome::Resumed(resumed) => {
                let name = match &resumed.title {
                    Some(title) => format!(
                        "{} ({}, {})",
                        resumed.stopped,
                        resumed.provider.label(),
                        format::plain(title)
                    ),
                    None => format!("{} ({})", resumed.stopped, resumed.provider.label()),
                };
                let mut line = if resumed.already_running {
                    format!("Already running: {name}")
                } else if resumed.starting {
                    format!(
                        "Resumed {name}; its agent is still starting, and `{program} ls --all` shows it once it is ready. Should it stop instead, `{program} resume --list` says why"
                    )
                } else {
                    format!("Resumed {name}")
                };
                if resumed.session != resumed.stopped {
                    line.push_str(&format!(" as {}", resumed.session));
                }
                lines.push(line);
                if let Some(note) = &resumed.note {
                    lines.push(format!("  {}", format::plain(note)));
                }
            }
            Outcome::Failed { session, reason } => {
                lines.push(format!(
                    "Could not resume {session}: {}",
                    format::plain(reason)
                ));
            }
        }
    }
    let resumed = results
        .iter()
        .filter(|result| matches!(result, Outcome::Resumed(resumed) if !resumed.already_running))
        .count();
    if resumed > 0 {
        lines.push(format!(
            "Each waits idle for its next message; send one with `{program} send SESSION`."
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::{agent::Provider, model::TerminalId};

    fn resumed(already_running: bool, moved: bool) -> Resumed {
        let stopped = TerminalId::new();
        Resumed {
            stopped,
            session: if moved { TerminalId::new() } else { stopped },
            provider: Provider::Codex,
            title: Some("Fix the build".into()),
            agent: None,
            already_running,
            starting: false,
            note: None,
        }
    }

    fn parse(arguments: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("cagents").chain(arguments.iter().copied()))
    }

    #[test]
    fn resume_takes_sessions_or_one_scope_and_lists_otherwise() {
        assert!(parse(&["resume", "c4477d33", "4518d661"]).is_ok());
        assert!(parse(&["resume", "--channel"]).is_ok());
        assert!(parse(&["resume", "--all"]).is_ok());
        assert!(parse(&["resume", "--project", "cagents"]).is_ok());
        // Nothing named lists what could be resumed rather than guessing a
        // scope to start.
        assert!(parse(&["resume"]).is_ok());
        assert!(parse(&["resume", "--list"]).is_ok());
        assert!(parse(&["resume", "--list", "--channel"]).is_ok());
        assert!(parse(&["resume", "c4477d33", "--list"]).is_err());
        assert!(parse(&["resume", "c4477d33", "--all"]).is_err());
        assert!(parse(&["resume", "--channel", "--all"]).is_err());
    }

    #[test]
    fn a_listing_says_why_each_stopped_and_how_to_resume_them() {
        let id = TerminalId::new();
        let found = StoppedSessions {
            sessions: vec![Stopped {
                id,
                provider: Provider::Antigravity,
                title: Some("Fix the build".into()),
                agent: None,
                failure: Some("Antigravity sign-in needs attention".into()),
            }],
            in_app_only: 2,
        };
        let output = listed(&found, "--all", "cagents --device desktop", None);
        assert_eq!(output.exit_code(), ExitCode::SUCCESS);
        assert_eq!(output.data["in_app_only"], 2);
        assert_eq!(
            output.data["stopped"][0]["failure"],
            "Antigravity sign-in needs attention"
        );
        let text = listed_human(
            &found,
            "--all",
            "cagents --device desktop",
            None,
            crate::control::budget::LINE_WIDTH,
        );
        assert!(text.starts_with("1 stopped chat can be resumed:"), "{text}");
        let short = &id.to_string()[..8];
        assert!(
            text.contains(&format!("  {short}  Antigravity, Fix the build")),
            "{text}"
        );
        assert!(
            !text.contains(&id.to_string()),
            "human listing should use minimal unique prefix, not raw UUID: {text}"
        );
        assert_eq!(output.data["stopped"][0]["session"], id.to_string());
        assert!(
            text.contains("Stopped: Antigravity sign-in needs attention"),
            "{text}"
        );
        assert!(
            text.contains("Besides these, 2 can be resumed only from their panes"),
            "{text}"
        );
        assert!(
            text.ends_with(
                "hint: `cagents --device desktop resume SESSION` resumes one; \
                 `cagents --device desktop resume --all` resumes all of them"
            ),
            "{text}"
        );

        // Many are listed a page at a time.
        let many = StoppedSessions {
            sessions: (0..50).map(|_| found.sessions[0].clone()).collect(),
            in_app_only: 0,
        };
        let text = listed_human(
            &many,
            "--all",
            "cagents",
            None,
            crate::control::budget::LINE_WIDTH,
        );
        assert_eq!(text.lines().count(), 1 + 2 * 20 + 2, "{text}");
        assert!(text.contains("\n+30 more stopped chats\n"), "{text}");
        assert!(
            text.contains("`cagents resume --list --all --limit 0` lists them all"),
            "{text}"
        );
        // Scripts get them all unless they ask for fewer.
        assert_eq!(
            listed(&many, "--all", "cagents", None).data["stopped"]
                .as_array()
                .unwrap()
                .len(),
            50
        );
        let limited = listed(&many, "--all", "cagents", Some(5)).data;
        assert_eq!(limited["stopped"].as_array().unwrap().len(), 5);
        assert_eq!(limited["omitted"], 45);
        let empty = listed_human(
            &StoppedSessions::default(),
            "--all",
            "cagents",
            None,
            crate::control::budget::LINE_WIDTH,
        );
        assert_eq!(empty, "No stopped chats to resume.");

        // Colliding 8-char prefixes expand past the UUID hyphen.
        let colliding = StoppedSessions {
            sessions: vec![
                Stopped {
                    id: "abcdef00-0000-4000-8000-000000000001".parse().unwrap(),
                    provider: Provider::Claude,
                    title: Some("First".into()),
                    agent: None,
                    failure: None,
                },
                Stopped {
                    id: "abcdef00-1000-4000-8000-000000000002".parse().unwrap(),
                    provider: Provider::Codex,
                    title: Some("Second".into()),
                    agent: None,
                    failure: None,
                },
            ],
            in_app_only: 0,
        };
        let text = listed_human(
            &colliding,
            "--all",
            "cagents",
            None,
            crate::control::budget::LINE_WIDTH,
        );
        assert!(text.contains("  abcdef00-0  Claude Code, First"), "{text}");
        assert!(text.contains("  abcdef00-1  Codex, Second"), "{text}");
        assert!(!text.contains("abcdef00-0000-4000"), "{text}");
    }

    #[test]
    fn a_failed_resume_says_why_and_fails_the_command() {
        let reason = "Antigravity sign-in needs attention";
        let results = [
            Outcome::Resumed(resumed(false, false)),
            Outcome::Failed {
                session: "a3d7ff73".into(),
                reason: reason.into(),
            },
        ];
        let output = output(&results, "cagents");
        assert_eq!(output.data["outcome"], "failed");
        assert_eq!(output.exit_code(), ExitCode::from(4));
        assert_eq!(output.data["sessions"][1]["error"], reason);
        let text = human(&results, "cagents");
        assert!(
            text.contains(&format!("Could not resume a3d7ff73: {reason}")),
            "{text}"
        );
    }

    #[test]
    fn the_listing_names_a_successor_and_what_was_already_running() {
        let moved = resumed(false, true);
        let running = resumed(true, false);
        let results = [
            Outcome::Resumed(moved.clone()),
            Outcome::Resumed(running.clone()),
        ];
        let output = output(&results, "cagents");
        assert_eq!(output.data["outcome"], "succeeded");
        assert_eq!(output.data["sessions"][1]["state"], "already_running");
        let text = human(&results, "cagents");
        assert!(
            text.contains(&format!(
                "Resumed {} (Codex, Fix the build) as {}",
                moved.stopped, moved.session
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!("Already running: {}", running.stopped)),
            "{text}"
        );
        assert!(text.contains("cagents send SESSION"), "{text}");
        assert_eq!(human(&[], "cagents"), "No stopped chats to resume.");
    }
}
