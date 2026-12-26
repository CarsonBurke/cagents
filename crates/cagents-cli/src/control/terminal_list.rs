//! Fixed metadata projection of one existing terminal inventory read.
use super::*;
use cagents::model::TerminalExit;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Running,
    Exited,
    RelaunchAvailable,
    Failed,
    Unavailable,
}

#[derive(Serialize)]
struct Entry<'a> {
    id: TerminalId,
    state: State,
    title: Option<&'a str>,
    attached: bool,
    program: &'a str,
    working_directory: &'a Path,
    exit: Option<&'a TerminalExit>,
}

fn entry<'a>(terminal: &'a TerminalDescriptor, proof: &HostSessionProof) -> Entry<'a> {
    let (state, exit) = if terminal.session.continuity.can_resume_live(proof) {
        (State::Running, None)
    } else {
        match &terminal.session.continuity {
            TerminalContinuity::Exited { last_exit }
            | TerminalContinuity::RelaunchAvailable {
                last_exit: Some(last_exit),
                ..
            } => (State::Exited, Some(last_exit)),
            TerminalContinuity::RelaunchAvailable {
                last_exit: None, ..
            } => (State::RelaunchAvailable, None),
            TerminalContinuity::Failed { .. } => (State::Failed, None),
            TerminalContinuity::Live { .. } | TerminalContinuity::DetachedSameBoot { .. } => {
                (State::Unavailable, None)
            }
        }
    };
    Entry {
        id: terminal.session.id,
        state,
        title: terminal.title.as_deref(),
        attached: terminal.attached,
        program: &terminal.session.launch.program,
        working_directory: &terminal.session.launch.working_directory,
        exit,
    }
}

fn state_label(row: &Entry<'_>) -> String {
    match row.state {
        State::Running => "running".into(),
        State::Exited => match row.exit {
            Some(TerminalExit {
                signal: Some(signal),
                ..
            }) => format!("exited (signal {signal})"),
            Some(TerminalExit {
                code: Some(code), ..
            }) => format!("exited ({code})"),
            _ => "exited (unknown status)".into(),
        },
        State::RelaunchAvailable => "relaunch available".into(),
        State::Failed => "failed".into(),
        State::Unavailable => "unavailable".into(),
    }
}

/// `rows` in a table whose lines fit in `width` columns, their titles cut
/// to fit, then their directories.
fn human(rows: &[Entry<'_>], width: usize, empty: &str) -> String {
    super::budget::fitted_table(
        ["TERMINAL", "STATE", "TITLE", "DIRECTORY"],
        rows.iter()
            .map(|row| {
                [
                    row.id.to_string(),
                    state_label(row),
                    row.title.unwrap_or("unknown").into(),
                    super::format::location(row.working_directory, None),
                ]
            })
            .collect(),
        super::budget::Fit {
            flex: 2,
            paths: &[3],
        },
        width,
        empty,
    )
}

pub(super) fn list(
    terminals: &[TerminalDescriptor],
    proof: &HostSessionProof,
    all: bool,
    exited: bool,
    limit: Option<usize>,
) -> CommandOutput {
    let rows = terminals
        .iter()
        .map(|terminal| entry(terminal, proof))
        .filter(|row| {
            all || if exited {
                row.state == State::Exited
            } else {
                row.state == State::Running
            }
        })
        .collect::<Vec<_>>();
    let empty = if all {
        "No terminals"
    } else if exited {
        "No terminals with a recorded exit"
    } else {
        "No running terminals"
    };
    let shown = super::budget::rows(limit).min(rows.len());
    let omitted = rows.len() - shown;
    let mut text = human(&rows[..shown], super::budget::line_width(), empty);
    let mut again = format!("{} terminal list", super::format::program());
    if all {
        again.push_str(" --all");
    } else if exited {
        again.push_str(" --exited");
    }
    if let Some(ending) = super::budget::ending(omitted, ["terminal", "terminals"], &again) {
        text.push('\n');
        text.push_str(&ending);
    }
    // Scripts get every terminal unless they ask for fewer.
    let data = match limit {
        Some(_) => json!({"terminals": &rows[..shown], "proof": proof, "omitted": omitted}),
        None => json!({"terminals": rows, "proof": proof}),
    };
    CommandOutput {
        command: "terminal.list",
        human: text,
        data,
    }
}

pub(super) fn show(terminal: &TerminalDescriptor, proof: &HostSessionProof) -> CommandOutput {
    CommandOutput {
        command: "terminal.show",
        // One terminal's whole title is what `show` is for.
        human: human(&[entry(terminal, proof)], usize::MAX, "No terminals"),
        data: json!({"terminal": terminal, "proof": proof}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proof() -> HostSessionProof {
        HostSessionProof {
            host_session_id: cagents::model::HostSessionId::new("terminal-list"),
            boot_id: cagents::model::BootId::new("private-boot"),
            host_incarnation: cagents::model::HostIncarnation::new("private-incarnation"),
        }
    }

    fn terminal(continuity: TerminalContinuity) -> TerminalDescriptor {
        let mut row = TerminalDescriptor::relaunchable(
            TerminalId::new(),
            LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec!["-l".into()],
                working_directory: "/fixture".into(),
                environment: BTreeMap::from([("FIXTURE_VALUE".into(), "show only".into())]),
                unset_environment: Default::default(),
            },
            None,
        );
        row.title = Some("Native title".into());
        row.session.resume_hint = Some("fixture recovery metadata".into());
        row.session.continuity = continuity;
        row
    }

    #[test]
    fn terminal_list_filters_use_current_live_proof_and_recorded_exit_only() {
        let current = proof();
        let running = terminal(TerminalContinuity::DetachedSameBoot {
            host_session_id: current.host_session_id.clone(),
            boot_id: current.boot_id.clone(),
            host_incarnation: current.host_incarnation.clone(),
        });
        let mut stale = running.clone();
        stale.session.id = TerminalId::new();
        stale.session.continuity = TerminalContinuity::Live {
            host_session_id: current.host_session_id.clone(),
            boot_id: current.boot_id.clone(),
            host_incarnation: cagents::model::HostIncarnation::new("different"),
        };
        let mut exited = running.clone();
        exited.session.id = TerminalId::new();
        exited.session.continuity = TerminalContinuity::Exited {
            last_exit: TerminalExit {
                code: Some(3),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        };
        let unknown = TerminalDescriptor::relaunchable(
            TerminalId::new(),
            running.session.launch.clone(),
            None,
        );
        let rows = [running, stale, exited, unknown];
        let live = list(&rows, &current, false, false, None);
        assert_eq!(live.data["terminals"].as_array().unwrap().len(), 1);
        assert_eq!(live.data["terminals"][0]["state"], "running");
        assert!(live.human.starts_with("TERMINAL"));
        let ended = list(&rows, &current, false, true, None);
        assert_eq!(ended.data["terminals"].as_array().unwrap().len(), 1);
        assert!(ended.human.contains("exited (3)"));
        let all = list(&rows, &current, true, false, None);
        assert_eq!(all.data["terminals"].as_array().unwrap().len(), 4);
        assert_eq!(all.data["terminals"][1]["state"], "unavailable");
        assert_eq!(all.data["terminals"][3]["state"], "relaunch_available");
        assert!(
            !all.human.contains("hibernated"),
            "absence of an exit does not establish hibernation"
        );
    }

    /// #7377: a machine running 150 terminals lists a page of them, each on
    /// one line, and says how to list the rest; scripts still get them all
    /// unless they ask for fewer.
    #[test]
    fn many_terminals_list_in_a_bounded_page() {
        let current = proof();
        let rows: Vec<TerminalDescriptor> = (0..150)
            .map(|index| {
                let mut row = terminal(TerminalContinuity::DetachedSameBoot {
                    host_session_id: current.host_session_id.clone(),
                    boot_id: current.boot_id.clone(),
                    host_incarnation: current.host_incarnation.clone(),
                });
                row.title = Some(format!(
                    "{index}: please look into why the nightly job keeps failing on the \
                     integration lane and fix whatever is wrong with it"
                ));
                row
            })
            .collect();
        let listed = list(&rows, &current, false, false, None);
        let lines: Vec<&str> = listed.human.lines().collect();
        assert_eq!(
            lines.len(),
            1 + crate::control::budget::DEFAULT_ROWS + 2,
            "{}",
            listed.human
        );
        let width = crate::control::budget::line_width().max(crate::control::budget::LINE_WIDTH);
        assert!(
            lines.iter().all(|line| line.starts_with("hint: ")
                || unicode_width::UnicodeWidthStr::width(*line) <= width),
            "{}",
            listed.human
        );
        assert!(
            listed.human.contains("\n+130 more terminals\n"),
            "{}",
            listed.human
        );
        assert!(
            listed
                .human
                .ends_with("terminal list --limit 0` lists them all"),
            "{}",
            listed.human
        );
        assert_eq!(listed.data["terminals"].as_array().unwrap().len(), 150);
        assert!(listed.data.get("omitted").is_none());

        let page = list(&rows, &current, false, false, Some(5));
        assert_eq!(page.data["terminals"].as_array().unwrap().len(), 5);
        assert_eq!(page.data["omitted"], 145);
        let all = list(&rows, &current, false, false, Some(0));
        assert_eq!(all.human.lines().count(), 151);
    }

    #[test]
    fn terminal_list_json_is_lean_while_show_keeps_the_full_descriptor() {
        let current = proof();
        let row = terminal(TerminalContinuity::Exited {
            last_exit: TerminalExit {
                code: None,
                signal: Some("Killed".into()),
                occurred_at_unix_ms: 1,
            },
        });
        let shown = show(&row, &current);
        assert_eq!(
            shown.data["terminal"]["session"]["launch"]["environment"]["FIXTURE_VALUE"],
            "show only"
        );
        assert_eq!(
            shown.data["terminal"]["session"]["resume_hint"],
            "fixture recovery metadata"
        );
        let output = list(&[row], &current, true, false, None);
        let entry = &output.data["terminals"][0];
        assert_eq!(entry["state"], "exited");
        assert_eq!(entry["title"], "Native title");
        assert_eq!(entry["exit"]["signal"], "Killed");
        for field in ["session", "launch", "environment", "resume_hint", "recipe"] {
            assert!(entry.get(field).is_none());
        }
        assert!(output.human.contains("exited (signal Killed)"));
    }

    #[test]
    fn terminal_list_has_explicit_empty_states_and_grammar() {
        let current = proof();
        assert_eq!(
            list(&[], &current, false, false, None).human,
            "No running terminals"
        );
        assert_eq!(list(&[], &current, true, false, None).human, "No terminals");
        assert_eq!(
            list(&[], &current, false, true, None).human,
            "No terminals with a recorded exit"
        );
        for flag in ["--all", "--exited"] {
            assert!(Cli::try_parse_from(["cagents", "terminal", "list", flag]).is_ok());
        }
        assert!(Cli::try_parse_from(["cagents", "terminal", "list", "--all", "--exited"]).is_err());
        assert!(
            Cli::try_parse_from([
                "cagents",
                "terminal",
                "show",
                "00000000-0000-4000-8000-000000000001"
            ])
            .is_ok()
        );
    }
}
