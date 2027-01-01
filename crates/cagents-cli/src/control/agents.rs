use super::fields::Detail;
use super::patience::patiently;
use super::*;
use cagents::control::grammar::agents::*;
#[cfg(test)]
use cagents::control::transcript_output::read_run;
use cagents::control::transcript_output::{ARRIVED, PLACED_IN, PlacedIn, WORK_ACCEPTED};
use cagents::{
    agent_execution::{
        Accepted, Agent, Authority, Control, Destination, HostedSession, Operation, Placement,
        ProviderExit, Reply, Run, Spec, State, Submit, Summary, Surface,
        TAKEN_OVER_AFTER_INTERRUPTION, Target,
        directory::{self, Member, Relation, Scope},
    },
    model::{AgentId, RunId, TerminalId, id_prefix},
    terminal::ipc::{capabilities::Capability, named::AgentLost},
    workspace_model::primary_checkout,
};
mod console;

/// The providers an agent can be spawned with: those with native chat.
const CHOOSE_PROVIDER: &str = "Choose --provider claude, codex, agy, muse or omp";

/// Resolves `--model` on `agent spawn` against the daemon's cached model
/// catalog, inferring the provider when unambiguous. Falls back cleanly when
/// talking to an older daemon that predates `models.catalog.v1`.
fn resolve_spawn_model(
    session: &mut Session,
    raw_model: &str,
    explicit_provider: Option<cagents::agent::Provider>,
    caller_provider: Option<cagents::agent::Provider>,
    account: Option<&cagents::account::AccountId>,
) -> Result<(Option<cagents::agent::Provider>, Option<String>), AppError> {
    let (prefix_provider, stripped) = cagents::model_catalog::split_provider_prefix(raw_model);
    if let (Some(named), Some(expected)) = (prefix_provider, explicit_provider)
        && named != expected
    {
        return Err(super::models::resolution_error(
            cagents::model_catalog::Resolution::ProviderMismatch {
                query: raw_model.to_owned(),
                named,
                expected,
            },
        ));
    }
    let scoped_provider = explicit_provider.or(prefix_provider);
    // What the named account itself lists comes first. A short name only
    // another account's list explains still becomes its full ID, which the
    // daemon then warns that this account doesn't list.
    if let Some(account) = account
        // The list only advises; whether the account can start is the
        // launch's to say.
        && let Ok(Some(own)) = session.model_catalog(scoped_provider, Some(account.clone()))
        && !matches!(
            cagents::model_catalog::resolve(raw_model, scoped_provider, caller_provider, &own),
            cagents::model_catalog::Resolution::NotFound { .. }
        )
    {
        return resolve_spawn_model_in_report(raw_model, explicit_provider, caller_provider, &own);
    }
    let report = match session.model_catalog(scoped_provider, None) {
        // With the provider named, the launch can judge the model.
        Err(_) if scoped_provider.is_some() => None,
        report => report?,
    };
    let Some(report) = report else {
        // Older daemon without `models.catalog.v1`: honor an explicit
        // `<provider>/<id>` prefix and otherwise pass the raw model through.
        return match scoped_provider {
            Some(p) => Ok((Some(p), Some(stripped.to_owned()))),
            None if caller_provider.is_some() => Ok((None, Some(raw_model.to_owned()))),
            None => Err(AppError::new("agent_request", CHOOSE_PROVIDER)),
        };
    };
    resolve_spawn_model_in_report(raw_model, explicit_provider, caller_provider, &report)
}

/// The account `reference` names on `agent spawn` without `--provider`: one
/// of the caller's own provider before any other's.
fn resolve_spawn_account(
    reference: cagents::account::reference::AccountRef,
    caller_provider: Option<cagents::agent::Provider>,
) -> Result<super::accounts::reference::Resolved, AppError> {
    use cagents::account::reference::AccountRef;
    if caller_provider.is_some() && matches!(reference, AccountRef::Name { provider: None, .. }) {
        match super::accounts::reference::resolve(reference.clone(), caller_provider) {
            Err(error) if error.kind == "unknown_account" => {}
            settled => return settled,
        }
    }
    super::accounts::reference::resolve(reference, None)
}

fn resolve_spawn_model_in_report(
    raw_model: &str,
    explicit_provider: Option<cagents::agent::Provider>,
    caller_provider: Option<cagents::agent::Provider>,
    report: &cagents::model_catalog::Report,
) -> Result<(Option<cagents::agent::Provider>, Option<String>), AppError> {
    use cagents::agent::Provider;
    use cagents::model_catalog::{Resolution, resolve, split_provider_prefix};

    let (prefix_provider, stripped) = split_provider_prefix(raw_model);
    let scoped_provider = explicit_provider.or(prefix_provider);
    // Claude Code takes its aliases and full IDs whether or not it lists them,
    // so a Claude agent naming one means its own provider, even where another
    // provider is the only one to list it. An ID a reseller lists with its
    // vendor, such as `anthropic/claude-fable-5-1`, is the reseller's.
    // `default` is the provider's choice.
    if let Some(provider) = scoped_provider.or(caller_provider)
        && (stripped == "default"
            || scoped_provider.is_none()
                && provider == Provider::Claude
                && !stripped.contains(char::is_whitespace)
                && cagents::chat::draft_model::claude_takes_unlisted(stripped)
                && !(stripped.contains('/')
                    && report
                        .providers
                        .iter()
                        .flat_map(|listed| &listed.models)
                        .any(|model| model.id.eq_ignore_ascii_case(stripped))))
    {
        return Ok((Some(provider), Some(stripped.to_owned())));
    }
    match resolve(raw_model, explicit_provider, caller_provider, report) {
        Resolution::Resolved {
            provider, model, ..
        } => Ok((Some(provider), Some(model))),
        // Oh My Pi picks the vendor itself for an ID several of them sell.
        Resolution::Ambiguous { ref matches, .. }
            if scoped_provider.or(caller_provider) == Some(Provider::Omp)
                && matches.iter().all(|found| {
                    found
                        .id
                        .rsplit_once('/')
                        .is_some_and(|(_, tail)| tail.eq_ignore_ascii_case(stripped))
                }) =>
        {
            Ok((Some(Provider::Omp), Some(stripped.to_owned())))
        }
        err @ (Resolution::Ambiguous { .. } | Resolution::ProviderMismatch { .. }) => {
            Err(super::models::resolution_error(err))
        }
        not_found @ Resolution::NotFound { provider, .. } => {
            // When the caller explicitly named a provider (via `--provider`,
            // `--account`, or `<provider>/...`), keep passing unlisted IDs
            // through so full/unlisted provider IDs (e.g. Claude/Codex) and
            // uncached catalogs continue working as before. So does an ID in
            // the naming of the caller's own provider.
            if let Some(provider) = scoped_provider.or(provider) {
                return Ok((Some(provider), Some(stripped.to_owned())));
            }
            // When `--provider` was omitted from an agent session whose own
            // provider has no cached catalog yet, preserve passthrough to the
            // caller's provider. Otherwise surface the self-correcting error.
            if let Some(cp) = caller_provider {
                let caller_has_models = report
                    .providers
                    .iter()
                    .find(|pm| pm.provider == cp)
                    .is_some_and(|pm| !pm.models.is_empty());
                if !caller_has_models {
                    return Ok((Some(cp), Some(raw_model.to_owned())));
                }
            }
            Err(super::models::resolution_error(not_found))
        }
    }
}

/// The harness the person set for new chats, for an agent spawned from no
/// agent's session, and what is said when another stands in for it. The
/// provider has to be named where they set none, or `snapshot`, the daemon's
/// Accounts, doesn't say, as an older daemon's or one whose settings can't be
/// read.
fn chosen_harness(
    snapshot: &serde_json::Value,
) -> Result<(cagents::agent::Provider, Option<String>), AppError> {
    use cagents::new_agents::{Computer, Defaults};
    let unnamed = || AppError::new("agent_request", CHOOSE_PROVIDER);
    let defaults: Defaults = snapshot
        .get("new_agents")
        .and_then(|defaults| serde::Deserialize::deserialize(defaults).ok())
        .filter(Defaults::sets_start)
        .ok_or_else(unnamed)?;
    let computer = Computer::read(snapshot);
    let harness = defaults.harness(None, |provider| computer.standing(provider));
    let provider = harness.provider.ok_or_else(unnamed)?;
    Ok((
        provider,
        harness.stand_in().map(|replaced| replaced.sentence()),
    ))
}

/// The default permission mode the person set for `provider`'s new chats, as a
/// launch names it, from `snapshot`, the daemon's Accounts. For a daemon that
/// says what they set but doesn't start agents by it. Whether policy allows
/// the mode is left to that computer, as for one they name themselves.
fn fixed_permission_mode(
    snapshot: &serde_json::Value,
    provider: cagents::agent::Provider,
) -> Result<Option<String>, AppError> {
    use cagents::{chat::permission_mode, new_agents::Defaults};
    let defaults: Option<Defaults> = snapshot
        .get("new_agents")
        .and_then(|defaults| serde::Deserialize::deserialize(defaults).ok());
    let Some(defaults) = defaults.filter(|defaults| defaults.sets_permission_mode(provider)) else {
        return Ok(None);
    };
    let Some(mode) = defaults.chosen_permission_mode(provider) else {
        return Ok(None);
    };
    if !permission_mode::spec_takes(provider, mode) {
        return Err(AppError::new(
            "agent_request",
            format!(
                "{} can't start in {mode}, the permissions set for new chats. Choose --permission-mode",
                provider.label()
            ),
        ));
    }
    Ok(Some(permission_mode::spec_mode(provider, mode).to_owned()))
}

fn read(prompt: PromptArgs) -> Result<String, AppError> {
    if let Some(text) = prompt.flag {
        check_text_length(
            text.len(),
            "prompt",
            cagents::agent_execution::MAX_PROMPT_BYTES,
        )?;
        return Ok(text);
    }
    read_text(
        prompt.text,
        prompt.prompt_file,
        "prompt",
        "Give a prompt, --prompt-file FILE, or - to read standard input",
        cagents::agent_execution::MAX_PROMPT_BYTES,
    )
}

/// Text given as an argument, in a file, or, for a lone `-` as either, on
/// standard input.
pub(super) fn read_text(
    text: Option<String>,
    file: Option<PathBuf>,
    code: &'static str,
    missing: &'static str,
    limit: usize,
) -> Result<String, AppError> {
    match (text, file) {
        (Some(text), _) if standard_input(&text) => {
            read_bounded_text(io::stdin().lock(), code, limit)
        }
        (Some(text), _) => {
            check_text_length(text.len(), code, limit)?;
            Ok(text)
        }
        (None, Some(path)) if standard_input(&path) => {
            read_bounded_text(io::stdin().lock(), code, limit)
        }
        (None, Some(path)) => {
            let file = std::fs::File::open(&path)
                .map_err(|error| AppError::new(code, format!("{}: {error}", path.display())))?;
            read_bounded_text(file, code, limit).map_err(|error| {
                AppError::new(code, format!("{}: {}", path.display(), error.message))
            })
        }
        // Standard input is read only when asked for: a caller whose input
        // is a pipe that never closes would otherwise wait forever on
        // forgotten text.
        (None, None) => Err(AppError::new(code, missing)),
    }
}

fn read_bounded_text(
    reader: impl Read,
    code: &'static str,
    limit: usize,
) -> Result<String, AppError> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| AppError::new(code, error))?;
    check_text_length(bytes.len(), code, limit)?;
    String::from_utf8(bytes).map_err(|error| AppError::new(code, error))
}

fn check_text_length(length: usize, code: &'static str, limit: usize) -> Result<(), AppError> {
    if length > limit {
        Err(AppError::new(
            code,
            format!("The {code} exceeds {limit} bytes"),
        ))
    } else {
        Ok(())
    }
}

fn retry_key(retry: RetryArgs) -> String {
    retry
        .idempotency_key
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
}

trait ResultTail {
    fn result(self, text: &str) -> String;
}

impl ResultTail for ShowArgs {
    /// The end of a result, as much as was asked for, with a line saying how
    /// much was left out. Pictures in what was left out are still named, or
    /// whoever started the agent wouldn't know there is something to show.
    fn result(self, text: &str) -> String {
        let text = text.trim_end();
        let lines: Vec<&str> = text.lines().collect();
        if self.full || lines.len() <= self.tail {
            return text.to_owned();
        }
        let hidden = lines.len() - self.tail;
        let (earlier, shown) = lines.split_at(hidden);
        let mut pictures: Vec<&str> = earlier
            .iter()
            .rev()
            .copied()
            .filter(|line| names_picture(line))
            .take(MAX_EARLIER_PICTURES)
            .collect();
        pictures.reverse();
        let mut text = format!(
            "… {hidden} earlier line{} (--full for all)",
            if hidden == 1 { "" } else { "s" },
        );
        if !pictures.is_empty() {
            text.push_str(", with these pictures:\n");
            text.push_str(&pictures.join("\n"));
            text.push('\n');
        }
        text.push('\n');
        text.push_str(&shown.join("\n"));
        text
    }
}

/// How many lines with pictures are named of those a result's end leaves out.
const MAX_EARLIER_PICTURES: usize = 8;

/// Whether `line` shows a picture in Markdown, as `![After](/a/after.png)`.
/// A long line is prose or carries the picture's own bytes.
fn names_picture(line: &str) -> bool {
    line.len() <= 1024
        && line
            .split_once("![")
            .is_some_and(|(_, rest)| rest.contains("]("))
}

/// Refuses a working directory that the open project `containing` it, if
/// any, shows is not in `project`. The refusal names the project by the
/// checkout a person opened, not its Git directory.
///
/// A `keyed` request may retry one the daemon accepted while its directory
/// was there; once gone, that directory is in no project, so the daemon,
/// which knows the first acceptance, judges it.
fn inside_project(
    directory: &Path,
    project: &Path,
    containing: Option<&Path>,
    keyed: bool,
) -> Result<(), AppError> {
    if containing == Some(project) || (containing.is_none() && keyed) {
        return Ok(());
    }
    Err(AppError::new(
        "target",
        format!(
            "{} is not in the project {}; pass a directory inside it",
            super::format::location(directory, None),
            super::format::location(primary_checkout(project), None)
        ),
    ))
}

pub(super) fn state_label(state: cagents::agent_execution::State) -> &'static str {
    match state {
        cagents::agent_execution::State::Accepted => "Queued",
        cagents::agent_execution::State::Running => "Running",
        cagents::agent_execution::State::Waiting => "Waiting for input",
        cagents::agent_execution::State::Succeeded => "Succeeded",
        cagents::agent_execution::State::Failed => "Failed",
        cagents::agent_execution::State::Cancelled => "Cancelled",
        cagents::agent_execution::State::Interrupted => "Outcome unknown",
    }
}

/// A compact row for an agent, separate from the full record printed by `agent status`. `created_at` is in Unix seconds.
/// `taken_over` is whether a person took it over after its run was interrupted.
fn summary_row(
    summary: &Summary,
    projects: &[ModelProject],
    stopped: &[AgentLost],
    going: &[(AgentId, String)],
    exits: &[(AgentId, String)],
    taken_over: bool,
    detail: Detail,
) -> Value {
    use super::fields::{Row, seconds, word};
    let agent = &summary.agent;
    let target = &agent.spec.target;
    let worktree = match &agent.placement {
        Placement::Worktree { path, .. } => Some(path),
        Placement::Channel(_) => None,
    };
    let session = agent.session.as_ref().map(|session| match session {
        HostedSession::Chat(chat) => json!(chat.id),
        HostedSession::Terminal(terminal) => json!(terminal.id),
    });
    Row::new(detail)
        .put("id", agent.id)
        .put("name", &agent.name)
        .put("provider", agent.spec.provider.executable())
        .put("model", &agent.spec.model)
        .put("account", &agent.spec.account)
        .put("state", word(summary.state))
        .put("taken_over", taken_over)
        .put("run", summary.run)
        .put("exit", exit_note(summary, stopped, exits))
        .put("stopped", stopped_note(summary, stopped))
        .put("background", going_note(summary, going))
        .put(
            "project",
            projects
                .iter()
                .find(|project| project.repository == target.repository)
                .map(|project| &project.name),
        )
        .put("directory", &target.directory)
        .put("channel", agent.channel())
        .put("worktree", worktree)
        .put("session", session)
        .put("console", agent.console.as_ref().map(|console| console.id))
        .put("created_at", seconds(agent.created_ms))
        .into_value()
}

/// The caller's agents, one row each, named by the shortest prefixes that
/// tell their agent and run IDs apart. A project every agent works in is
/// named once, after the rows, and their directories are shown relative to
/// it; agents across projects each name theirs and show directories whole.
#[allow(clippy::too_many_arguments)]
fn list_human(
    summaries: &[Summary],
    projects: &[ModelProject],
    stopped: &[AgentLost],
    going: &[(AgentId, String)],
    exits: &[(AgentId, String)],
    program: &str,
    limit: Option<usize>,
    width: usize,
) -> String {
    use super::{budget, format};
    let others = other_stopped(summaries, stopped);
    // Handles name an agent or a run, so a prefix must tell all of them apart,
    // including those omitted from the current page.
    let handles = Handles::among(summaries, &[]);
    let shown_count = budget::rows(limit).min(summaries.len());
    let omitted = summaries.len() - shown_count;
    let shown = &summaries[..shown_count];
    let project_of = |summary: &Summary| {
        let repository = &summary.agent.spec.target.repository;
        let root = primary_checkout(repository).to_owned();
        let name = projects
            .iter()
            .find(|project| project.repository == *repository)
            .map(|project| project.name.clone())
            .or_else(|| {
                root.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| root.display().to_string());
        (name, root)
    };
    let single = match shown {
        [first, rest @ ..]
            if rest.iter().all(|summary| {
                summary.agent.spec.target.repository == first.agent.spec.target.repository
            }) =>
        {
            Some(project_of(first))
        }
        _ => None,
    };
    let root = single.as_ref().map(|(_, root)| root.as_path());
    let rows: Vec<[String; 9]> = shown
        .iter()
        .map(|summary| {
            let directory = &summary.agent.spec.target.directory;
            [
                handles.name(summary.agent.id),
                summary.agent.name.clone().unwrap_or_default(),
                summary.agent.spec.provider.executable().into(),
                match exit_note(summary, stopped, exits) {
                    Some(exit) => {
                        format!("{} ({})", state_label(summary.state), format::plain(exit))
                    }
                    None => state_label(summary.state).into(),
                },
                handles.name(summary.run),
                if single.is_some() {
                    String::new()
                } else {
                    project_of(summary).0
                },
                match root {
                    Some(root) if directory == root => String::new(),
                    root => format::location(directory, root),
                },
                stopped_note(summary, stopped)
                    .map(format::plain)
                    .unwrap_or_default(),
                going_note(summary, going).unwrap_or_default().to_owned(),
            ]
        })
        .collect();
    let flex = if rows.iter().any(|row| !row[7].is_empty()) {
        7
    } else if rows.iter().any(|row| !row[8].is_empty()) {
        8
    } else {
        1
    };
    let mut out = budget::fitted_table(
        [
            "AGENT",
            "NAME",
            "PROVIDER",
            "STATE",
            "RUN",
            "PROJECT",
            "DIRECTORY",
            "STOPPED",
            "STILL GOING",
        ],
        rows,
        budget::Fit { flex, paths: &[6] },
        width,
        if others.is_empty() {
            "No open agents"
        } else {
            "No open agents started from here"
        },
    );
    if let Some(more) = budget::more(omitted, ["agent", "agents"], "") {
        out.push('\n');
        out.push_str(&more);
    }
    if let Some((name, root)) = &single {
        let location = format::location(root, None);
        // A project named for its folder is named by the path alone.
        if root
            .file_name()
            .is_some_and(|folder| folder == name.as_str())
        {
            out.push_str(&format!("\n(project at {location})"));
        } else {
            out.push_str(&format!(
                "\n(project {} at {location})",
                format::plain(name)
            ));
        }
    }
    if !others.is_empty() {
        // Those outside the list above are known only by their whole IDs.
        let rows = others
            .iter()
            .map(|lost| {
                [
                    lost.agent.to_string(),
                    lost.name.as_deref().map(format::plain).unwrap_or_default(),
                    format::plain(&lost.why),
                ]
            })
            .collect();
        out.push_str("\n\nOther agents that stopped:\n");
        out.push_str(&budget::fitted_table(
            ["AGENT", "NAME", "STOPPED"],
            rows,
            budget::Fit::flex(2),
            width,
            "",
        ));
    }
    // One agent is named in its hints; several leave the choice.
    let handle = |wanted: &dyn Fn(&Summary) -> bool| {
        let mut chosen = shown.iter().filter(|summary| wanted(summary));
        match (chosen.next(), chosen.next()) {
            (Some(only), None) => Some(handles.name(only.agent.id)),
            (Some(_), Some(_)) => Some("AGENT".to_owned()),
            (None, _) => None,
        }
    };
    use cagents::agent_execution::State;
    let mut steps = Vec::new();
    if omitted > 0 {
        steps.push((format!("{program} agent list --limit 0"), "lists them all"));
    }
    if let Some(agent) = handle(&|_| true) {
        steps.push((
            format!("{program} agent status {agent}"),
            "shows its latest result",
        ));
    }
    if let Some(agent) =
        handle(&|summary| matches!(summary.state, State::Accepted | State::Running))
    {
        steps.push((format!("{program} agent wait {agent}"), "waits for its run"));
    }
    if let Some(agent) = handle(&|summary| summary.state == State::Waiting) {
        steps.push((
            format!("{program} agent requests {agent}"),
            "lists what it asks",
        ));
    }
    if let Some(agent) = handle(&|summary| {
        summary.state == State::Interrupted || stopped_note(summary, stopped).is_some()
    }) {
        steps.push((
            format!("{program} agent send {agent} PROMPT"),
            "goes on with one that stopped",
        ));
    }
    if !others.is_empty() {
        steps.push((
            format!("{program} resume"),
            "lists the other conversations that can be reopened",
        ));
    }
    if !steps.is_empty() {
        out.push('\n');
        out.push_str(&format::hint(&steps));
    }
    out
}

/// How long a list or status may wait to learn why agents stopped.
const STOPPED_TIMEOUT: Duration = Duration::from_secs(2);

/// Said when it couldn't be learned in that time.
const STOPPED_UNKNOWN: &str = "Couldn't check whether anything was cut off";
const GOING_UNKNOWN: &str = "Couldn't check whether any left a command running";

/// Why the agent of `summary` stopped, once its run is over: one still going
/// is taken up by itself.
fn stopped_note<'a>(summary: &Summary, stopped: &'a [AgentLost]) -> Option<&'a str> {
    loss(summary, stopped).map(|lost| lost.why.as_str())
}

/// How the provider of `summary` ended, where that failed its run, as
/// `agent status` says it.
fn exit_note<'a>(
    summary: &Summary,
    stopped: &'a [AgentLost],
    exits: &'a [(AgentId, String)],
) -> Option<&'a str> {
    if summary.state != State::Failed {
        return None;
    }
    loss(summary, stopped)
        .and_then(|lost| lost.exit.as_deref())
        .or_else(|| {
            exits
                .iter()
                .find(|(agent, _)| *agent == summary.agent.id)
                .map(|(_, exit)| exit.as_str())
        })
}

/// How the provider of `status` ended, when it is still the failed `run`
/// listed for the agent and its diagnostic names a provider exit.
fn failed_exit(status: &ObservedStatus, run: RunId) -> Option<String> {
    if status.run.id != run || status.run.state != State::Failed {
        return None;
    }
    status
        .run
        .result
        .diagnostic
        .as_deref()
        .and_then(ProviderExit::said_in)
        .map(|exit| exit.to_string())
}

fn loss<'a>(summary: &Summary, stopped: &'a [AgentLost]) -> Option<&'a AgentLost> {
    stopped
        .iter()
        .find(|lost| lost.agent == summary.agent.id)
        .filter(|_| summary.state.is_terminal())
}

/// What the agent of `summary` left going, which its run's state doesn't say.
fn going_note<'a>(summary: &Summary, going: &'a [(AgentId, String)]) -> Option<&'a str> {
    going
        .iter()
        .find(|(agent, _)| *agent == summary.agent.id)
        .map(|(_, left)| left.as_str())
}

/// The agents that stopped and `summaries`, the caller's own, leaves out. The
/// person may read those another agent or an automation started.
fn other_stopped<'a>(summaries: &[Summary], stopped: &'a [AgentLost]) -> Vec<&'a AgentLost> {
    stopped
        .iter()
        .filter(|lost| {
            summaries
                .iter()
                .all(|summary| summary.agent.id != lost.agent)
        })
        .collect()
}

/// The command that goes on with an agent that stopped: its
/// owner's next message, or reopening its conversation for anyone else, unless
/// it is `open` already and goes on in its pane.
fn go_on(agent: &Agent, own: bool, open: bool, program: &str) -> Option<String> {
    if !own {
        let HostedSession::Chat(session) = agent.session.as_ref().filter(|_| !open)? else {
            return None;
        };
        return Some(format!("{program} resume {}", session.id));
    }
    Some(format!("{program} agent send {} PROMPT", agent.id))
}

/// A status with `line` after its first, before what the run printed.
fn with_second_line(lines: &str, line: &str) -> String {
    match lines.split_once('\n') {
        Some((head, rest)) => format!("{head}\n{line}\n{rest}"),
        None => format!("{lines}\n{line}"),
    }
}

/// Whether the run of `status` was interrupted and a person then took its
/// agent over.
fn taken_over(status: &ObservedStatus) -> bool {
    status.run.state == State::Interrupted
        && status
            .run
            .result
            .diagnostic
            .as_deref()
            .is_some_and(|said| said.starts_with(TAKEN_OVER_AFTER_INTERRUPTION))
}

/// Names the listed agents whose interrupted work a person may have gone on
/// with, so their owner doesn't start it again unawares.
fn taken_over_note(agents: &[String]) -> Option<String> {
    let (them, their) = match agents {
        [] => return None,
        [_] => ("it", "its chat"),
        _ => ("them", "their chats"),
    };
    Some(format!(
        "A person took over {} and may have had {them} carry on with the interrupted work. Check {their} before starting that work again.",
        agents.join(", ")
    ))
}

/// How long an interrupt that was taken may wait for its turn to end, which
/// is when what the agent left running is known, and how often it looks.
const INTERRUPTED_TIMEOUT: Duration = Duration::from_secs(2);
const INTERRUPTED_INTERVAL: Duration = Duration::from_millis(200);

/// Said of a prompt to an agent whose last run was interrupted.
const WENT_ON: &str = "Its last run was cut off, and some of that work may already be done. This prompt goes on from there.";

/// How long naming an accepted run may wait on the agent list.
const HANDLES_TIMEOUT: Duration = Duration::from_millis(500);

/// How output names agents and runs: by the shortest prefix, eight
/// characters or more, that tells apart every agent and run it knows of, as
/// `agent list` shows them. Each is accepted back as a handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Handles(usize);

impl Handles {
    fn among(summaries: &[Summary], also: &[String]) -> Self {
        let listed = summaries
            .iter()
            .flat_map(|summary| [summary.agent.id.to_string(), summary.run.to_string()]);
        let ids: Vec<String> = listed.chain(also.iter().cloned()).collect();
        Self(super::format::abbreviation(ids.iter().map(String::as_str)))
    }

    /// The handles for output about `agent`. One the caller doesn't own, such
    /// as an automation's, is in no list a prefix is looked up in, so only the
    /// whole ID is accepted back.
    fn about(self, agent: AgentId, listed: Option<&[Summary]>) -> Self {
        let known = listed
            .unwrap_or_default()
            .iter()
            .any(|summary| summary.agent.id == agent);
        if known { self } else { Self(usize::MAX) }
    }

    fn name(self, id: impl std::fmt::Display) -> String {
        super::format::prefix(&id.to_string(), self.0).to_owned()
    }

    fn list(self, agents: impl IntoIterator<Item = AgentId>) -> String {
        agents
            .into_iter()
            .map(|agent| self.name(agent))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[cfg(test)]
impl Default for Handles {
    fn default() -> Self {
        Self(super::format::MIN_ABBREVIATION)
    }
}

#[derive(Debug, PartialEq)]
struct Waited {
    /// Each run's last known status.
    statuses: Vec<ObservedStatus>,
    /// The deadline came first.
    timed_out: bool,
    /// Messages for the caller that ended the wait early.
    messages: Vec<cagents::agent_execution::mailbox::Message>,
}

impl Waited {
    /// Why the wait returned, for a caller reading JSON: `runs`, `messages`
    /// or `timeout`. Only `runs` means the runs are ready.
    fn ended_by(&self) -> &'static str {
        if !self.messages.is_empty() {
            "messages"
        } else if self.timed_out {
            "timeout"
        } else {
            "runs"
        }
    }
}

#[derive(Clone, Copy)]
enum WaitTarget {
    Run(RunId),
    Agent { agent: AgentId, run: RunId },
}

impl WaitTarget {
    fn run(self) -> RunId {
        match self {
            Self::Run(run) | Self::Agent { run, .. } => run,
        }
    }
}

/// Whether `status`, the latest sample of `target`, ends its wait. Codex working
/// on a goal is idle for a moment between two turns, so a Codex agent whose run
/// succeeded has to be idle in two samples in a row. `idle` says whether the
/// sample before was.
fn wait_settled(target: WaitTarget, status: &ObservedStatus, idle: &mut bool) -> bool {
    if !status.state.wait_ready() {
        *idle = false;
        return false;
    }
    let may_go_on = matches!(target, WaitTarget::Agent { .. })
        && status.agent.spec.provider == cagents::agent::Provider::Codex
        && !status.agent.closed
        && status.state == State::Succeeded;
    std::mem::replace(idle, true) || !may_go_on
}

/// The caller's agents a wait on all of them is for: those working, queued or
/// asking for input.
fn unfinished(summaries: &[Summary]) -> Vec<WaitTarget> {
    summaries
        .iter()
        .filter(|summary| !summary.state.is_terminal())
        .map(|summary| WaitTarget::Agent {
            agent: summary.agent.id,
            run: summary.run,
        })
        .collect()
}
/// Reuse one owned-agent listing for all live observations in a wait pass.
/// The run record is read separately and can stay cached once it finishes.
fn observe_wait_turn(
    client: &mut ControlClient,
    authority: &Authority,
    target: WaitTarget,
    status: &mut ObservedStatus,
    summary_cache: &mut Option<Vec<Summary>>,
    deadline: Instant,
) -> Result<(), ControlError> {
    let WaitTarget::Agent { agent, .. } = target else {
        return Ok(());
    };
    // A running or waiting run already tracks its own provider turn. An
    // accepted prompt can have another turn ahead of it.
    if status.agent.closed
        || matches!(
            status.run.state,
            State::Running | State::Waiting | State::Interrupted
        )
    {
        return Ok(());
    }
    if summary_cache.is_none() {
        if Instant::now() >= deadline {
            return Err(cagents::terminal::ipc::FrameError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "agent wait deadline elapsed",
            ))
            .into());
        }
        let reply = patiently(client, Some(deadline), |client| {
            client.agent_before(
                authority.clone(),
                Operation::List,
                Some(super::patience::poll_deadline(deadline)),
            )
        })?;
        let Reply::Listed(summaries) = reply else {
            return Err(ControlError::UnexpectedResponse {
                expected: "the owned-agent list",
                actual: "another agent reply",
            });
        };
        *summary_cache = Some(summaries);
    }
    status.observe_turn(
        summary_cache
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|summary| summary.agent.id == agent),
    );
    Ok(())
}

fn read_wait_run(
    client: &mut ControlClient,
    authority: &Authority,
    target: WaitTarget,
    deadline: Instant,
) -> Result<Reply, ControlError> {
    patiently(client, Some(deadline), |client| {
        client.agent_before(
            authority.clone(),
            Operation::Run(target.run()),
            Some(super::patience::poll_deadline(deadline)),
        )
    })
}

/// Read new messages with the caller's capability and acknowledge their receipt.
pub(super) fn read_wait_mail(
    client: &mut ControlClient,
    authority: &Authority,
    deadline: Instant,
) -> Result<Vec<cagents::agent_execution::mailbox::Message>, ControlError> {
    let inbox = Operation::Inbox(cagents::agent_execution::mailbox::Inbox {
        all: false,
        replies_to: None,
    });
    let read = patiently(client, Some(deadline), |client| {
        client.agent_before(
            authority.clone(),
            inbox.clone(),
            Some(super::patience::poll_deadline(deadline)),
        )
    })?;
    match read {
        Reply::Inbox(messages) => Ok(messages),
        _ => Ok(Vec::new()),
    }
}

fn wait_error(error: ControlError, statuses: &[ObservedStatus]) -> AppError {
    let mut app = protocol_error(error);
    if app.kind == "connection" && !statuses.is_empty() {
        let summary = match statuses {
            [only] => format!("last known state: {}", state_label(only.state)),
            many => format!(
                "last known states: {}",
                many.iter()
                    .map(|status| state_label(status.state))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        app.message.push_str(&format!(" ({summary})"));
    }
    app
}

trait WaitAgents {
    fn wait_agents(
        &mut self,
        authority: Authority,
        targets: &[WaitTarget],
        any: bool,
        messages: bool,
        timeout: Duration,
    ) -> Result<Waited, AppError>;
}

impl WaitAgents for ControlClient {
    /// Polls the targets until all of them, or with `any` the first, settle or ask
    /// for input, or `timeout` passes. With `messages`, a message left for the
    /// caller also ends the wait, and is read: a session waiting here is in the
    /// middle of a step, so no message would otherwise reach it until the wait
    /// is over. The wait goes on with the daemon that takes over when this one
    /// is replaced.
    fn wait_agents(
        &mut self,
        authority: Authority,
        targets: &[WaitTarget],
        any: bool,
        mut messages: bool,
        timeout: Duration,
    ) -> Result<Waited, AppError> {
        let deadline = Instant::now() + timeout;
        let mut statuses = Vec::with_capacity(targets.len());
        let waited = |statuses, timed_out, messages| {
            Ok(Waited {
                statuses,
                timed_out,
                messages,
            })
        };
        let mut idle = vec![false; targets.len()];
        let mut settled = vec![false; targets.len()];
        let mut initial_summaries = None;
        for (index, &target) in targets.iter().enumerate() {
            let mut status = match read_wait_run(self, &authority, target, deadline) {
                Ok(reply) => status_reply(reply)?,
                Err(error) if is_timeout_error(&error) => {
                    return waited(statuses, true, Vec::new());
                }
                Err(error) => return Err(wait_error(error, &statuses)),
            };
            match observe_wait_turn(
                self,
                &authority,
                target,
                &mut status,
                &mut initial_summaries,
                deadline,
            ) {
                Ok(()) => {}
                Err(error) if is_timeout_error(&error) => {
                    // Activity could not be confirmed, so this target is unresolved.
                    return waited(statuses, true, Vec::new());
                }
                Err(error) => return Err(wait_error(error, &statuses)),
            }
            settled[index] = wait_settled(target, &status, &mut idle[index]);
            statuses.push(status);
            if any && settled[index] {
                return waited(statuses, false, Vec::new());
            }
        }
        loop {
            let done = if any {
                settled.contains(&true)
            } else {
                !settled.contains(&false)
            };
            if done {
                return waited(statuses, false, Vec::new());
            }
            // At the deadline one idle sample has to do.
            let timed_out = |idle: &[bool]| {
                if any {
                    !idle.contains(&true)
                } else {
                    idle.contains(&false)
                }
            };
            if Instant::now() >= deadline {
                return waited(statuses, timed_out(&idle), Vec::new());
            }
            if messages {
                match read_wait_mail(self, &authority, deadline) {
                    Ok(new) if !new.is_empty() => {
                        return waited(statuses, false, new);
                    }
                    Ok(_) => {}
                    Err(error) if is_timeout_error(&error) => {
                        return waited(statuses, true, Vec::new());
                    }
                    Err(error) if error.is_daemon_changing() && Instant::now() >= deadline => {
                        return Err(wait_error(error, &statuses));
                    }
                    // Messages are a courtesy here; the runs are the wait.
                    Err(error) => {
                        tracing::debug!(%error, "cannot read messages while waiting");
                        messages = false;
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return waited(statuses, timed_out(&idle), Vec::new());
            }
            // A settled run needs only an activity sample, which comes from
            // a listing of all of this caller's agents.
            let interval =
                if !messages && statuses.iter().all(|status| status.run.state.is_terminal()) {
                    Duration::from_millis(500)
                } else {
                    Duration::from_millis(200)
                };
            thread::sleep(interval.min(remaining));
            if Instant::now() >= deadline {
                return waited(statuses, timed_out(&idle), Vec::new());
            }
            let mut summaries = None;
            for (index, (&target, status)) in targets.iter().zip(statuses.iter_mut()).enumerate() {
                if Instant::now() >= deadline {
                    return waited(statuses, timed_out(&idle), Vec::new());
                }
                let mut next = None;
                if !status.run.state.is_terminal() {
                    match read_wait_run(self, &authority, target, deadline) {
                        Ok(reply) => next = Some(status_reply(reply)?),
                        Err(error) if is_timeout_error(&error) => {
                            return waited(statuses, true, Vec::new());
                        }
                        Err(error) => return Err(wait_error(error, &statuses)),
                    }
                }
                let sampled = next.as_mut().unwrap_or(&mut *status);
                match observe_wait_turn(self, &authority, target, sampled, &mut summaries, deadline)
                {
                    Ok(()) => {}
                    Err(error) if is_timeout_error(&error) => {
                        // A terminal record alone cannot settle an agent wait.
                        // Keep the previous sample until its live read succeeds.
                        return waited(statuses, true, Vec::new());
                    }
                    Err(error) => return Err(wait_error(error, &statuses)),
                }
                if let Some(next) = next {
                    *status = next;
                }
                settled[index] = wait_settled(target, status, &mut idle[index]);
                if any && settled[index] {
                    break;
                }
            }
        }
    }
}

/// Where an agent the caller starts goes, and why, when that is not beside
/// the caller. An explicit channel or checkout wins. Otherwise the agent joins the
/// caller's exact view or, where that is missing or ambiguous, the channel the
/// caller's lineage last belonged to. Only an agent for another project, or a
/// caller whose lineage never belonged to a channel, gets a new channel.
///
/// A caller moved to another project's channel keeps working in its own, and
/// an agent for that project still joins it there when the daemon
/// `places_across_projects`; an older one would refuse the placement.
fn spawn_placement(
    explicit: Option<cagents::agent_execution::Placement>,
    caller: Option<&cagents::agent_execution::directory::Entry>,
    repository: &std::path::Path,
    places_across_projects: bool,
) -> (
    Option<cagents::agent_execution::Placement>,
    Option<&'static str>,
) {
    use cagents::agent_execution::Placement;
    const ELSEWHERE: &str = "The caller's view belongs to another project; the agent was placed in a new channel for the target project.";
    if let Some(placement) = explicit {
        return (Some(placement), None);
    }
    let Some(caller) = caller else {
        return (None, None);
    };
    let (placement, owner) = match (&caller.view_scope, &caller.lineage_channel) {
        (Some(scope), _) => (
            scope.clone(),
            match scope {
                Placement::Channel(_) => caller.channel_repository.as_deref(),
                Placement::Worktree { repository, .. } => Some(repository.as_path()),
            },
        ),
        (None, Some(home)) => (Placement::Channel(home.id), Some(home.repository.as_path())),
        (None, None) => {
            return (
                None,
                Some("The caller belongs to no channel; the agent was placed in a new channel."),
            );
        }
    };
    let beside_moved_caller = places_across_projects
        && matches!(placement, Placement::Channel(_))
        && caller.project.as_deref() == Some(repository);
    if owner == Some(repository) || beside_moved_caller {
        (Some(placement), None)
    } else {
        (None, Some(ELSEWHERE))
    }
}

fn placed_in(
    session: &mut Session,
    output: &CommandOutput,
    caller_view: Option<&cagents::agent_execution::Placement>,
) -> Option<PlacedIn> {
    let placement: cagents::agent_execution::Placement =
        serde_json::from_value(output.data["agent"]["placement"].clone()).ok()?;
    if caller_view == Some(&placement) {
        return None;
    }
    let cagents::agent_execution::Placement::Channel(channel) = placement else {
        return None;
    };
    // Naming it is a courtesy; the agent is accepted either way.
    let title = session
        .client()
        .ok()
        .and_then(|client| client.read_workspace_model().ok())
        .and_then(|model| {
            model.channel(channel).map(|channel| {
                if channel.title.is_empty() {
                    "New channel".to_owned()
                } else {
                    channel.title.clone()
                }
            })
        });
    Some(PlacedIn { channel, title })
}

/// Names the channel `placed` went to on the line after the receipt, which
/// is where a reader of the step looks for where the agent went.
fn with_placed_in(mut output: CommandOutput, placed: Option<PlacedIn>) -> CommandOutput {
    let Some(placed) = placed else {
        return output;
    };
    let line = match &placed.title {
        Some(title) => format!(
            "{PLACED_IN}{} ({})",
            serde_json::Value::from(title.as_str()),
            placed.channel
        ),
        None => format!("{PLACED_IN}{}", placed.channel),
    };
    output.human = match output.human.split_once('\n') {
        Some((head, tail)) => format!("{head}\n{line}\n{tail}"),
        None => format!("{}\n{line}", output.human),
    };
    output.data["placed_in"] = json!(placed);
    output
}

/// Names the permission mode cagents asked a new agent's provider for, on
/// the line after the receipt, so that a caller sees a mode that will stop it
/// for approval before it does. The provider may start it stricter, as Claude
/// Code does in `default` when `auto` isn't available to it.
fn with_requested_settings(mut output: CommandOutput) -> CommandOutput {
    let spec = &output.data["agent"]["spec"];
    let Ok(provider) = serde_json::from_value::<cagents::agent::Provider>(spec["provider"].clone())
    else {
        return output;
    };
    let line = match spec["permission_mode"].as_str() {
        Some(mode) if cagents::agent_execution::permission::asks(provider, mode) == Some(true) => {
            format!("Permissions requested: {mode}, which asks for approval beyond it")
        }
        Some(mode) => format!("Permissions requested: {mode}"),
        None => format!(
            "Permissions requested: none, so {}'s configured default",
            provider.label()
        ),
    };
    let line = match spec["model"].as_str() {
        Some(model) => format!("Model requested: {model}\n{line}"),
        None => line,
    };
    output.human = match output.human.split_once('\n') {
        Some((head, tail)) => format!("{head}\n{line}\n{tail}"),
        None => format!("{}\n{line}", output.human),
    };
    output
}

/// Whether the spawned agent's record is one cagents can send pull-request
/// problems back to: a chat agent started directly by the person.
fn problems_can_go_back_to_agent(output: &CommandOutput) -> bool {
    use cagents::agent_execution::Origin;
    let agent = &output.data["agent"];
    let is_theirs = serde_json::from_value::<Origin>(agent["origin"].clone())
        .is_ok_and(|origin| origin == Origin::User);
    let surface = serde_json::from_value::<Surface>(agent["spec"]["surface"].clone());
    is_theirs && matches!(surface, Ok(Surface::Chat))
}

/// Whether `remotes` includes one that can host GitHub pull requests. Local
/// paths and other public forges are ruled out without touching the network.
fn has_pull_request_remote(remotes: &[cagents::repository::RemoteRecord]) -> bool {
    const OTHER_FORGES: [&str; 5] = [
        "gitlab.com",
        "altssh.gitlab.com",
        "bitbucket.org",
        "altssh.bitbucket.org",
        "codeberg.org",
    ];
    remotes
        .iter()
        .flat_map(|remote| {
            [remote.fetch_url.as_deref(), remote.push_url.as_deref()]
                .into_iter()
                .flatten()
        })
        .filter_map(cagents::github::remote_repository_key)
        .any(|key| !OTHER_FORGES.contains(&key.host.as_str()))
}

/// Whether `project` is a Git repository with a remote that can host GitHub
/// pull requests. Plain folders and local-only repositories have no pull
/// requests for cagents to send problems back from.
fn project_may_have_pull_requests(project: &Path) -> bool {
    let Some(common) = cagents::project_location::find_common_directory(project) else {
        return false;
    };
    let Ok(remotes) = cagents::repository::RepositoryService::system("git")
        .remotes(&common, &cagents::process::CancellationToken::new())
    else {
        return false;
    };
    has_pull_request_remote(&remotes)
}

/// Says, to the person who handed a new chat agent its task, that problems with
/// its pull request go back to it, where that is `on`.
fn with_problems_sent_back(mut output: CommandOutput, on: bool) -> CommandOutput {
    if !on || !problems_can_go_back_to_agent(&output) {
        return output;
    }
    const LINE: &str =
        "If its pull request conflicts or a check fails, the agent is told and carries on.";
    output.human = match output.human.split_once('\n') {
        Some((head, tail)) => format!("{head}\n{LINE}\n{tail}"),
        None => format!("{}\n{LINE}", output.human),
    };
    output
}

/// Applies [`with_problems_sent_back`] only when the setting is on and the
/// agent's target project is a Git repository with a pull-request remote.
fn with_problems_sent_back_for_workspace(output: CommandOutput, setting_on: bool) -> CommandOutput {
    let on = setting_on
        && problems_can_go_back_to_agent(&output)
        && output.data["agent"]["spec"]["target"]["repository"]
            .as_str()
            .map(Path::new)
            .is_some_and(project_may_have_pull_requests);
    with_problems_sent_back(output, on)
}

fn with_warnings(mut output: CommandOutput, warnings: &[String]) -> CommandOutput {
    if warnings.is_empty() {
        return output;
    }
    // Keep the receipt first and the warnings outside the agent's result.
    let lines = warnings
        .iter()
        .map(|warning| format!("Warning: {warning}"))
        .collect::<Vec<_>>()
        .join("\n");
    output.human = match output.human.split_once('\n') {
        Some((head, tail)) => format!("{head}\n{lines}\n{tail}"),
        None => format!("{}\n{lines}", output.human),
    };
    output.data["warnings"] = json!(warnings);
    output
}

/// What a handle names among the caller's agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handle {
    Agent(AgentId),
    Run(RunId),
}

/// Whether `handle` starts the ID of any of the caller's agents or their latest
/// runs. One that starts several must be typed further, not looked up elsewhere.
fn begins_one(summaries: &[Summary], handle: &str) -> bool {
    let wanted = handle.trim().to_ascii_lowercase();
    summaries.iter().any(|summary| {
        summary.agent.id.to_string().starts_with(&wanted)
            || summary.run.to_string().starts_with(&wanted)
    })
}

/// Resolves a typed handle against the caller's agents and their latest
/// runs: an exact name, a whole ID, or a prefix that names exactly one of
/// them. `None` for
/// a whole ID that names none of them, which the caller may still know as an
/// older run or a closed agent.
fn resolve(summaries: &[Summary], handle: &str) -> Result<Option<Handle>, AppError> {
    let wanted = handle.trim().to_ascii_lowercase();
    if wanted.is_empty() {
        return Err(AppError::new("handle", "An agent or run handle is empty"));
    }
    if let Some(summary) = summaries
        .iter()
        .find(|summary| summary.agent.name.as_deref() == Some(&wanted))
    {
        return Ok(Some(Handle::Agent(summary.agent.id)));
    }
    let prefix = id_prefix(&wanted);
    let mut matches: Vec<(Handle, String)> = Vec::new();
    for summary in summaries {
        for (candidate, text) in [
            (
                Handle::Agent(summary.agent.id),
                summary.agent.id.to_string(),
            ),
            (Handle::Run(summary.run), summary.run.to_string()),
        ] {
            if text == wanted {
                return Ok(Some(candidate));
            }
            if prefix
                .as_deref()
                .is_some_and(|prefix| text.starts_with(prefix))
                && !matches.iter().any(|(known, _)| *known == candidate)
            {
                matches.push((candidate, text));
            }
        }
    }
    match matches.as_slice() {
        [(handle, _)] => Ok(Some(*handle)),
        [] => match uuid::Uuid::parse_str(&wanted) {
            Ok(_) => Ok(None),
            Err(_) => Err(AppError::new(
                "handle",
                format!(
                    "No open agent or run of yours goes by {handle}; `{} agent list` lists them",
                    super::format::program()
                ),
            )),
        },
        candidates => Err(AppError::new(
            "handle",
            format!(
                "{handle} matches {}; type more of the ID",
                candidates
                    .iter()
                    .map(|(handle, text)| match handle {
                        Handle::Agent(_) => format!("agent {}", &text[..12]),
                        Handle::Run(_) => format!("run {}", &text[..12]),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
}

/// What the commands that act on any session's agent take: an agent, or a
/// conversation no agent record is of, such as one the person started.
#[derive(Debug, Clone, PartialEq)]
enum Named {
    Agent(AgentId),
    Chat(Box<Member>),
}

impl Named {
    /// The ID the daemon takes, which for a chat is its session's.
    fn id(&self) -> AgentId {
        match self {
            Self::Agent(agent) => *agent,
            Self::Chat(member) => AgentId::from_uuid(member.session.id.as_uuid()),
        }
    }
}

/// That `handle` names the chat of `member`, which no agent record is of.
fn not_an_agent(handle: &str, member: &Member) -> AppError {
    AppError::new(
        "handle",
        format!(
            "{handle} is a chat, not an agent; `{} send {} MESSAGE` messages it",
            super::format::program(),
            member.session.id
        ),
    )
}

/// The one of `members` whose session or lineage ID starts with `handle`. Not
/// one whose agent or run does: a listing names an agent's latest run, and a
/// wait on a run is for that run.
fn of_session<'a>(members: &'a [Member], handle: &str) -> Result<Option<&'a Member>, AppError> {
    let wanted = handle.trim().to_ascii_lowercase();
    if wanted.len() < ELSEWHERE_PREFIX {
        return Ok(None);
    }
    let found: Vec<_> = members
        .iter()
        .filter(|member| {
            let session = &member.session;
            session.relation != Relation::Myself
                && (session.delegation.is_some() || session.surface == directory::Surface::Chat)
                && [session.id, session.lineage.0]
                    .iter()
                    .any(|id| id.to_string().starts_with(&wanted))
        })
        .collect();
    match found.as_slice() {
        [] => Ok(None),
        [only] => Ok(Some(only)),
        several => Err(ambiguous(handle, several.len())),
    }
}

fn ambiguous(handle: &str, sessions: usize) -> AppError {
    AppError::new(
        "handle",
        format!("{handle} matches {sessions} sessions; type more of the ID"),
    )
}

/// How much of an ID names a session the caller didn't start.
const ELSEWHERE_PREFIX: usize = 4;

/// What `handle` names among `members`, the listed sessions, whoever started
/// them: by the session, its lineage, its agent or that agent's run, as a
/// whole ID or as the start of only one session's. A terminal without an
/// agent is `cagents terminal`'s. Whether the caller may act on it is the
/// daemon's to say.
fn named_elsewhere(members: Vec<Member>, handle: &str) -> Result<Option<Named>, AppError> {
    let wanted = handle.trim().to_ascii_lowercase();
    if wanted.len() < ELSEWHERE_PREFIX {
        return Ok(None);
    }
    let mut found: Vec<Member> = members
        .into_iter()
        .filter(|member| {
            let session = &member.session;
            let delegation = session.delegation.as_ref();
            session.relation != Relation::Myself
                && (delegation.is_some() || session.surface == directory::Surface::Chat)
                && [
                    Some(session.id.to_string()),
                    Some(session.lineage.0.to_string()),
                    delegation.map(|delegation| delegation.agent.to_string()),
                    delegation
                        .and_then(|delegation| delegation.run)
                        .map(|run| run.to_string()),
                ]
                .into_iter()
                .flatten()
                .any(|id| id.starts_with(&wanted))
        })
        .collect();
    if found.len() > 1 {
        return Err(ambiguous(handle, found.len()));
    }
    Ok(found.pop().map(|member| {
        let agent = member.session.delegation.as_ref();
        match agent.map(|delegation| delegation.agent) {
            Some(agent) => Named::Agent(agent),
            None => Named::Chat(Box::new(member)),
        }
    }))
}

/// The caller's authority and, once a command first needs the daemon, a
/// connection to it and the caller's agents.
struct Session {
    context: ServiceRequestContext,
    connection: Option<ControlClient>,
    summaries: Option<Vec<Summary>>,
}

impl Session {
    fn new(context: &ServiceRequestContext) -> Self {
        Self {
            context: context.clone(),
            connection: None,
            summaries: None,
        }
    }

    /// Selects an endpoint on first use under the original caller's policy.
    fn client(&mut self) -> Result<&mut ControlClient, AppError> {
        if self.connection.is_none() {
            self.connection = Some(self.context.connect()?);
        }
        Ok(self.connection.as_mut().expect("connected above"))
    }

    fn call(&mut self, operation: Operation) -> Result<Reply, AppError> {
        let authority = self.context.authority.clone();
        let reply = self.client()?.agent(authority, operation);
        if reply
            .as_ref()
            .is_err_and(|error| !matches!(error, ControlError::Remote { .. }))
        {
            // A refusal answered this request. After any other failure the
            // answer may still come, and must not be taken for that of this
            // session's next request, such as a prompt.
            self.connection = None;
        }
        reply.map_err(protocol_error)
    }

    /// Changes `agent`'s settings, refused by a daemon too old to take them
    /// as one to restart.
    fn settings(
        &mut self,
        agent: AgentId,
        settings: cagents::agent_execution::Settings,
    ) -> Result<cagents::agent_execution::AppliedSettings, AppError> {
        settings
            .validate()
            .map_err(|error| AppError::new("invalid_request", error))?;
        let authority = self.context.authority.clone();
        self.client()?
            .agent_settings(authority, agent, settings)
            .map_err(protocol_error)?
            .ok_or_else(|| {
                AppError::new(
                    "daemon_incompatible",
                    older_service("The running cagents background service is older than this command and can't change an agent's model, effort or fast mode."),
                )
            })
    }

    /// Interrupts `agent`: what still waits for an answer, and what became of
    /// its queue, which an older daemon doesn't say.
    fn interrupt(
        &mut self,
        agent: AgentId,
        including_subagents: bool,
    ) -> Result<
        (
            Vec<cagents::chat::Request>,
            Option<cagents::agent_execution::Interrupted>,
        ),
        AppError,
    > {
        let authority = self.context.authority.clone();
        let interrupted = self
            .client()?
            .interrupt_agent(authority, agent, including_subagents)
            .map_err(protocol_error)?;
        if interrupted.is_none() {
            let requests = requests_reply(self.call(Operation::Control {
                agent,
                command: Control::Interrupt {
                    including_subagents,
                },
            })?)?;
            return Ok((requests, None));
        }
        // The interrupt is done, so failing to read what is left to answer,
        // as of a provider that is gone, is no failure of it.
        let requests = self
            .call(Operation::Requests(agent))
            .and_then(requests_reply)
            .unwrap_or_default();
        Ok((requests, interrupted))
    }

    /// Waits for the targets. An agent's wait also ends when a message arrives
    /// for it. The user's shell has `cagents inbox` and is never busy.
    fn wait(
        &mut self,
        targets: &[WaitTarget],
        any: bool,
        timeout: f64,
    ) -> Result<Waited, AppError> {
        let authority = self.context.authority.clone();
        let messages = self.context.hosted_agent();
        self.client()?.wait_agents(
            authority,
            targets,
            any,
            messages,
            Duration::from_secs_f64(timeout),
        )
    }

    /// The models `provider` or `account` last offered, or `None` from a
    /// daemon that predates the question.
    fn model_catalog(
        &mut self,
        provider: Option<cagents::agent::Provider>,
        account: Option<cagents::account::AccountId>,
    ) -> Result<Option<cagents::model_catalog::Report>, AppError> {
        let authority = self.context.authority.clone();
        let report =
            super::models::fetch_report(self.client()?, authority, provider, account, false);
        if report.is_err() {
            // A late reply must not answer this session's next request.
            self.connection = None;
        }
        report
    }

    /// Why agents the caller may read stopped, where the daemon knows, or
    /// `None` if it couldn't say. One that predates the question knows of
    /// none, rather than have every listing say so until it is updated. A run
    /// that succeeded says nothing of the command its agent had left running,
    /// which ended with the daemon or the computer. Read only briefly.
    fn stopped(&mut self) -> Option<Vec<AgentLost>> {
        let authority = self.context.authority.clone();
        let deadline = Instant::now() + STOPPED_TIMEOUT;
        match self.client().ok()?.agents_lost(authority, deadline) {
            Ok(lost) => Some(lost.unwrap_or_default()),
            Err(_) => {
                // A late reply must not answer this session's next request.
                self.connection = None;
                None
            }
        }
    }

    fn summaries(&mut self) -> Result<&[Summary], AppError> {
        if self.summaries.is_none() {
            let Reply::Listed(summaries) = self.call(Operation::List)? else {
                return Err(AppError::new("agent.list", "Unexpected list response"));
            };
            self.summaries = Some(summaries);
        }
        Ok(self.summaries.as_deref().unwrap_or_default())
    }

    /// How many agent slots are currently held across the daemon, and how many
    /// of those are unacknowledged interrupted runs. `None` on older daemons
    /// or when the read fails.
    fn slot_occupancy(&mut self) -> Option<cagents::agent_execution::concurrency::SlotOccupancy> {
        let authority = self.context.authority.clone();
        match self.client().ok()?.agent_slots(authority) {
            Ok(occupancy) => occupancy,
            Err(_) => {
                self.connection = None;
                None
            }
        }
    }

    /// How to name agents and runs, among the caller's open ones and `also`.
    /// The list is read only for human text, and only briefly: without it,
    /// as when the daemon is slow or refuses it, `also` alone decides.
    fn handles(&mut self, also: &[String]) -> Handles {
        if self.summaries.is_none() && super::human_output() {
            let authority = self.context.authority.clone();
            let deadline = Instant::now() + HANDLES_TIMEOUT;
            let listed = self
                .client()
                .ok()
                .map(|client| client.agent_before(authority, Operation::List, Some(deadline)));
            match listed {
                Some(Ok(Reply::Listed(summaries))) => self.summaries = Some(summaries),
                // A late reply must not answer this session's next request.
                Some(Err(_)) => self.connection = None,
                _ => {}
            }
        }
        Handles::among(self.summaries.as_deref().unwrap_or_default(), also)
    }

    /// [`Self::handles`] for output about one agent and its `run`.
    fn handles_about(&mut self, agent: AgentId, run: Option<RunId>) -> Handles {
        let also: Vec<_> = std::iter::once(agent.to_string())
            .chain(run.map(|run| run.to_string()))
            .collect();
        self.handles(&also).about(agent, self.summaries.as_deref())
    }

    /// An agent handle, or the agent of a run handle. A whole ID outside the
    /// caller's open agents is taken as an agent, for the daemon to judge.
    fn agent(&mut self, handle: &str) -> Result<AgentId, AppError> {
        match resolve(self.summaries()?, handle)? {
            None => handle
                .trim()
                .parse()
                .map_err(|e| AppError::new("handle", format!("{handle}: {e}"))),
            Some(Handle::Agent(agent)) => Ok(agent),
            Some(Handle::Run(run)) => self
                .summaries()?
                .iter()
                .find(|summary| summary.run == run)
                .map(|summary| summary.agent.id)
                .ok_or_else(|| {
                    AppError::new("handle", format!("{handle} is not one of your agents"))
                }),
        }
    }

    /// An agent as [`Self::agent`] names it, or any other session's agent or
    /// chat by its ID, for the commands that may act on those too. Without a
    /// listing, only the caller's own agents have handles.
    fn any_agent(&mut self, handle: &str) -> Result<Named, AppError> {
        self.any_agent_among(handle, &mut None)
    }

    /// [`Self::any_agent`], keeping in `members` the sessions it had to list.
    fn any_agent_among(
        &mut self,
        handle: &str,
        members: &mut Option<Vec<Member>>,
    ) -> Result<Named, AppError> {
        let own = resolve(self.summaries()?, handle);
        if let Ok(Some(_)) = own {
            return self.agent(handle).map(Named::Agent);
        }
        if !begins_one(self.summaries()?, handle) {
            if members.is_none() {
                *members = Some(self.listed());
            }
            if let Some(named) = named_elsewhere(members.clone().unwrap_or_default(), handle)? {
                return Ok(named);
            }
        }
        self.agent(handle).map(Named::Agent)
    }

    /// An agent to prompt or to set, by anything [`Self::any_agent`] takes,
    /// keeping in `members` the sessions it had to list. A chat no agent
    /// record is of takes messages instead.
    fn prompted_agent(
        &mut self,
        handle: &str,
        members: &mut Option<Vec<Member>>,
    ) -> Result<AgentId, AppError> {
        match self.any_agent_among(handle, members)? {
            Named::Agent(agent) => Ok(agent),
            Named::Chat(member) => Err(not_an_agent(handle, &member)),
        }
    }

    /// Closes a conversation no agent record is of, as its pane's Close does.
    fn close_chat(&mut self, chat: TerminalId) -> Result<(), AppError> {
        let authority = self
            .context
            .scoped()
            .then(|| self.context.authority.clone());
        let client = self.client()?;
        if let Some(authority) = authority {
            client.authenticate(authority).map_err(protocol_error)?;
        }
        let session = client
            .list_chats()
            .map_err(protocol_error)?
            .into_iter()
            .find(|session| session.id == chat)
            .ok_or_else(|| AppError::new("agent.close", "That chat is closed already"))?;
        client.close_chat(session).map_err(protocol_error)
    }

    /// The interrupted run of `agent` that `given`, a run ID or the start of
    /// one, names. A whole ID is the daemon's to judge: it may name a run
    /// acknowledged already, whose submission is being retried.
    fn interrupted_run(&mut self, agent: AgentId, given: &str) -> Result<RunId, AppError> {
        if let Ok(run) = given.parse() {
            return Ok(run);
        }
        self.summaries()?
            .iter()
            .filter(|summary| summary.agent.id == agent)
            .filter(|summary| summary.state == cagents::agent_execution::State::Interrupted)
            .map(|summary| summary.run)
            .find(|run| run.to_string().starts_with(given))
            .ok_or_else(|| {
                AppError::new(
                    "handle",
                    format!(
                        "This agent has no interrupted run to acknowledge that starts with {given}; `{} agent list` shows where it stands. To retry with an --idempotency-key, give the whole run ID",
                        super::format::program()
                    ),
                )
            })
    }

    /// Pin the agent's standing run at resolution while continuing to observe
    /// its live activity. A whole ID outside the list names an older run.
    /// Keeps in `members` the sessions it had to list.
    fn wait_target(
        &mut self,
        handle: &str,
        members: &mut Option<Vec<Member>>,
    ) -> Result<WaitTarget, AppError> {
        let own = resolve(self.summaries()?, handle);
        if !matches!(own, Ok(Some(_))) && !begins_one(self.summaries()?, handle) {
            if members.is_none() {
                *members = Some(self.listed());
            }
            if let Some(member) = of_session(members.as_deref().unwrap_or_default(), handle)? {
                let Some(delegation) = &member.session.delegation else {
                    return Err(not_an_agent(handle, member));
                };
                let summary = self
                    .summaries()?
                    .iter()
                    .find(|summary| summary.agent.id == delegation.agent);
                match (summary, delegation.run) {
                    (Some(summary), _) => {
                        return Ok(WaitTarget::Agent {
                            agent: delegation.agent,
                            run: summary.run,
                        });
                    }
                    (None, Some(run)) => return Ok(WaitTarget::Run(run)),
                    (None, None) => {}
                }
            }
        }
        match own? {
            None => handle
                .trim()
                .parse()
                .map(WaitTarget::Run)
                .map_err(|e| AppError::new("handle", format!("{handle}: {e}"))),
            Some(Handle::Run(run)) => Ok(WaitTarget::Run(run)),
            Some(Handle::Agent(agent)) => self
                .summaries()?
                .iter()
                .find(|summary| summary.agent.id == agent)
                .map(|summary| WaitTarget::Agent {
                    agent,
                    run: summary.run,
                })
                .ok_or_else(|| {
                    AppError::new("handle", format!("{handle} is not one of your agents"))
                }),
        }
    }

    /// The sessions of these agents as a listing reports them, with each
    /// one's usage limit and account. A listing is context for a status, so
    /// one that fails leaves the status as it was rather than failing it.
    fn members(&mut self, agents: &[AgentId]) -> Vec<Member> {
        self.listed()
            .into_iter()
            .filter(|member| {
                let id = member.session.delegation.as_ref().map_or_else(
                    || AgentId::from_uuid(member.session.id.as_uuid()),
                    |delegation| delegation.agent,
                );
                agents.contains(&id)
            })
            .collect()
    }

    /// [`Self::members`] over the connection there is, each read answered by
    /// `deadline`. A read that fails ends that connection, and without one
    /// this reads nothing rather than start a service for it.
    fn members_before(&mut self, agents: &[AgentId], deadline: Option<Instant>) -> Vec<Member> {
        let authority = self.context.authority.clone();
        let Some(client) = self.connection.as_mut() else {
            return Vec::new();
        };
        let listed =
            client.agent_before(authority.clone(), Operation::Sessions(Scope::All), deadline);
        let mut listing = match listed {
            Ok(Reply::Sessions(listing)) => listing,
            Ok(_) => return Vec::new(),
            Err(error) => {
                tracing::debug!(%error, "cannot read what each agent is doing");
                // Its reply may still come, and is no answer to what is asked next.
                self.connection = None;
                return Vec::new();
            }
        };
        match client.agent_standings_before(authority, deadline) {
            Ok(standings) => super::sessions::tell_standings(
                &mut listing.caller,
                &mut listing.sessions,
                &standings,
            ),
            Err(error) => {
                tracing::debug!(%error, "cannot read what each agent is doing");
                // Its reply may still come, and is no answer to what is asked next.
                self.connection = None;
            }
        }
        listing
            .caller
            .into_iter()
            .chain(listing.sessions)
            .filter(|member| {
                let id = member.session.delegation.as_ref().map_or_else(
                    || AgentId::from_uuid(member.session.id.as_uuid()),
                    |delegation| delegation.agent,
                );
                agents.contains(&id)
            })
            .collect()
    }

    /// Every session the daemon lists, the caller's own first; none if it
    /// can't say.
    fn listed(&mut self) -> Vec<Member> {
        self.listing().unwrap_or_default()
    }

    /// Every session the daemon lists, the caller's own first.
    fn listing(&mut self) -> Result<Vec<Member>, AppError> {
        let Reply::Sessions(mut listing) = self.call(Operation::Sessions(Scope::All))? else {
            return Err(AppError::new("sessions", "Unexpected sessions response"));
        };
        let authority = self.context.authority.clone();
        let standings = self
            .client()
            .and_then(|client| client.agent_standings(authority).map_err(protocol_error));
        match standings {
            Ok(standings) => super::sessions::tell_standings(
                &mut listing.caller,
                &mut listing.sessions,
                &standings,
            ),
            Err(error) => {
                tracing::debug!(
                    error = error.message,
                    "cannot read what each agent is doing"
                );
                // Its reply may still come, and is no answer to what is asked next.
                self.connection = None;
            }
        }
        if super::sessions::has_pending_requests(listing.caller.as_ref(), &listing.sessions) {
            let times = self.request_times();
            super::sessions::tell_request_times(&mut listing.caller, &mut listing.sessions, &times);
        }
        Ok(listing.caller.into_iter().chain(listing.sessions).collect())
    }

    /// What every session visible here asked to save or schedule that waits for
    /// the person, keyed by its agent ID (or chat session ID for a plain chat).
    /// Best effort, as [`Self::members`] is.
    fn saved_requests(&mut self) -> std::collections::HashMap<AgentId, String> {
        let authority = self.context.authority.clone();
        let Ok(mut agents) = self
            .client()
            .ok()
            .and_then(|c| c.agents_doing(authority).ok())
            .ok_or(())
        else {
            // Its reply may still come, and is no answer to what is asked next.
            self.connection = None;
            return std::collections::HashMap::new();
        };
        agents.retain(|agent| agent.saved_request.is_some());
        if agents.is_empty() {
            return std::collections::HashMap::new();
        }
        let by_session: std::collections::HashMap<cagents::model::TerminalId, AgentId> =
            match self.call(Operation::Sessions(Scope::All)) {
                Ok(Reply::Sessions(listing)) => listing
                    .caller
                    .iter()
                    .chain(&listing.sessions)
                    .map(|member| {
                        let agent = member.session.delegation.as_ref().map_or_else(
                            || AgentId::from_uuid(member.session.id.as_uuid()),
                            |delegation| delegation.agent,
                        );
                        (member.session.id, agent)
                    })
                    .collect(),
                _ => return std::collections::HashMap::new(),
            };
        agents
            .into_iter()
            .filter_map(|asking| {
                let agent = by_session.get(&asking.session).copied()?;
                Some((agent, asking.saved_request?))
            })
            .collect()
    }

    /// What `agent` asked to save or schedule that waits for the person, which
    /// its provider knows nothing of. Best effort, as [`Self::members`] is.
    fn saved_request(&mut self, agent: AgentId) -> Option<String> {
        self.saved_requests().remove(&agent)
    }

    /// Unix milliseconds when each currently pending request was first
    /// observed; empty if the daemon predates it or the read fails.
    fn request_times(&mut self) -> BTreeMap<(TerminalId, String), u64> {
        let authority = self.context.authority.clone();
        match self
            .client()
            .and_then(|client| client.chat_request_times(authority).map_err(protocol_error))
        {
            Ok(times) => times,
            Err(error) => {
                tracing::debug!(
                    error = error.message,
                    "cannot read when pending requests were asked"
                );
                // Its reply may still come, and is no answer to what is asked next.
                self.connection = None;
                BTreeMap::new()
            }
        }
    }

    /// The hosted chat ID of `named`, when already known without another
    /// daemon call.
    fn chat_id_of(&self, named: &Named) -> Option<TerminalId> {
        match named {
            Named::Chat(member) => Some(member.session.id),
            Named::Agent(agent) => self.summaries.as_deref().and_then(|summaries| {
                summaries
                    .iter()
                    .find(|summary| summary.agent.id == *agent)
                    .and_then(|summary| match summary.agent.session.as_ref() {
                        Some(HostedSession::Chat(chat)) => Some(chat.id),
                        _ => None,
                    })
            }),
        }
    }

    /// The daemon's Accounts, which says what new agents start with there.
    fn accounts(&mut self) -> Result<serde_json::Value, AppError> {
        use cagents::device_service::{Operation, Reply};
        match self
            .client()?
            .device_operation(Operation::AccountsRead)
            .map_err(protocol_error)?
        {
            Reply::Accounts(snapshot) => Ok(snapshot),
            _ => Err(AppError::new(
                "agent_request",
                "Unexpected account registry response",
            )),
        }
    }

    /// Sends a submission, and again if the daemon's answer was lost: its key
    /// makes that return the first acceptance rather than start the work
    /// twice. A session's command starts no daemon, so it looks for the one
    /// that takes over first. Says whether it sent it again.
    fn submit<T>(
        &mut self,
        send: impl Fn(&mut ControlClient, Authority) -> Result<T, ControlError>,
    ) -> Result<(T, bool), AppError> {
        let authority = self.context.authority.clone();
        let mut tries = 0;
        let sent = if self.context.scoped() {
            super::patience::repeating(self.client()?, |client| {
                tries += 1;
                send(client, authority.clone())
            })
        } else {
            tries += 1;
            send(self.client()?, authority.clone())
        };
        match sent {
            Ok(reply) => Ok((reply, tries > 1)),
            Err(error) if error.is_daemon_changing() || matches!(error, ControlError::Frame(_)) => {
                // A new connection, to the daemon that is running now.
                self.connection = None;
                let reply = send(self.client()?, authority).map_err(protocol_error)?;
                Ok((reply, true))
            }
            Err(error) => Err(protocol_error(error)),
        }
    }

    /// The open project `scope` names and the calling session,
    /// which a spawned agent defaults to, plus its channel membership.
    fn context(
        &mut self,
        scope: Scope,
    ) -> Result<
        (
            Option<PathBuf>,
            Option<cagents::agent_execution::directory::Entry>,
        ),
        AppError,
    > {
        let Reply::Context(context) = self.call(Operation::Context {
            scope,
            standing: false,
        })?
        else {
            return Err(AppError::new("sessions", "Unexpected directory response"));
        };
        let directory = context.into_sessions();
        let project = match directory.scope {
            Scope::Project(project) => Some(project),
            _ => None,
        };
        Ok((project, directory.caller.map(|caller| caller.session)))
    }
}

/// Validates a channel's bound linked worktree before starting an agent in it.
///
/// When the worktree is gone or no longer belongs to the channel's repository,
/// refuses rather than silently falling back to the main checkout or cwd.
/// Keyed retries keep the path so the daemon can match an earlier acceptance,
/// and remote devices let the target daemon verify its own filesystem.
fn channel_checkout_directory(
    channel: &ModelChannel,
    keyed: bool,
) -> Result<Option<PathBuf>, AppError> {
    let Some(checkout) = channel.checkout.as_deref() else {
        return Ok(None);
    };
    if keyed || cagents::device::is_remote() {
        return Ok(Some(checkout.to_path_buf()));
    }
    match cagents::workspace_model::canonical_checkout(&channel.repository, checkout) {
        Ok(Some(resolved)) => Ok(Some(resolved)),
        Ok(None) | Err(_) => Err(AppError::new(
            "target",
            format!(
                "The channel's worktree {} is no longer available; pass --directory to start elsewhere",
                super::format::location(checkout, None)
            ),
        )),
    }
}

struct SpawnTarget {
    repository: PathBuf,
    directory: PathBuf,
    placement: Option<Placement>,
    placement_warning: Option<&'static str>,
    caller: Option<directory::Entry>,
}

fn resolve_spawn_target(
    session: &mut Session,
    repository: Option<PathBuf>,
    directory: Option<PathBuf>,
    channel: Option<cagents::control::grammar::Handle<ChannelId>>,
    worktree: Option<PathBuf>,
    keyed: bool,
    current_dir: impl FnOnce() -> Result<PathBuf, AppError>,
) -> Result<SpawnTarget, AppError> {
    let absolute = |path: PathBuf, flag: &str| {
        if cagents::device::is_remote() {
            if path.is_absolute() {
                Ok(path)
            } else {
                Err(AppError::new(
                    "target",
                    format!("remote {flag} must be absolute"),
                ))
            }
        } else {
            std::path::absolute(path).map_err(|e| AppError::new("target", e))
        }
    };
    // The daemon looks the checkout's view up by its exact path, so a
    // trailing separator or `.` from the shell must not miss it.
    let worktree = worktree
        .map(|path| absolute(path, "--worktree"))
        .transpose()?
        .map(|path| path.components().collect::<PathBuf>());
    let given = directory
        .map(|path| absolute(path, "working directory"))
        .transpose()?
        .or_else(|| worktree.clone());
    // When placing in a channel without an explicit --directory, read the
    // channel record first so a channel bound to a linked worktree starts
    // there instead of silently inheriting the caller's cwd.
    let (channel, channel_record) = match channel {
        Some(handle) if given.is_none() => {
            let (id, record) = super::channels::channel_with_record(session.client()?, handle)?;
            (Some(id), record)
        }
        Some(handle) => (
            Some(super::channels::channel_id(session.client()?, handle)?),
            None,
        ),
        None => (None, None),
    };
    let default_channel_checkout = match &channel_record {
        Some(record) if repository.is_none() => channel_checkout_directory(record, keyed)?,
        _ => None,
    };
    let here = match (&given, &default_channel_checkout) {
        (Some(directory), _) | (None, Some(directory)) => directory.clone(),
        (None, None) => {
            if cagents::device::is_remote() {
                cagents::device::home()
                    .cloned()
                    .ok_or_else(|| AppError::new("target", "remote HOME is unavailable"))?
            } else {
                current_dir()?
            }
        }
    };
    let (containing, caller) = session.context(Scope::Containing(here.clone()))?;
    // Keep explicit launch paths byte-for-byte for durable retry, but
    // compare channel ownership using the daemon's resolved project.
    let mut channel_repository = containing.clone();
    let (repository, directory) = match repository {
        None => {
            if let Some(checkout) = default_channel_checkout {
                let record = channel_record
                    .as_ref()
                    .expect("checkout came from channel_record");
                let repository = containing.unwrap_or_else(|| record.repository.clone());
                channel_repository = Some(repository.clone());
                (repository, checkout)
            } else if let Some(repository) = containing {
                (repository, here)
            } else if let Some(record) = &channel_record {
                channel_repository = Some(record.repository.clone());
                (
                    record.repository.clone(),
                    primary_checkout(&record.repository).to_owned(),
                )
            } else if given.is_none() && channel.is_some() && !keyed {
                return Err(AppError::new("target", "The channel is no longer open"));
            } else {
                return Err(AppError::new(
                    "target",
                    format!(
                        "No open project contains {}. Open it with `{} project open {}`, or pass --project",
                        here.display(),
                        super::format::program(),
                        super::format::shell_word(&here.to_string_lossy())
                    ),
                ));
            }
        }
        Some(project) => {
            let project = super::project_argument(project)?;
            let named = session
                .context(Scope::Project(project.clone()))
                .and_then(|(named, _)| {
                    named.ok_or_else(|| {
                        AppError::new(
                            "target",
                            format!("No open project is {}", project.display()),
                        )
                    })
                });
            channel_repository = named.as_ref().ok().cloned();
            match given {
                // A target given in full is sent as given, so retrying
                // it stays exact even after its directory has moved;
                // only a directory known to be elsewhere is refused,
                // including one no open project contains. The daemon
                // refuses it too; this says so before anything is sent.
                Some(_) => {
                    if let Ok(named) = &named {
                        inside_project(&here, named, containing.as_deref(), keyed)?;
                    }
                    let repository = if project.is_absolute() {
                        project
                    } else {
                        named?
                    };
                    (repository, here)
                }
                // An agent sent to the project this one is working in
                // works here, as in a worktree; one sent elsewhere works
                // at the path given for it. A channel bound to a linked
                // worktree of that same project still starts in its checkout.
                None => {
                    let named = named?;
                    if let Some(record) = channel_record
                        .as_ref()
                        .filter(|record| record.repository == named)
                        && let Some(checkout) = channel_checkout_directory(record, keyed)?
                    {
                        (named, checkout)
                    } else if containing.as_ref() == Some(&named) {
                        (named, here)
                    } else {
                        let directory = if project.is_absolute() {
                            project
                        } else {
                            primary_checkout(&named).to_owned()
                        };
                        (named, directory)
                    }
                }
            }
        }
    };
    let owner = channel_repository.as_deref().unwrap_or(&repository);
    // The daemon refuses a checkout whose view it does not hold.
    let explicit = channel.map(Placement::Channel).or_else(|| {
        worktree.map(|path| Placement::Worktree {
            repository: owner.to_owned(),
            path,
        })
    });
    let across = session.client()?.places_across_projects();
    let (placement, placement_warning) = spawn_placement(explicit, caller.as_ref(), owner, across);
    Ok(SpawnTarget {
        repository,
        directory,
        placement,
        placement_warning,
        caller,
    })
}

pub(super) fn execute(command: AgentCommand) -> Result<CommandOutput, AppError> {
    if let AgentCommand::Console { agent_id } = command {
        return console::run(agent_id);
    }
    execute_with_context(command, &ServiceRequestContext::capture())
}

pub(super) fn execute_with_context(
    command: AgentCommand,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    // The hidden console has its own existing-only opaque-capability route.
    if let AgentCommand::Console { agent_id } = command {
        return console::run(agent_id);
    }
    let mut session = Session::new(context);
    match command {
        AgentCommand::Console { .. } => unreachable!("handled console presentation"),
        AgentCommand::Spawn {
            prompt,
            name,
            provider,
            repository,
            directory,
            channel,
            worktree,
            account,
            surface,
            model,
            permission_mode,
            reasoning_effort,
            retry,
            wait,
            show,
        } => {
            let prompt = read(prompt)?;
            let SpawnTarget {
                repository,
                directory,
                placement,
                placement_warning,
                caller,
            } = resolve_spawn_target(
                &mut session,
                repository,
                directory,
                channel,
                worktree,
                retry.idempotency_key.is_some(),
                || std::env::current_dir().map_err(|e| AppError::new("target", e)),
            )?;
            let caller_view = caller.as_ref().and_then(|caller| caller.view_scope.clone());
            let caller_provider = caller.as_ref().and_then(|caller| caller.provider);
            // An agent's own mode bounds what it starts, whatever its person
            // set for their new chats.
            let from_agent = caller_provider.is_some();

            // Resolve `--account` early when `--provider` is omitted so an
            // unambiguous account (such as `--account plan4` or
            // `--account codex/carsonburke22`) can also infer the provider.
            let (account_provider, resolved_account) = match (provider, account) {
                (Some(explicit), reference @ Some(_)) => (
                    Some(explicit),
                    super::accounts::reference::resolve_optional(reference, Some(explicit))?,
                ),
                (None, Some(reference)) => {
                    let resolved = resolve_spawn_account(reference, caller_provider)?;
                    let inferred = cagents::agent::Provider::ALL.into_iter().find(|p| {
                        resolved
                            .id
                            .as_str()
                            .strip_prefix(p.executable())
                            .is_some_and(|rest| rest.starts_with('/'))
                    });
                    (inferred, Some(resolved.id))
                }
                (_, None) => (None, None),
            };
            let explicit_provider = provider.or(account_provider);

            // Resolve `--model` against the daemon's cached model catalog
            // (supporting exact IDs, `<provider>/<id>`, and short family names
            // like `neon` or `astra`, and inferring `--provider` when
            // unambiguous).
            let (model_provider, model) = match model {
                Some(raw_model) => resolve_spawn_model(
                    &mut session,
                    &raw_model,
                    explicit_provider,
                    caller_provider,
                    resolved_account.as_ref(),
                )?,
                None => (None, None),
            };

            // The agent runs as a native conversation, so a provider cagents
            // has no native chat for, named or the caller's own, is refused.
            let portable_permission = permission_mode
                .as_deref()
                .and_then(cagents::agent_execution::permission::PortablePermission::parse);
            let (provider, stand_in) =
                match explicit_provider.or(model_provider).or(caller_provider) {
                    Some(provider) if provider.has_native_chat() => (provider, None),
                    Some(provider) => {
                        return Err(AppError::new(
                            "agent_request",
                            format!("{} {CHOOSE_PROVIDER}", provider.native_chat_refusal()),
                        ));
                    }
                    // An account or a provider's own permission mode without a
                    // provider asks for no provider in particular; a portable level
                    // (`read-only`, `ask`, `edit`, `full`) applies to the chosen
                    // default harness.
                    None if resolved_account.is_some()
                        || (permission_mode.is_some() && portable_permission.is_none()) =>
                    {
                        return Err(AppError::new("agent_request", CHOOSE_PROVIDER));
                    }
                    None => chosen_harness(&session.accounts()?)?,
                };

            let permission_mode = match (permission_mode, portable_permission) {
                (Some(_), Some(portable)) => Some(
                    portable
                        .resolve(provider)
                        .map_err(|message| AppError::new("agent_request", message))?
                        .to_owned(),
                ),
                (Some(mode), None) => {
                    if let Err(message) = provider.check_permission_mode(&mode) {
                        return Err(AppError::new(
                            "agent_request",
                            format!(
                                "{message}, or a portable level: {}",
                                cagents::agent_execution::permission::PortablePermission::NAMES
                                    .join(", ")
                            ),
                        ));
                    }
                    Some(mode)
                }
                (None, _) => {
                    // A daemon from before it started agents on the person's
                    // defaults would start this one in the provider's own mode
                    // unsaid.
                    if !from_agent && !session.client()?.supports(Capability::StartAgent) {
                        fixed_permission_mode(&session.accounts()?, provider)?
                    } else {
                        None
                    }
                }
            };
            let account = resolved_account;
            let request = Submit {
                name,
                destination: Destination::New(Spec {
                    provider,
                    account,
                    target: Target {
                        repository,
                        directory,
                        placement,
                    },
                    surface: if surface == "terminal" {
                        Surface::Terminal
                    } else {
                        Surface::Chat
                    },
                    model,
                    permission_mode,
                    reasoning_effort,
                }),
                prompt,
                idempotency_key: retry_key(retry),
            };
            let (output, replaced) = spawned(&mut session, request, wait, show)?;
            let warnings: Vec<_> = placement_warning
                .map(str::to_owned)
                .into_iter()
                .chain(stand_in)
                .chain(replaced)
                .collect();
            let placed = placed_in(&mut session, &output, caller_view.as_ref());
            Ok(with_problems_sent_back_for_workspace(
                with_requested_settings(with_placed_in(with_warnings(output, &warnings), placed)),
                cagents::device::selected().is_none()
                    && cagents::instance::settings_path().is_some_and(|path| {
                        cagents::settings::send_problems_back(&path).unwrap_or_default()
                    }),
            ))
        }
        AgentCommand::Set { agent, settings } => {
            let Some(settings) = settings.settings() else {
                return Err(AppError::new(
                    "agent.set",
                    "Choose --model, --effort, --fast or --no-fast",
                ));
            };
            let agent = session.prompted_agent(&agent, &mut None)?;
            let applied = session.settings(agent, settings)?;
            let name = session.handles(&[agent.to_string()]).name(agent);
            Ok(CommandOutput {
                command: "agent.set",
                human: settings_line(&name, &applied),
                data: json!({"agent": agent, "settings": applied}),
            })
        }
        AgentCommand::Send {
            agent,
            prompt,
            settings,
            interrupt,
            acknowledge_interrupted,
            retry,
            wait,
            show,
        } => {
            let prompt = read(prompt)?;
            let mut members = None;
            let agent = session.prompted_agent(&agent, &mut members)?;
            let acknowledge_interrupted = acknowledge_interrupted
                .map(|run| session.interrupted_run(agent, &run))
                .transpose()?;
            // Before the settings, which would outlast a refused prompt.
            let authority = session.context.authority.clone();
            session
                .client()?
                .check_follow_up(&authority)
                .map_err(protocol_error)?;
            // Before the prompt, so it runs under them; a refusal sends
            // nothing.
            let applied = match settings.settings() {
                Some(settings) => Some(session.settings(agent, settings)?),
                None => None,
            };
            // Read before the run starts a turn, which clears the limit and
            // refreshes the cache.
            let members = members.unwrap_or_else(|| session.listed());
            let member = member_of(&members, agent);
            let limit = member.and_then(|member| member.limit.clone());
            let read_at = super::sessions::now_ms();
            // One a usage limit stops reads nothing until the limit lifts.
            let cold = member
                .filter(|member| member.limit.is_none())
                .and_then(|member| {
                    let tokens = member.cold_context(read_at)?;
                    Some((
                        tokens,
                        super::sessions::cache_json(member, read_at, Detail::Sparse),
                    ))
                });
            let cut_off = session
                .summaries()?
                .iter()
                .find(|summary| summary.agent.id == agent && summary.state == State::Interrupted)
                .map(|summary| summary.run);
            let request = Submit {
                name: None,
                destination: Destination::Existing(agent),
                prompt,
                idempotency_key: retry_key(retry),
            };
            let now = super::sessions::now_ms();
            let waited = wait.wait;
            let mut output = submitted(
                &mut session,
                "agent.send",
                request,
                interrupt,
                acknowledge_interrupted,
                wait,
                show,
            )?;
            // A retry of what was accepted before goes on from nothing.
            let sent = [&output.data["created"], &output.data["retried"]].contains(&&json!(true));
            if let Some(run) = cut_off.filter(|_| sent) {
                output.human = with_second_line(&output.human, WENT_ON);
                output.data["continues"] = json!(run);
            }
            if let Some(limit) = limit {
                let notice = format!(
                    "Its provider last stopped at a usage limit ({}). While that holds, a Claude or Codex agent goes on under another account or once there is usage again. Any other, or one a person took over, is sent the prompt at the reset; without a known reset it is sent now and may fail. A turn of the person's that the limit stopped goes on first.",
                    super::sessions::limit_phrase(&limit, now)
                );
                output.human = format!("{}\n{notice}", output.human);
                output.data["notice"] = json!(notice);
            }
            if let Some((tokens, cache)) =
                cold.filter(|(_, cache)| woke(waited.then_some(&output.data), cache))
            {
                // After the first line, which names the agent, rather than
                // after whatever the run printed.
                let line = super::sessions::cold_wake("Its", tokens);
                output.human = match output.human.split_once('\n') {
                    Some((head, rest)) => format!("{head}\n{line}\n{rest}"),
                    None => format!("{}\n{line}", output.human),
                };
                output.data["cache"] = cache;
            }
            if let Some(applied) = applied {
                let name = session.handles(&[agent.to_string()]).name(agent);
                add_settings(&mut output, &name, &applied);
            }
            Ok(output)
        }
        AgentCommand::Status { agents, show } => statuses(&mut session, &agents, show),
        AgentCommand::List { limit, fields } => {
            let summaries = session.summaries()?.to_vec();
            let json_shown = match limit {
                Some(_) => super::budget::rows(limit).min(summaries.len()),
                None => summaries.len(),
            };
            let human_shown = super::budget::rows(limit).min(summaries.len());
            let inspected = &summaries[..human_shown.max(json_shown)];
            // Names make the listing readable; without them the text names
            // each project by its folder, and rows leave it out.
            let projects = if inspected.is_empty() {
                Vec::new()
            } else {
                session
                    .client()
                    .ok()
                    .and_then(|client| client.read_workspace_projects().ok())
                    .map(|(_, projects)| projects)
                    .unwrap_or_default()
            };
            let read = session.stopped();
            let unknown = read.is_none();
            let stopped = read.unwrap_or_default();
            // A run's state says nothing of what its agent left going.
            let tells = fields.is_empty() || fields.iter().any(|field| field == "background");
            let members = if tells && !inspected.is_empty() {
                session.listing()
            } else {
                Ok(Vec::new())
            };
            let going_unknown = members.is_err();
            let now = super::sessions::now_ms();
            let going: Vec<(AgentId, String)> = members
                .unwrap_or_default()
                .iter()
                .filter_map(|member| {
                    let agent = member.session.delegation.as_ref()?.agent;
                    Some((agent, super::sessions::left_going(member, now)?))
                })
                .collect();
            // A failed run whose crash was already settled, or happened before
            // the chat reported work, is absent from `stopped`; its own status
            // still carries how its provider ended.
            let exits: Vec<(AgentId, String)> = inspected
                .iter()
                .filter(|summary| {
                    summary.state == State::Failed && exit_note(summary, &stopped, &[]).is_none()
                })
                .filter_map(|summary| {
                    let status = session
                        .call(Operation::Status(summary.agent.id))
                        .and_then(status_reply)
                        .ok()?;
                    let exit = failed_exit(&status, summary.run)?;
                    Some((summary.agent.id, exit))
                })
                .collect();
            let mut human = list_human(
                &summaries,
                &projects,
                &stopped,
                &going,
                &exits,
                &super::format::program(),
                limit,
                super::budget::line_width(),
            );
            if unknown {
                human = format!("{human}\n{STOPPED_UNKNOWN}");
            }
            if going_unknown {
                human = format!("{human}\n{GOING_UNKNOWN}");
            }
            // The listing alone doesn't say that a person took an agent over,
            // only the interrupted run's own status does.
            let taken_over: Vec<AgentId> = inspected
                .iter()
                .filter(|summary| summary.state == State::Interrupted)
                .map(|summary| summary.agent.id)
                .filter(|agent| {
                    session
                        .call(Operation::Status(*agent))
                        .and_then(status_reply)
                        .is_ok_and(|status| taken_over(&status))
                })
                .collect();
            let handles = Handles::among(&summaries, &[]);
            let names: Vec<_> = taken_over
                .iter()
                .filter(|agent| {
                    summaries[..human_shown]
                        .iter()
                        .any(|summary| summary.agent.id == **agent)
                })
                .map(|agent| handles.name(agent))
                .collect();
            if let Some(note) = taken_over_note(&names) {
                human.push_str(&format!("\n\n{note}"));
            }
            // Each agent's whole record is `agent status`'s to print.
            let detail = Detail::of(&fields);
            let rows = summaries[..json_shown]
                .iter()
                .map(|summary| {
                    let taken_over = taken_over.contains(&summary.agent.id);
                    summary_row(
                        summary, &projects, &stopped, &going, &exits, taken_over, detail,
                    )
                })
                .collect();
            let mut data = match detail {
                Detail::Sparse => json!({ "agents": rows }),
                Detail::Complete => json!({"agents": super::fields::select(rows, &fields)}),
            };
            if limit.is_some() {
                data["omitted"] = json!(summaries.len() - json_shown);
            }
            let others = other_stopped(&summaries, &stopped);
            if !others.is_empty() {
                data["other_stopped"] = others
                    .iter()
                    .map(|lost| json!({"id": lost.agent, "name": lost.name, "stopped": lost.why}))
                    .collect();
            }
            if unknown {
                data["stopped_unknown"] = json!(true);
            }
            if going_unknown {
                data["background_unknown"] = json!(true);
            }
            Ok(CommandOutput {
                command: "agent.list",
                data,
                human,
            })
        }
        AgentCommand::Wait {
            handles,
            any,
            timeout,
            show,
        } => wait_command(&mut session, &handles, any, timeout, show),
        AgentCommand::Requests { agent: None, all } => all_requests(&mut session, all),
        AgentCommand::Requests {
            agent: Some(agent), ..
        } => requests_command(&mut session, &agent),
        AgentCommand::Answer {
            agent,
            request,
            action,
            fields,
        } => answer_command(&mut session, &agent, request, action, &fields),
        AgentCommand::Interrupt {
            agent,
            including_subagents,
        } => {
            let agent = session.any_agent(&agent)?.id();
            let (requests, interrupted) = session.interrupt(agent, including_subagents)?;
            let mut human = format!(
                "Interrupted agent {}{}",
                session.handles(&[agent.to_string()]).name(agent),
                if including_subagents {
                    " including its background subagents"
                } else {
                    ""
                }
            );
            let mut data = json!({"agent": agent, "requests": requests, "including_subagents": including_subagents});
            if let Some(interrupted) = interrupted {
                let runs: Vec<_> = interrupted
                    .withdrawn
                    .iter()
                    .chain(&interrupted.next)
                    .map(ToString::to_string)
                    .collect();
                human.push_str(&interrupted_queue(&interrupted, session.handles(&runs)));
                data["withdrawn"] = json!(interrupted.withdrawn);
                data["next"] = json!(interrupted.next);
            }
            let member = once_interrupted(
                |deadline| session.members_before(&[agent], Some(deadline)).pop(),
                INTERRUPTED_INTERVAL,
                INTERRUPTED_TIMEOUT,
            );
            tell_left_running(
                &mut human,
                &mut data,
                member.as_ref(),
                super::sessions::now_ms(),
            );
            Ok(CommandOutput {
                command: "agent.interrupt",
                data,
                human,
            })
        }
        AgentCommand::Close {
            interrupted: true, ..
        } => close_interrupted(&mut session),
        AgentCommand::Close { agents, .. } => close(&mut session, &agents),
    }
}

/// Runs whose initial status could not be read before the wait timed out.
/// An `--any` wait that settles early stops before polling later targets,
/// which are not unresolved.
fn unresolved_runs(
    targets: &[WaitTarget],
    statuses: &[ObservedStatus],
    timed_out: bool,
) -> Vec<RunId> {
    if timed_out {
        targets
            .iter()
            .skip(statuses.len())
            .map(|target| target.run())
            .collect()
    } else {
        Vec::new()
    }
}

fn wait_command(
    session: &mut Session,
    handles: &[String],
    any: bool,
    timeout: f64,
    show: ShowArgs,
) -> Result<CommandOutput, AppError> {
    let targets = if handles.is_empty() {
        unfinished(session.summaries()?)
    } else {
        let mut members = None;
        handles
            .iter()
            .map(|handle| session.wait_target(handle, &mut members))
            .collect::<Result<Vec<_>, _>>()?
    };
    if targets.is_empty() {
        let mut data = wait_data(&[], false, false, "runs");
        data["unresolved_runs"] = json!([]);
        return Ok(CommandOutput {
            command: "agent.wait",
            data,
            human: "None of your agents is working or waiting for input".into(),
        });
    }
    let waited = session.wait(&targets, any, timeout)?;
    let ended_by = waited.ended_by();
    let Waited {
        statuses,
        timed_out,
        messages,
    } = waited;
    let members = session.members(
        &statuses
            .iter()
            .map(|status| status.agent.id)
            .collect::<Vec<_>>(),
    );
    let names = session.handles(
        &statuses
            .iter()
            .flat_map(|status| [status.agent.id.to_string(), status.run.id.to_string()])
            .collect::<Vec<_>>(),
    );
    let program = super::format::program();
    // One run's hint goes with its status. Several runs share one
    // hint, after them all, so a wait prints one however many.
    let single = statuses.len() == 1;
    let now = super::sessions::now_ms();
    let mut named = Vec::new();
    let mut human = statuses
        .iter()
        .map(|status| {
            with_standing_once(
                status.lines(timed_out && !status.state.wait_ready(), show, names, single),
                member_of(&members, status.agent.id),
                status.agent.spec.model.as_deref(),
                now,
                &mut named,
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    if statuses.is_empty() && timed_out {
        human = "Wait timed out before any run status was available".into();
    }
    let mut steps = if single {
        Vec::new()
    } else {
        runs_steps(&program, &statuses, names)
    };
    if !messages.is_empty() {
        // Waiting again on them all covers waiting on any one.
        let wait = format!("{program} agent wait");
        steps.retain(|(command, _)| !command.starts_with(&wait));
    }
    steps.extend(arrived_steps(
        &program,
        &messages,
        handles
            .iter()
            .map(|handle| super::format::shell_word(handle))
            .chain(any.then(|| "--any".to_owned()))
            .fold(format!("{program} agent wait"), |command, word| {
                format!("{command} {word}")
            }),
    ));
    human.push_str(&arrived_lines(&messages));
    if !steps.is_empty() {
        human.push_str("\n\n");
        human.push_str(&super::format::hint(&steps));
    }
    let mut data = wait_data(&statuses, any, timed_out, ended_by);
    results_background(&mut data, &statuses, &members, now);
    data["unresolved_runs"] = json!(unresolved_runs(&targets, &statuses, timed_out));
    if !messages.is_empty() {
        data["messages"] = json!(messages);
    }
    Ok(CommandOutput {
        command: "agent.wait",
        data,
        human,
    })
}

fn requests_command(session: &mut Session, agent: &str) -> Result<CommandOutput, AppError> {
    let named = session.any_agent(agent)?;
    let chat_id = session.chat_id_of(&named);
    let agent = named.id();
    let requests = session
        .call(Operation::Requests(agent))
        .and_then(requests_reply);
    let saved = session.saved_request(agent);
    // A provider that is gone asks nothing, and the agent still waits.
    let requests = match requests {
        Err(_) if saved.is_some() => Vec::new(),
        requests => requests?,
    };
    let asked_at = if requests.is_empty() {
        BTreeMap::new()
    } else {
        let times = session.request_times();
        request_asked_at_for(&requests, &times, chat_id)
    };
    let now = super::sessions::now_ms();
    let handles = session.handles_about(agent, None);
    let mut data = json!({"agent": agent, "requests": requests_json(&requests, &asked_at)});
    if let Some(saved) = &saved {
        data["saved_request"] = json!(saved);
    }
    Ok(CommandOutput {
        command: "agent.requests",
        human: asks_lines(agent, &requests, saved.as_deref(), handles, &asked_at, now),
        data,
    })
}

fn answer_command(
    session: &mut Session,
    agent: &str,
    request: String,
    action: String,
    fields: &[String],
) -> Result<CommandOutput, AppError> {
    let named = session.any_agent(agent)?;
    let chat_id = session.chat_id_of(&named);
    let agent = named.id();
    if let Some(field) = fields.iter().find(|field| !field.contains('=')) {
        return Err(AppError::new(
            "agent.answer",
            format!("{field} is not FIELD=VALUE"),
        ));
    }
    // The ID alone wouldn't say what was answered, and known field IDs (such
    // as Claude questions containing `=`) disambiguate `--field` when an
    // argument contains more than one `=`.
    let needs_field_lookup = fields.iter().any(|field| field.matches('=').count() > 1);
    let pending = if super::human_output() || needs_field_lookup {
        session
            .call(Operation::Requests(agent))
            .and_then(requests_reply)
            .ok()
            .and_then(|asked| asked.into_iter().find(|asked| asked.id == request))
    } else {
        None
    };
    let known = pending
        .as_ref()
        .map_or(&[][..], |asked| asked.fields.as_slice());
    let answers = answers_against_fields(fields, known)?;
    let title = pending.map(|asked| asked.title);
    let answered = session.call(Operation::Control {
        agent,
        command: Control::Answer {
            request_id: request.clone(),
            action: action.clone(),
            answers,
        },
    });
    let requests = match answered {
        Ok(reply) => requests_reply(reply)?,
        Err(error) => {
            let handles = session.handles_about(agent, None);
            return Err(unanswered(error, &handles.name(agent)));
        }
    };
    let asked_at = if requests.is_empty() {
        BTreeMap::new()
    } else {
        let times = session.request_times();
        request_asked_at_for(&requests, &times, chat_id)
    };
    let now = super::sessions::now_ms();
    let mut human = answered_line(title.as_deref(), &request, &action);
    if !requests.is_empty() {
        human.push_str("\n\n");
        human.push_str(&requests_lines_at(
            agent,
            &requests,
            session.handles_about(agent, None),
            &asked_at,
            now,
        ));
    }
    Ok(CommandOutput {
        command: "agent.answer",
        data: json!({"agent": agent, "requests": requests_json(&requests, &asked_at)}),
        human,
    })
}

/// The status of each of the named agents, once each, in the order given.
fn statuses(
    session: &mut Session,
    handles: &[String],
    show: ShowArgs,
) -> Result<CommandOutput, AppError> {
    let mut named: Vec<Named> = Vec::with_capacity(handles.len());
    let mut members = None;
    for handle in handles {
        let found = session.any_agent_among(handle, &mut members)?;
        if !named.iter().any(|known| known.id() == found.id()) {
            named.push(found);
        }
    }
    let mut stopped = None;
    let mut read = named
        .into_iter()
        .map(|named| status(session, named, show, &mut stopped))
        .collect::<Result<Vec<_>, _>>()?;
    if handles.len() == 1 {
        return Ok(read.pop().expect("the one agent has a status"));
    }
    let (human, data): (Vec<_>, Vec<_>) = read
        .into_iter()
        .map(|output| (output.human, output.data))
        .unzip();
    Ok(CommandOutput {
        command: "agent.status",
        human: human.join("\n\n"),
        data: json!({ "agents": data }),
    })
}

/// An agent and its latest run. `stopped` keeps what the daemon says it
/// stopped, asked for once.
fn status(
    session: &mut Session,
    named: Named,
    show: ShowArgs,
    stopped: &mut Option<Option<Vec<AgentLost>>>,
) -> Result<CommandOutput, AppError> {
    let agent = match named {
        Named::Agent(agent) => agent,
        Named::Chat(member) => return chat_status(session, &member),
    };
    let reply = session.call(Operation::Status(agent))?;
    let mut status = status_reply(reply)?;
    status.observe_turn(
        session
            .summaries()?
            .iter()
            .find(|summary| summary.agent.id == agent && summary.run == status.run.id),
    );
    let handles = session.handles_about(status.agent.id, Some(status.run.id));
    let members = session.members(&[status.agent.id]);
    let member = member_of(&members, status.agent.id);
    let now = super::sessions::now_ms();
    let mut human = with_standing(
        status.lines(false, show, handles, true),
        member,
        status.agent.spec.model.as_deref(),
        now,
    );
    let mut data = status.data();
    if status.run.state == State::Accepted
        && status.run.result.diagnostic.as_deref() == Some(cagents::agent_execution::WAITS_FOR_SLOT)
        && let Some(occupancy) = session.slot_occupancy()
    {
        data["slots"] = json!(occupancy);
        if let Some(note) = slot_wait_note(Some(occupancy)) {
            human.push('\n');
            human.push_str(&note);
        }
    }
    data["timed_out"] = json!(false);
    standing_json(&mut data, member, now);
    if status.run.state.is_terminal() {
        match stopped.get_or_insert_with(|| session.stopped()) {
            Some(stopped) => {
                if let Some(lost) = stopped.iter().find(|lost| lost.agent == status.agent.id) {
                    let own = session
                        .summaries()?
                        .iter()
                        .any(|summary| summary.agent.id == status.agent.id);
                    let open = member.is_some_and(|member| !member.exited);
                    let mut line = format!("Stopped: {}", super::format::plain(&lost.why));
                    if let Some(command) =
                        go_on(&status.agent, own, open, &super::format::program())
                    {
                        line.push_str(&format!("\nGo on with `{command}`"));
                    }
                    human = with_second_line(&human, &line);
                    data["stopped"] = json!(lost.why);
                }
            }
            None => {
                human = with_second_line(&human, STOPPED_UNKNOWN);
                data["stopped_unknown"] = json!(true);
            }
        }
    }
    Ok(CommandOutput {
        command: "agent.status",
        data,
        human,
    })
}

/// The status of a conversation no agent record is of, which has no runs: its
/// line in the listing of sessions, and what it waits on.
fn chat_status(session: &mut Session, member: &Member) -> Result<CommandOutput, AppError> {
    let chat = member.session.id;
    let agent = AgentId::from_uuid(chat.as_uuid());
    let requests = session
        .call(Operation::Requests(agent))
        .and_then(requests_reply);
    let saved = session.saved_request(agent);
    // A provider that is gone asks nothing, and the chat still waits.
    let requests = match requests {
        Err(_) if saved.is_some() => Vec::new(),
        requests => requests?,
    };
    let mut member = member.clone();
    let needs_times = !requests.is_empty()
        || member
            .request
            .as_ref()
            .is_some_and(|request| request.asked_at_ms.is_none());
    let times = if needs_times {
        session.request_times()
    } else {
        BTreeMap::new()
    };
    if member
        .request
        .as_ref()
        .is_some_and(|request| request.asked_at_ms.is_none())
    {
        super::sessions::tell_request_times(&mut None, std::slice::from_mut(&mut member), &times);
    }
    let asked_at = request_asked_at_for(&requests, &times, Some(chat));
    let now = super::sessions::now_ms();
    let mut human = super::sessions::format_member_line_at(&member, now);
    if !requests.is_empty() || saved.is_some() {
        human.push_str("\n\n");
        human.push_str(&asks_lines(
            agent,
            &requests,
            saved.as_deref(),
            session.handles(&[chat.to_string()]),
            &asked_at,
            now,
        ));
    }
    human.push_str(&format!(
        "\nRead its conversation with `{} transcript {chat}`",
        super::format::program()
    ));
    let mut data = json!({
        "session": super::sessions::session_json(&member, now),
        "requests": requests_json(&requests, &asked_at),
    });
    if let Some(saved) = &saved {
        data["saved_request"] = json!(saved);
    }
    Ok(CommandOutput {
        command: "agent.status",
        data,
        human,
    })
}

/// What an interrupt did to the runs waiting behind the one it stopped, said
/// after it; nothing when none waited.
fn interrupted_queue(
    interrupted: &cagents::agent_execution::Interrupted,
    handles: Handles,
) -> String {
    let mut said = String::new();
    match interrupted.withdrawn.as_slice() {
        [] => {}
        [run] => said.push_str(&format!(
            "\nWithdrew your waiting prompt, never sent: run {}",
            handles.name(run)
        )),
        runs => said.push_str(&format!(
            "\nWithdrew your {} waiting prompts, never sent: runs {}",
            runs.len(),
            runs.iter()
                .map(|run| handles.name(run))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
    if let Some(next) = interrupted.next {
        said.push_str(&format!(
            "\nWhat was waiting runs next: run {}",
            handles.name(next)
        ));
    }
    said
}

/// The interrupted agent as `read` finds it once its turn has ended, or as it
/// is after `timeout`. One at rest with nothing left running is read twice in
/// a row: Codex is asked what still runs only as the turn ends. `read` is
/// given when to answer by. Once it can't, the agent is as it was read last,
/// or `None` if it never was, which is no failure of the interrupt.
fn once_interrupted(
    mut read: impl FnMut(Instant) -> Option<Member>,
    interval: Duration,
    timeout: Duration,
) -> Option<Member> {
    use cagents::agent::{ActivityState, standing::Standing};
    let deadline = Instant::now() + timeout;
    let mut last = None;
    let mut rested = false;
    loop {
        let Some(member) = read(deadline) else {
            return last;
        };
        let ending = match member.session.state {
            // Other work that goes on, such as a message that ran next, is
            // not waited for. Any other standing leaves the turn in doubt:
            // a saved request is named ahead of a turn told to stop, and a
            // daemon that predates standings names none.
            ActivityState::Working => member.standing != Some(Standing::Working),
            ActivityState::Background => true,
            _ => false,
        };
        let known = !ending && (member.background.is_some() || rested);
        if known || Instant::now() + interval >= deadline {
            return Some(member);
        }
        rested = !ending;
        last = Some(member);
        thread::sleep(interval);
    }
}

/// Adds what an interrupted agent left running, or that its turn hasn't ended,
/// in the words and fields of `agent status`.
fn tell_left_running(human: &mut String, data: &mut Value, member: Option<&Member>, now: u64) {
    use cagents::agent_execution::directory::Shown;
    let Some(member) = member else {
        return;
    };
    if member.shown() == Some(Shown::Stopping)
        && let Some(line) = provider_line(member)
    {
        human.push('\n');
        human.push_str(line);
    }
    if let Some(standing) = member.standing {
        data["standing"] = json!(standing.name());
    }
    if let Some(left) = super::sessions::left_going(member, now) {
        human.push('\n');
        human.push_str(&left);
        data["background"] = json!(left);
    }
}

/// Adds to a follow-up's `output` the settings it changed, after the first
/// line, which readers of the output parse.
fn add_settings(
    output: &mut CommandOutput,
    name: &str,
    applied: &cagents::agent_execution::AppliedSettings,
) {
    output.human = with_second_line(&output.human, &settings_line(name, applied));
    output.data["settings"] = json!(applied);
}
/// What an agent's settings are now, and when they apply.
fn settings_line(name: &str, applied: &cagents::agent_execution::AppliedSettings) -> String {
    let mut parts = vec![match &applied.model {
        Some(model) => format!("model {model}"),
        None => "its provider's default model".to_owned(),
    }];
    if let Some(effort) = &applied.reasoning_effort {
        parts.push(format!("effort {effort}"));
    }
    if let Some(fast) = applied.fast {
        parts.push(format!("fast mode {}", if fast { "on" } else { "off" }));
    }
    let mut line = if applied.confirmed {
        format!("Agent {name} now uses {}", parts.join(", "))
    } else {
        format!(
            "Agent {name}'s provider took the change but hasn't confirmed it yet; it still reports {}",
            parts.join(", ")
        )
    };
    line.push_str(match (applied.busy, applied.reopened) {
        (true, _) => ". A turn is under way; its next turn uses these",
        (false, true) => ". Its stopped chat was reopened to take them",
        (false, false) => "",
    });
    line
}

/// What the agents waiting for input ask: the caller's own, or with `all`
/// every session's agent and chat. One whose requests can't be read here,
/// such as a terminal's, says why and hides none of the others.
fn all_requests(session: &mut Session, all: bool) -> Result<CommandOutput, AppError> {
    let saved_requests = session.saved_requests();
    let now = super::sessions::now_ms();
    let waiting: Vec<(AgentId, Option<TerminalId>, String)> = if all {
        session
            .listing()?
            .iter()
            .filter(|member| member.session.relation != Relation::Myself && !member.exited)
            .filter(|member| member.request.is_some() || member.waits_on_user())
            .map(|member| {
                let agent = member.session.delegation.as_ref().map_or_else(
                    || AgentId::from_uuid(member.session.id.as_uuid()),
                    |delegation| delegation.agent,
                );
                (
                    agent,
                    Some(member.session.id),
                    super::sessions::format_member_line_at(member, now),
                )
            })
            .collect()
    } else {
        let waiting: Vec<_> = session
            .summaries()?
            .iter()
            .filter(|summary| {
                summary.state == State::Waiting || saved_requests.contains_key(&summary.agent.id)
            })
            .map(|summary| {
                let chat = match summary.agent.session.as_ref() {
                    Some(HostedSession::Chat(chat)) => Some(chat.id),
                    _ => None,
                };
                (summary.agent.id, chat, summary.agent.name.clone())
            })
            .collect();
        let handles = session.handles(&[]);
        waiting
            .into_iter()
            .map(|(agent, chat, name)| {
                let name = name.map(|name| format!(" {name}")).unwrap_or_default();
                (agent, chat, format!("agent {}{name}", handles.name(agent)))
            })
            .collect()
    };
    let times = if waiting.is_empty() {
        BTreeMap::new()
    } else {
        session.request_times()
    };
    let mut asked = Vec::with_capacity(waiting.len());
    let mut blocks = Vec::with_capacity(waiting.len());
    for (agent, chat_id, line) in waiting {
        let saved = saved_requests.get(&agent).map(String::as_str);
        let read = session
            .call(Operation::Requests(agent))
            .and_then(requests_reply);
        match read {
            // Answered since the listing.
            Ok(requests) if requests.is_empty() && saved.is_none() => {}
            Ok(requests) => {
                let handles = session.handles_about(agent, None);
                let asked_at = request_asked_at_for(&requests, &times, chat_id);
                blocks.push(format!(
                    "{line}\n{}",
                    asks_lines(agent, &requests, saved, handles, &asked_at, now)
                ));
                let mut entry = json!({
                    "agent": agent,
                    "requests": requests_json(&requests, &asked_at),
                });
                if let Some(saved) = saved {
                    entry["saved_request"] = json!(saved);
                }
                asked.push(entry);
            }
            Err(_) if saved.is_some() => {
                let handles = session.handles_about(agent, None);
                blocks.push(format!(
                    "{line}\n{}",
                    asks_lines(agent, &[], saved, handles, &BTreeMap::new(), now)
                ));
                asked.push(json!({"agent": agent, "requests": [], "saved_request": saved}));
            }
            Err(error) => {
                blocks.push(format!("{line}\nCan't be answered here: {}", error.message));
                asked.push(json!({"agent": agent, "error": error.message}));
            }
        }
    }
    let human = if !blocks.is_empty() {
        blocks.join("\n\n")
    } else if all {
        "No agent is waiting on anything".into()
    } else {
        format!(
            "None of your agents is waiting on anything\n{}",
            super::format::hint(&[(
                format!("{} agent requests --all", super::format::program()),
                "lists what every session's agents ask",
            )])
        )
    };
    Ok(CommandOutput {
        command: "agent.requests",
        data: json!({ "agents": asked }),
        human,
    })
}

/// Closes the agents and chats `handles` name, or none of them if one names
/// nothing here; a whole ID is the daemon's to judge. An error names what
/// closed and what could not be.
fn close(session: &mut Session, handles: &[String]) -> Result<CommandOutput, AppError> {
    let mut named: Vec<Named> = Vec::with_capacity(handles.len());
    let mut members = None;
    for handle in handles {
        let found = session.any_agent_among(handle, &mut members)?;
        if !named.iter().any(|known| known.id() == found.id()) {
            named.push(found);
        }
    }
    let ids: Vec<_> = named.iter().map(|named| named.id().to_string()).collect();
    let names = session.handles(&ids);
    let single = handles.len() == 1;
    if single && let [Named::Chat(member)] = named.as_slice() {
        let chat = member.session.id;
        session.close_chat(chat)?;
        return Ok(CommandOutput {
            command: "agent.close",
            human: format!("Closed chat {}", names.name(chat)),
            data: json!({"chat": chat}),
        });
    }
    let mut agents: Vec<Agent> = Vec::new();
    let mut chats: Vec<TerminalId> = Vec::new();
    let mut failed: Vec<(AgentId, AppError)> = Vec::new();
    for named in named {
        let id = named.id();
        let closed = match named {
            Named::Chat(member) => session
                .close_chat(member.session.id)
                .map(|()| chats.push(member.session.id)),
            Named::Agent(agent) => session
                .call(Operation::Close(agent))
                .and_then(closed_reply)
                .map(|agent| agents.push(agent)),
        };
        if let Err(error) = closed {
            failed.push((id, error));
        }
    }
    if single {
        if let Some((_, error)) = failed.pop() {
            return Err(error);
        }
        let agent = agents.pop().expect("the one agent closed or failed");
        return Ok(CommandOutput {
            command: "agent.close",
            human: format!("Closed agent {}", names.name(agent.id)),
            data: json!({"agent": agent}),
        });
    }
    let closed: Vec<AgentId> = agents
        .iter()
        .map(|agent| agent.id)
        .chain(chats.iter().map(|chat| AgentId::from_uuid(chat.as_uuid())))
        .collect();
    if !failed.is_empty() {
        let mut error = not_closed(names, &closed, failed);
        if let Some(details) = error.details.as_mut() {
            details["closed"] = json!(agents);
            details["chats"] = json!(chats);
        }
        return Err(error);
    }
    Ok(CommandOutput {
        command: "agent.close",
        human: format!("Closed {}", names.list(closed)),
        data: json!({"agents": agents, "chats": chats}),
    })
}

fn closed_reply(reply: Reply) -> Result<Agent, AppError> {
    match reply {
        Reply::Closed(agent) => Ok(agent),
        _ => Err(AppError::new("agent.close", "Unexpected close response")),
    }
}

/// The error of a close that some of its agents refused, naming those and the
/// ones that did close. `failed` is not empty.
fn not_closed(
    names: Handles,
    closed: &[AgentId],
    mut failed: Vec<(AgentId, AppError)>,
) -> AppError {
    let ids: Vec<AgentId> = failed.iter().map(|(agent, _)| *agent).collect();
    let mut message = format!(
        "Could not close {}: {}",
        names.list(ids.iter().copied()),
        failed
            .iter()
            .map(|(_, error)| error.message.trim_end_matches('.'))
            .collect::<Vec<_>>()
            .join("; ")
    );
    if !closed.is_empty() {
        message.push_str(&format!(". Closed: {}", names.list(closed.iter().copied())));
    }
    let (_, first) = failed.swap_remove(0);
    AppError {
        kind: first.kind,
        message,
        details: Some(json!({ "failed": ids })),
    }
}

/// Closes the caller's agents whose listed interruptions still block work.
/// An error names the agents that closed and those that could not.
fn close_interrupted(session: &mut Session) -> Result<CommandOutput, AppError> {
    let interrupted: Vec<_> = session
        .summaries()?
        .iter()
        .filter(|summary| summary.state == cagents::agent_execution::State::Interrupted)
        .map(|summary| (summary.agent.id, summary.run))
        .collect();
    let handles = session.handles(&[]);
    let mut closed: Vec<Agent> = Vec::with_capacity(interrupted.len());
    let mut failed: Vec<(AgentId, AppError)> = Vec::new();
    for (agent, interrupted) in interrupted {
        match session
            .call(Operation::CloseInterrupted { agent, interrupted })
            .and_then(closed_reply)
        {
            Ok(agent) => closed.push(agent),
            Err(error) => failed.push((agent, error)),
        }
    }
    if !failed.is_empty() {
        let ids: Vec<_> = closed.iter().map(|agent| agent.id).collect();
        let mut error = not_closed(handles, &ids, failed);
        if let Some(details) = error.details.as_mut() {
            details["closed"] = json!(closed);
        }
        return Err(error);
    }
    let human = match closed.as_slice() {
        [] => "No open agent of yours has an interrupted run".to_owned(),
        agents => format!(
            "Closed {} interrupted agent{}: {}",
            agents.len(),
            if agents.len() == 1 { "" } else { "s" },
            handles.list(agents.iter().map(|agent| agent.id))
        ),
    };
    Ok(CommandOutput {
        command: "agent.close",
        human,
        data: json!({ "agents": closed }),
    })
}

/// A refusal for the runs holding agent slots, listing them for a person by
/// the handles and names the caller knows them by, with what frees one.
/// JSON output keeps the daemon's sentence and the structured details.
fn limit_holders(session: &mut Session, mut error: AppError) -> AppError {
    use cagents::agent_execution::concurrency::LimitReached;
    if error.kind != "limit_reached" || !super::human_output() {
        return error;
    }
    let Some(refusal) = LimitReached::recognize(&error.message, true) else {
        return error;
    };
    let ids: Vec<String> = refusal
        .holders
        .iter()
        .map(|holder| holder.agent.to_string())
        .collect();
    let handles = session.handles(&ids);
    let names: std::collections::HashMap<AgentId, String> = session
        .summaries
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter_map(|summary| Some((summary.agent.id, summary.agent.name.clone()?)))
        .collect();
    error.message = limit_message(&refusal, handles, &names);
    error
}

/// A person's account of `refusal`: what is full, which runs hold it, by
/// handle and, for the caller's own agents, name, and what frees a slot.
fn limit_message(
    refusal: &cagents::agent_execution::concurrency::LimitReached,
    handles: Handles,
    names: &std::collections::HashMap<AgentId, String>,
) -> String {
    use cagents::agent_execution::State;
    let program = super::format::program();
    let (running, limit) = (refusal.running, refusal.limit);
    let mut text = format!(
        "Agent limit reached: {running} agent runs are active or unconfirmed, and {limit} may be at once. Nothing was started."
    );
    if !refusal.holders.is_empty() {
        text.push_str("\nYours:");
        for holder in &refusal.holders {
            let handle = handles.name(holder.agent);
            let state = holder.state.key();
            match names.get(&holder.agent) {
                Some(name) => text.push_str(&format!("\n  {handle}  {name}  {state}")),
                None => text.push_str(&format!("\n  {handle}  {state}")),
            }
        }
        let named = refusal.holders.len();
        let yours = refusal.yours.saturating_sub(named);
        if yours > 0 {
            text.push_str(&format!("\n  and {yours} more"));
        }
        let others = running.saturating_sub(refusal.yours.max(named));
        if others > 0 {
            text.push_str(&format!("\n  and {others} held by other callers"));
        }
        text.push_str(&format!(
            "\nRetry once one finishes (`{program} agent wait AGENT`), or close one you no longer need (`{program} agent close AGENT`)."
        ));
    } else {
        text.push_str("\nRetry once a run finishes.");
    }
    let named_interrupted = refusal
        .holders
        .iter()
        .filter(|holder| holder.state == State::Interrupted)
        .count();
    let exact_yours = refusal.yours == refusal.holders.len();
    let all_yours = refusal.running <= refusal.yours;
    let your_interrupted = if !exact_yours && all_yours {
        refusal.interrupted
    } else {
        named_interrupted
    };
    if your_interrupted > 0 {
        text.push_str(&format!(
            " Use `{program} agent close --interrupted` to close your interrupted agents, or go on with one, in the slot it holds, with `{program} agent send AGENT PROMPT`."
        ));
    }
    if refusal.interrupted > your_interrupted {
        let occupancy = cagents::agent_execution::concurrency::SlotOccupancy {
            running: refusal.running,
            limit: refusal.limit,
            interrupted: refusal.interrupted,
            your_interrupted,
        };
        let note = if exact_yours || all_yours {
            slot_wait_note(Some(occupancy))
        } else {
            occupancy.interrupted_note()
        };
        if let Some(note) = note {
            text.push('\n');
            text.push_str(&note);
        }
    }
    text
}

/// `error` with the key that makes retrying its submission safe, when a
/// retry could still start the work.
fn with_retry_key(mut error: AppError, key: &str) -> AppError {
    // A run that ended has spent its key: retrying reports the same end. One
    // that stopped nothing still waits to go.
    if ended_run(&error) || error.kind == "limit_reached" {
        return error;
    }
    if let Some(run) = waiting_run(&error) {
        with_detail(&mut error, "run", json!(run));
        return error;
    }
    if !refused(&error) {
        error.message = format!(
            "{}; retry with --idempotency-key {key} to avoid starting the work twice",
            error.message.trim_end_matches('.')
        );
    }
    with_detail(&mut error, "idempotency_key", json!(key));
    error
}

/// Whether the daemon judged the request and turned it down, as for a name in
/// use or a closed agent. One it had accepted, whose run still waits, says so.
fn refused(error: &AppError) -> bool {
    let detail = |name| error.details.as_ref().and_then(|details| details.get(name));
    detail("code") == Some(&json!(ProtocolErrorCode::InvalidRequest))
        && detail("retryable") == Some(&json!(false))
        && !error.message.contains(" has not started: ")
}

fn with_detail(error: &mut AppError, name: &str, value: Value) {
    let mut details = match error.details.take() {
        Some(Value::Object(details)) => details,
        _ => serde_json::Map::new(),
    };
    details.insert(name.into(), value);
    error.details = Some(Value::Object(details));
}

/// The run of an interrupting follow-up that the daemon reports as accepted
/// though it stopped nothing.
fn waiting_run(error: &AppError) -> Option<RunId> {
    let before = error
        .message
        .strip_suffix(cagents::agent_execution::WAITS_NEXT)?;
    before.split_whitespace().next_back()?.parse().ok()
}

/// Whether the daemon reports the run a follow-up was accepted as having
/// ended, sent or not, so its key can no longer start it.
fn ended_run(error: &AppError) -> bool {
    use cagents::agent_execution::{ENDED, NOT_SENT, OUTCOME_UNKNOWN};
    [NOT_SENT, OUTCOME_UNKNOWN, ENDED]
        .iter()
        .any(|prefix| error.message.starts_with(prefix))
}

/// How an acceptance line reports whether dispatch started or waits.
fn start_phrase(start: &cagents::agent_execution::Start, run: &Run, handles: Handles) -> String {
    use cagents::agent_execution::Start;
    match start {
        Start::Sent { resumed: false } => "; sending it to the agent".into(),
        Start::Sent { resumed: true } => "; reopened the agent's chat to send it".into(),
        // The daemon holds prompts for a confirmed update without saying so;
        // this computer's update is the one it holds them for.
        Start::Queued { behind: None }
            if cagents::device::selected().is_none() && cagents::instance::update_drains() =>
        {
            "; a cagents update holds it, unsent, until the update ends, then it starts".into()
        }
        Start::Queued { behind: None } if waits_for_slot(start, run) => {
            "; no agent slot is free, so it waits, unsent, and starts once one is".into()
        }
        Start::Queued { behind: Some(run) } => format!(
            "; it waits, unsent, until run {} ends, then starts",
            handles.name(*run)
        ),
        // A turn no run started, or a usage limit.
        Start::Queued { behind: None } => {
            "; it waits, unsent, and starts once the agent can take it".into()
        }
    }
}

/// Whether an accepted run waits for an agent slot, so nothing of its agent's
/// is what it waits for.
fn waits_for_slot(start: &cagents::agent_execution::Start, run: &Run) -> bool {
    use cagents::agent_execution::{Start, WAITS_FOR_SLOT};
    *start == Start::Queued { behind: None }
        && run.result.diagnostic.as_deref() == Some(WAITS_FOR_SLOT)
}

/// Explains when interrupted runs hold agent slots (the caller's own, other
/// sessions', or both). Returns `None` when none are interrupted or occupancy
/// is unavailable.
fn slot_wait_note(
    occupancy: Option<cagents::agent_execution::concurrency::SlotOccupancy>,
) -> Option<String> {
    let occupancy = occupancy?;
    if occupancy.interrupted == 0 {
        return None;
    }
    let yours = occupancy.your_interrupted;
    let others = occupancy.other_interrupted();
    let (count, verb, run_noun) = if occupancy.interrupted == 1 {
        ("1".to_owned(), "is", "an interrupted run")
    } else {
        (occupancy.interrupted.to_string(), "are", "interrupted runs")
    };
    Some(match (yours, others) {
        (0, _) => {
            let where_phrase = if occupancy.interrupted == 1 {
                "in another session"
            } else {
                "in other sessions"
            };
            format!(
                "{count} of {} agent slots {verb} held by {run_noun} {where_phrase}. Interrupted runs keep their slots until their owner acknowledges them or closes those agents.",
                occupancy.limit
            )
        }
        (_, 0) => format!(
            "{count} of {} agent slots {verb} held by {run_noun} of yours. Interrupted runs keep their slots until acknowledged or their agents are closed.",
            occupancy.limit
        ),
        (yours, others) => format!(
            "{count} of {} agent slots {verb} held by {run_noun} ({yours} yours, {others} in other sessions). Interrupted runs keep their slots until acknowledged or their agents are closed.",
            occupancy.limit
        ),
    })
}

/// What shows and frees the slots a run waits for. An interrupted run whose
/// process may still be running keeps its slot until its owner says so, so
/// waiting frees none of those.
fn slot_steps(
    program: &str,
    summaries: &[Summary],
    occupancy: Option<cagents::agent_execution::concurrency::SlotOccupancy>,
) -> Vec<(String, &'static str)> {
    let mut steps = vec![(
        format!("{program} agent list"),
        "shows your agents and their runs",
    )];
    let has_own_interrupted = occupancy.is_some_and(|slots| slots.your_interrupted > 0)
        || summaries
            .iter()
            .any(|summary| summary.state == State::Interrupted);
    if has_own_interrupted {
        steps.push((
            format!("{program} agent close --interrupted"),
            "closes your interrupted agents, which can keep slots until then",
        ));
    }
    if occupancy.is_some_and(|slots| slots.other_interrupted() > 0) {
        steps.push((
            format!("{program} ls"),
            "shows open sessions across cagents",
        ));
    }
    steps
}

/// Reports an acceptance, after waiting on its run when asked to. A
/// follow-up for an existing agent says whether `interrupt` is to stop its
/// current work, and is reported with whether it was sent now.
fn submitted(
    session: &mut Session,
    command: &'static str,
    request: Submit,
    interrupt: bool,
    acknowledge_interrupted: Option<RunId>,
    wait: WaitArgs,
    show: ShowArgs,
) -> Result<CommandOutput, AppError> {
    let key = submission_key(&request)?;
    let operation = |request| match acknowledge_interrupted {
        Some(interrupted) => Operation::ContinueInterrupted {
            request,
            interrupted,
        },
        None => Operation::Prompt { request, interrupt },
    };
    let (reply, retried) = session
        .submit(|client, authority| client.agent(authority, operation(request.clone())))
        .map_err(|error| with_retry_key(limit_holders(session, error), &key))?;
    let (accepted, start) = match reply {
        Reply::Accepted(accepted) => (accepted, None),
        Reply::Prompted { accepted, start } => (accepted, Some(start)),
        _ => return Err(AppError::new(command, "Unexpected submit response")),
    };
    acceptance(
        session, command, accepted, start, interrupt, retried, key, wait, show,
    )
}

/// Starts a new agent on what `request` names and, for the rest, the
/// defaults the person set for new chats. Says what stood in for one that is
/// gone.
fn spawned(
    session: &mut Session,
    request: Submit,
    wait: WaitArgs,
    show: ShowArgs,
) -> Result<(CommandOutput, Vec<String>), AppError> {
    use cagents::agent_execution::Start;
    let key = submission_key(&request)?;
    let (started, retried) = session
        .submit(|client, authority| client.start_agent(authority, request.clone()))
        .map_err(|error| with_retry_key(limit_holders(session, error), &key))?;
    // A new agent's prompt goes as soon as it runs, unless it waits for a slot.
    let start = Some(Start::Queued { behind: None })
        .filter(|start| waits_for_slot(start, &started.accepted.run));
    let output = acceptance(
        session,
        "agent.spawn",
        started.accepted,
        start,
        false,
        retried,
        key,
        wait,
        show,
    )?;
    Ok((output, started.replaced))
}

/// The key of a request checked before anything is sent. Whether a failed
/// submission was accepted is unknown, so the key that makes retrying it
/// safe goes with the error.
fn submission_key(request: &Submit) -> Result<String, AppError> {
    request
        .validate_client()
        .map_err(|e| AppError::new("agent_request", e))?;
    Ok(request.idempotency_key.clone())
}

/// What a submission the daemon accepted prints, once its run settles where
/// `wait` asks for that. One that `interrupts` can go ahead of others that
/// wait, so what waits for it names the run whole: its agent's handle and a
/// prefix both stand for the last of them.
#[allow(clippy::too_many_arguments)]
fn acceptance(
    session: &mut Session,
    command: &'static str,
    mut accepted: Accepted,
    start: Option<cagents::agent_execution::Start>,
    interrupts: bool,
    retried: bool,
    key: String,
    wait: WaitArgs,
    show: ShowArgs,
) -> Result<CommandOutput, AppError> {
    let device = cagents::device::selected()
        .map(|device| device.name.as_str())
        .unwrap_or("local");
    qualify_run_diagnostic(&mut accepted.run);
    let handles = session.handles(&[accepted.agent.id.to_string(), accepted.run.id.to_string()]);
    let program = super::format::program();
    let mut human = format!(
        "{} agent {} run {}",
        // The retry finds the work this invocation's lost attempt accepted.
        if accepted.created || retried {
            "Accepted"
        } else {
            "Already accepted"
        },
        handles.name(accepted.agent.id),
        handles.name(accepted.run.id)
    );
    if let Some(start) = &start {
        human.push_str(&start_phrase(start, &accepted.run, handles));
    }
    let mut steps = run_steps(
        &program,
        &handles.name(accepted.agent.id),
        &accepted.agent,
        accepted.run.state,
    );
    if matches!(
        start,
        Some(cagents::agent_execution::Start::Queued { behind: Some(_) })
    ) && !interrupts
    {
        steps.push((
            format!("{program} send {} MESSAGE", handles.name(accepted.agent.id)),
            "usually reaches it during this turn, for anything new; the prompt above still runs, so don't repeat it",
        ));
    }
    if interrupts && !accepted.run.state.is_terminal() {
        steps.push((
            format!("{program} agent wait {}", accepted.run.id),
            "waits for this prompt, whatever waits behind it",
        ));
    }
    let waits_slot = start
        .as_ref()
        .is_some_and(|start| waits_for_slot(start, &accepted.run));
    let occupancy = waits_slot.then(|| session.slot_occupancy()).flatten();
    let waits = super::human_output() && waits_slot;
    if waits {
        if interrupts {
            human.push_str(". Nothing was stopped");
        }
        if let Some(note) = slot_wait_note(occupancy) {
            human.push('\n');
            human.push_str(&note);
        }
        // Without the list the first step still shows it.
        steps.extend(slot_steps(
            &program,
            session.summaries().unwrap_or_default(),
            occupancy,
        ));
    }
    if !steps.is_empty() {
        human.push('\n');
        human.push_str(&super::format::hint(&steps));
    }
    if wait.wait && waits {
        // The wait's own output replaces this once the run has ended.
        eprintln!("{human}");
    }
    let mut data = json!({
        "agent": accepted.agent,
        "run": accepted.run,
        "start": start,
        "created": accepted.created,
        // Whether this invocation resubmitted after losing the daemon's
        // answer. A retry reports `created: false` even when its own lost
        // attempt created the work.
        "retried": retried,
        "idempotency_key": key,
    });
    if let Some(slots) = occupancy {
        data["slots"] = json!(slots);
    }
    if wait.wait {
        let waited = session
            .wait(&[WaitTarget::Run(accepted.run.id)], false, wait.timeout)
            .map_err(|error| accepted_wait_error(error, &accepted, &key, device))?;
        data["ended_by"] = json!(waited.ended_by());
        let Waited {
            mut statuses,
            timed_out,
            messages,
        } = waited;
        let status = statuses.pop().unwrap_or_else(|| ObservedStatus {
            agent: accepted.agent.clone(),
            run: accepted.run.clone(),
            state: accepted.run.state,
        });
        human = status.lines(timed_out, show, handles, true);
        let ObservedStatus { agent, run, .. } = status;
        human.push_str(&arrived_lines(&messages));
        let steps = arrived_steps(
            &program,
            &messages,
            format!("{program} agent wait {}", run.id),
        );
        if !steps.is_empty() {
            human.push_str("\n\n");
            human.push_str(&super::format::hint(&steps));
        }
        data["agent"] = json!(agent);
        data["run"] = json!(run);
        data["timed_out"] = json!(timed_out);
        data["outcome"] = json!(wait_outcome(
            &[run.state],
            false,
            timed_out,
            !messages.is_empty(),
        ));
        if !messages.is_empty() {
            data["messages"] = json!(messages);
        }
    }
    // A run that settled says what stops its provider now, and the account
    // when it needs attention.
    let members = session.members(&[accepted.agent.id]);
    let member = member_of(&members, accepted.agent.id);
    let now = super::sessions::now_ms();
    if wait.wait {
        human = with_standing(human, member, accepted.agent.spec.model.as_deref(), now);
    }
    standing_json(&mut data, member, now);
    Ok(CommandOutput {
        command,
        data,
        human,
    })
}

/// The listed session of `agent`.
fn member_of(members: &[Member], agent: AgentId) -> Option<&Member> {
    members.iter().find(|member| {
        member
            .session
            .delegation
            .as_ref()
            .is_some_and(|delegation| delegation.agent == agent)
    })
}

/// Whether a send whose recipient's cache read `before` as cold woke it:
/// unless the run it waited for left that same cache in place, as one that
/// failed before reaching the provider does, which its standing in `after`
/// already reports.
fn woke(after: Option<&Value>, before: &Value) -> bool {
    after.is_none_or(|after| after["cache"]["expires_at"] != before["expires_at"])
}

/// A status with what stops the agent's provider, what the agent left
/// running, the account it runs on
/// when that account could change what the caller does next, and whether
/// its prompt cache has likely expired, as of `now`, after its first line,
/// which readers of the output parse. Status and wait run in loops, so an
/// account with ordinary allowance left goes unsaid; `--json` and `ls`
/// still name it.
fn with_standing(lines: String, member: Option<&Member>, model: Option<&str>, now: u64) -> String {
    with_standing_once(lines, member, model, now, &mut Vec::new())
}

/// [`with_standing`] for one of several runs printed together, naming each
/// account at most once among them: `named` holds the accounts already
/// named.
fn with_standing_once(
    lines: String,
    member: Option<&Member>,
    model: Option<&str>,
    now: u64,
    named: &mut Vec<cagents::account::AccountId>,
) -> String {
    let Some(member) = member else {
        return lines;
    };
    let mut standing = String::new();
    if let Some(line) = provider_line(member) {
        standing.push('\n');
        standing.push_str(line);
    }
    // As in `ls`, a limit goes before what was left running.
    if member.limit.is_none()
        && let Some(left) = super::sessions::left_going(member, now)
    {
        standing.push('\n');
        standing.push_str(&left);
    }
    if let Some(limit) = &member.limit {
        standing.push_str(&format!(
            "\nStopped by a usage limit: {}",
            super::sessions::limit_phrase(limit, now)
        ));
        // Its daemon holds such a run rather than end it, and says so of one
        // that usage alone doesn't bring back. Avoid duplicating a wait line
        // when the run's diagnostic already states why it waits.
        let says_wait = lines.contains(cagents::agent_execution::WAITS_FOR_NEWER)
            || lines.lines().skip(1).any(|line| {
                line.starts_with("Waiting ") || line.starts_with("Queued behind an earlier run")
            });
        if !says_wait
            && member
                .session
                .delegation
                .as_ref()
                .and_then(|delegation| delegation.run_state)
                .is_some_and(|state| !state.wait_ready())
        {
            standing.push_str("\nThe run goes on by itself once there is usage again");
        }
    }
    let provider = member.session.provider;
    if let Some(account) = member
        .account
        .as_ref()
        .filter(|account| {
            member.limit.is_some() || account_needs_attention(account, provider, model)
        })
        .filter(|account| !named.contains(&account.id))
    {
        named.push(account.id.clone());
        standing.push_str(&format!(
            "\nAccount {}",
            super::sessions::account_phrase_for_model(account, provider, model, now)
        ));
    }
    if let Some(tokens) = member.cold_context(now) {
        standing.push_str(&format!(
            "\nPrompt cache likely expired: a message makes its provider read all {} tokens of its context again",
            super::sessions::token_count(tokens)
        ));
    }
    match lines.split_once('\n') {
        Some((head, rest)) => format!("{head}{standing}\n{rest}"),
        None => format!("{lines}{standing}"),
    }
}

/// What the agent's provider is doing, where neither its run's state nor the
/// limit said beside it tells.
fn provider_line(member: &Member) -> Option<&'static str> {
    use cagents::{
        agent::standing::{Failure, Standing},
        agent_execution::directory::Shown,
    };
    if member.standing == Some(Standing::NotConnected) && !member.exited {
        return Some("The provider can't be reached. It may still be working.");
    }
    // Its provider knows nothing of what it asked to save or schedule.
    if member.standing == Some(Standing::Approval)
        && !member.session.state.waits_on_user()
        && !member.exited
    {
        return Some(
            "It asked to save or schedule something, which waits for the person's approval in the cagents window.",
        );
    }
    let run_failed = member
        .session
        .delegation
        .as_ref()
        .is_some_and(|delegation| delegation.run_state == Some(State::Failed));
    match member.shown()? {
        Shown::Starting => Some("The provider is starting."),
        Shown::Stopping => Some("It was told to stop, and its turn hasn't ended yet."),
        // One that was cut off or crashed is told of with what it lost.
        Shown::Failed(Failure::Failed) if !run_failed => {
            Some("The agent failed and hasn't been tried again.")
        }
        _ => None,
    }
}

/// Whether an account's standing is worth a line in a run's status: its main
/// allowance for this agent's models is past the warning mark or used up, it
/// needs a new sign-in, or its provider still refuses it beyond what its
/// meters explain. Neither a special allowance nor a shorter limit alone warns
/// an agent whose main week is healthy, and a reading that is merely old is
/// still believed.
fn account_needs_attention(
    account: &cagents::agent_execution::directory::SessionAccount,
    provider: Option<cagents::agent::Provider>,
    model: Option<&str>,
) -> bool {
    let focus = provider.map_or(cagents::account::AllowanceFocus::Main, |provider| {
        cagents::account::AllowanceFocus::for_model(provider, model)
    });
    account.standing().is_some() && account.summary(focus).needs_attention
}

/// The agent's usage limit, account and what it left running, as
/// `sessions --json` reports them, and its prompt cache where a message would
/// find it cold.
fn standing_json(data: &mut Value, member: Option<&Member>, now: u64) {
    data["limit"] = json!(member.and_then(|member| member.limit.as_ref()));
    data["account"] = json!(member.and_then(|member| member.account.as_ref()));
    if let Some(standing) = member.and_then(|member| member.standing) {
        data["standing"] = json!(standing.name());
    }
    if let Some(left) = member.and_then(|member| super::sessions::left_going(member, now)) {
        data["background"] = json!(left);
    }
    if let Some(member) = member.filter(|member| member.cold_context(now).is_some()) {
        data["cache"] = super::sessions::cache_json(member, now, super::fields::Detail::Sparse);
    }
}

/// A failed observation must not hide work the daemon already accepted.
fn accepted_wait_error(
    mut error: AppError,
    accepted: &Accepted,
    key: &str,
    device: &str,
) -> AppError {
    let mut details = match error.details.take() {
        Some(Value::Object(details)) => details,
        Some(cause) => serde_json::Map::from_iter([("cause_details".into(), cause)]),
        None => serde_json::Map::new(),
    };
    details.insert(
        "acceptance".into(),
        json!({
            "agent": accepted.agent,
            "run": accepted.run,
            "created": accepted.created,
            "idempotency_key": key,
            "device": device,
        }),
    );
    error.details = Some(Value::Object(details));
    error.message = format!(
        "{}{WORK_ACCEPTED}{} run {} with idempotency key {key:?}; recover with cagents --device={device} agent wait {}; repeat the submission only with the same idempotency key",
        error.message, accepted.agent.id, accepted.run.id, accepted.run.id
    );
    error
}

pub(super) fn run_outcome(state: cagents::agent_execution::State) -> WaitOutcome {
    use cagents::agent_execution::State;
    match state {
        State::Succeeded => WaitOutcome::Succeeded,
        State::Failed | State::Cancelled | State::Interrupted => WaitOutcome::Failed,
        State::Waiting => WaitOutcome::Waiting,
        State::Accepted | State::Running => WaitOutcome::Pending,
    }
}

fn wait_outcome(
    states: &[cagents::agent_execution::State],
    any: bool,
    timed_out: bool,
    messages: bool,
) -> WaitOutcome {
    if any && !timed_out && !messages {
        return states
            .iter()
            .copied()
            .find(|state| state.wait_ready())
            .map(run_outcome)
            .unwrap_or(WaitOutcome::TimedOut);
    }
    let outcomes: Vec<_> = states.iter().copied().map(run_outcome).collect();
    if outcomes.contains(&WaitOutcome::Failed) {
        WaitOutcome::Failed
    } else if messages || outcomes.contains(&WaitOutcome::Waiting) {
        WaitOutcome::Waiting
    } else if timed_out || outcomes.contains(&WaitOutcome::Pending) {
        WaitOutcome::TimedOut
    } else {
        WaitOutcome::Succeeded
    }
}

fn wait_data(statuses: &[ObservedStatus], any: bool, timed_out: bool, ended_by: &str) -> Value {
    let states = statuses
        .iter()
        .map(|status| status.state)
        .collect::<Vec<_>>();
    let results: Vec<_> = statuses
        .iter()
        .map(|status| {
            let mut result = status.data();
            result["outcome"] = json!(if timed_out && !status.state.wait_ready() {
                WaitOutcome::TimedOut
            } else {
                run_outcome(status.state)
            });
            result
        })
        .collect();
    json!({
        "results": results,
        "timed_out": timed_out,
        "ended_by": ended_by,
        "outcome": wait_outcome(&states, any, timed_out, ended_by == "messages"),
    })
}

/// Adds to each result of a wait what its agent left running.
fn results_background(data: &mut Value, statuses: &[ObservedStatus], members: &[Member], now: u64) {
    for (index, status) in statuses.iter().enumerate() {
        if let Some(left) = member_of(members, status.agent.id)
            .and_then(|member| super::sessions::left_going(member, now))
        {
            data["results"][index]["background"] = json!(left);
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct ObservedStatus {
    agent: Agent,
    run: Run,
    state: State,
}

impl ObservedStatus {
    /// Takes the state of the agent's live turn, if that isn't this run's own:
    /// this run is over, or waits behind it. The listing names the newest run,
    /// which can have been queued since.
    fn observe_turn(&mut self, summary: Option<&Summary>) {
        self.state = self.run.state;
        if !self.agent.closed
            && self.run.state != State::Interrupted
            && let Some(summary) = summary
            && (summary.run == self.run.id
                || self.run.state == State::Accepted
                || self.run.state.is_terminal())
            && matches!(summary.state, State::Running | State::Waiting)
        {
            self.state = summary.state;
        }
    }

    fn data(&self) -> Value {
        let mut data = json!({"agent": self.agent, "run": self.run});
        if self.state != self.run.state {
            data["state"] = json!(self.state);
        }
        data
    }
}

fn status_reply(reply: Reply) -> Result<ObservedStatus, AppError> {
    let Reply::Status { agent, mut run } = reply else {
        return Err(AppError::new("agent.status", "Unexpected status response"));
    };
    qualify_run_diagnostic(&mut run);
    let state = run.state;
    Ok(ObservedStatus { agent, run, state })
}

fn qualify_run_diagnostic(run: &mut Run) {
    if let Some(diagnostic) = &mut run.result.diagnostic {
        super::format::qualify_diagnostic(diagnostic);
    }
}

fn requests_reply(reply: Reply) -> Result<Vec<cagents::chat::Request>, AppError> {
    match reply {
        Reply::Requests(requests) => Ok(requests),
        _ => Err(AppError::new(
            "agent.requests",
            "Unexpected requests response",
        )),
    }
}

/// The messages that ended a wait early, and how to go on: answer them,
/// then wait `again`.
/// What follows messages that ended a wait: answering one, or `again`.
fn arrived_steps(
    program: &str,
    messages: &[cagents::agent_execution::mailbox::Message],
    again: String,
) -> Vec<(String, &'static str)> {
    if messages.is_empty() {
        return Vec::new();
    }
    vec![
        super::messages::reply_step(program, messages),
        (again, "waits again"),
    ]
}

pub(super) fn arrived_lines(messages: &[cagents::agent_execution::mailbox::Message]) -> String {
    if messages.is_empty() {
        return String::new();
    }
    let mut lines = vec![format!("\n\n{ARRIVED}")];
    lines.extend(messages.iter().map(super::messages::message_lines));
    lines.join("\n\n")
}

impl ObservedStatus {
    fn lines(&self, timed_out: bool, show: ShowArgs, handles: Handles, hint: bool) -> String {
        let Self { agent, run, state } = self;
        let agent_name = handles.name(agent.id);
        let run_name = handles.name(run.id);
        let provider = agent.spec.provider.executable();
        let mut lines = format!(
            "agent {agent_name} ({provider}) run {run_name} {:?}",
            run.state
        );
        if run.state == State::Failed
            && let Some(exit) = run
                .result
                .diagnostic
                .as_deref()
                .and_then(ProviderExit::said_in)
        {
            lines.push_str(&format!(" ({exit})"));
        }
        if timed_out {
            lines.push_str(" (wait timed out)");
        }
        if *state != run.state {
            lines.push_str(if *state == State::Waiting {
                "\nThe provider is waiting for input on its current turn."
            } else {
                "\nThe provider is working."
            });
        }
        if let Some(diagnostic) = &run.result.diagnostic {
            lines.push('\n');
            lines.push_str(diagnostic);
        }
        if hint {
            let steps = run_steps(&super::format::program(), &agent_name, agent, *state);
            if !steps.is_empty() {
                lines.push('\n');
                lines.push_str(&super::format::hint(&steps));
            }
        }
        if !run.result.text.trim().is_empty() {
            lines.push_str("\n\n");
            lines.push_str(&show.result(&run.result.text));
            if run.result.truncated {
                lines.push_str("\n(result truncated by the background service)");
            }
        }
        lines
    }
}

/// What to run next for an agent whose latest run is in `state`, when that
/// is not obvious: what it asks while it waits for input, and its
/// conversation once it failed or stopped. A working run is waited on and a
/// finished one followed up, as every caller knows, and these commands run in
/// loops, so they print nothing for those.
fn run_steps(
    program: &str,
    name: &str,
    agent: &Agent,
    state: cagents::agent_execution::State,
) -> Vec<(String, &'static str)> {
    use cagents::agent_execution::State;
    match state {
        State::Waiting => vec![(
            format!("{program} agent requests {name}"),
            "lists what it asks",
        )],
        // Omp conversations cannot be read back yet, and an agent that never
        // started a session has no conversation to read.
        State::Failed | State::Cancelled | State::Interrupted
            if agent.session.is_some() && agent.spec.provider != cagents::agent::Provider::Omp =>
        {
            vec![(format!("{program} transcript {name}"), "reads its chat")]
        }
        _ => Vec::new(),
    }
}

/// The steps for several runs, each once: naming its agent when only one
/// run calls for it, and `AGENT` when several do.
fn runs_steps(
    program: &str,
    statuses: &[ObservedStatus],
    handles: Handles,
) -> Vec<(String, &'static str)> {
    // A placeholder no handle contains marks where each step names its agent.
    const MARK: &str = "\u{0}";
    let mut steps: Vec<(String, &'static str, Vec<String>)> = Vec::new();
    for ObservedStatus { agent, state, .. } in statuses {
        let name = handles.name(agent.id);
        for (template, does) in run_steps(program, MARK, agent, *state) {
            match steps.iter_mut().find(|(known, _, _)| *known == template) {
                Some((_, _, agents)) if !agents.contains(&name) => agents.push(name.clone()),
                Some(_) => {}
                None => steps.push((template, does, vec![name.clone()])),
            }
        }
    }
    steps
        .into_iter()
        .map(|(template, does, agents)| {
            let agent = match agents.as_slice() {
                [only] => only.as_str(),
                _ => "AGENT",
            };
            (template.replace(MARK, agent), does)
        })
        .collect()
}

/// Everything the agent waits for: its provider's `requests`, and the one it
/// `saved`, which only the window can decide.
fn asks_lines(
    agent: AgentId,
    requests: &[cagents::chat::Request],
    saved: Option<&str>,
    handles: Handles,
    asked_at: &BTreeMap<String, u64>,
    now_ms: u64,
) -> String {
    let Some(saved) = saved else {
        return requests_lines_at(agent, requests, handles, asked_at, now_ms);
    };
    let saved = printable_lines(&format!(
        "waits for the person's approval: {saved}\n  They decide it with Review request in its chat, in the cagents window on its computer"
    ));
    if requests.is_empty() {
        saved
    } else {
        format!(
            "{saved}\n{}",
            requests_lines_at(agent, requests, handles, asked_at, now_ms)
        )
    }
}

/// Matches `requests` against daemon-reported request observation times,
/// preferring an exact `(chat_id, request.id)` lookup when `chat_id` is known
/// and falling back to a unique `request.id` match otherwise.
fn request_asked_at_for(
    requests: &[cagents::chat::Request],
    times: &BTreeMap<(TerminalId, String), u64>,
    chat_id: Option<TerminalId>,
) -> BTreeMap<String, u64> {
    let mut matched = BTreeMap::new();
    for request in requests {
        let found = chat_id
            .and_then(|chat_id| times.get(&(chat_id, request.id.clone())).copied())
            .or_else(|| {
                let mut matches = times
                    .iter()
                    .filter(|((_, id), _)| id.as_str() == request.id.as_str())
                    .map(|(_, &at)| at);
                let first = matches.next()?;
                matches.next().is_none().then_some(first)
            });
        if let Some(at) = found {
            matched.insert(request.id.clone(), at);
        }
    }
    matched
}

/// Serializes `requests` as JSON, adding `"asked_at_ms"` to each object only
/// when its first-observed timestamp is known.
fn requests_json(
    requests: &[cagents::chat::Request],
    asked_at: &BTreeMap<String, u64>,
) -> Vec<Value> {
    requests
        .iter()
        .map(|request| {
            let mut value = json!(request);
            if let Some(&ms) = asked_at.get(&request.id)
                && let Some(object) = value.as_object_mut()
            {
                object.insert("asked_at_ms".into(), json!(ms));
            }
            value
        })
        .collect()
}

#[cfg(test)]
fn requests_lines(agent: AgentId, requests: &[cagents::chat::Request], handles: Handles) -> String {
    requests_lines_at(agent, requests, handles, &BTreeMap::new(), 0)
}

fn requests_lines_at(
    agent: AgentId,
    requests: &[cagents::chat::Request],
    handles: Handles,
    asked_at: &BTreeMap<String, u64>,
    now_ms: u64,
) -> String {
    if requests.is_empty() {
        return format!("Agent {} is not waiting on anything", handles.name(agent));
    }
    let mut lines = Vec::new();
    for request in requests {
        match asked_at.get(&request.id).copied() {
            Some(since_ms) => lines.push(format!(
                "request {}: {} (waiting {})",
                request.id,
                request.title,
                super::format::elapsed(since_ms, now_ms),
            )),
            None => lines.push(format!("request {}: {}", request.id, request.title)),
        }
        // A description, such as a plan, may run to many lines.
        lines.extend(
            request
                .description
                .trim()
                .lines()
                .map(|line| format!("  {line}").trim_end().to_owned()),
        );
        if request.actions.is_empty() {
            lines.push("  actions: (none accepted here)".into());
        } else {
            lines.push("  actions:".into());
            for action in &request.actions {
                // What each does, where it says more than its ID.
                lines.push(choice_line(action));
            }
        }
        for (field, key, used_label) in request.displayed_field_keys() {
            // Without an answer to give, a field only says what is asked.
            let (mut line, detail) = if request.actions.is_empty() {
                ("  asks:".to_owned(), field_detail(field, "", false))
            } else {
                // A key beginning with '-' needs '=' so clap does not see another flag.
                let flag_separator = if key.starts_with('-') { '=' } else { ' ' };
                (
                    format!("  --field{flag_separator}{}", field_flag_value(key)),
                    field_detail(field, key, used_label),
                )
            };
            if !detail.is_empty() {
                line.push_str("  ");
                line.push_str(&detail);
            }
            let detailed_choices = field
                .choices
                .iter()
                .any(|choice| !choice_said(choice).is_empty());
            if detailed_choices {
                match (!field.choices_only, field.multiple) {
                    (true, true) => line.push_str(" (or an answer of your own; repeatable)"),
                    (true, false) => line.push_str(" (or an answer of your own)"),
                    (false, true) => line.push_str(" (repeatable)"),
                    (false, false) => {}
                }
            } else if !field.choices.is_empty() {
                let choices: Vec<_> = field.choices.iter().map(|c| c.id.as_str()).collect();
                line.push_str(" (one of ");
                line.push_str(&choices.join(", "));
                if !field.choices_only {
                    line.push_str(", or an answer of your own");
                }
                line.push_str(if field.multiple { "; repeatable)" } else { ")" });
            }
            if field.secret {
                line.push_str(" (secret, and this command shows what you type)");
            }
            lines.push(line);
            if detailed_choices {
                for choice in &field.choices {
                    lines.push(choice_line(choice));
                }
            }
        }
    }
    // One this caller has no answer to give says so in its description.
    let answerable: Vec<_> = requests
        .iter()
        .filter(|request| !request.actions.is_empty())
        .collect();
    let request = match answerable.as_slice() {
        [] => return printable_lines(&lines.join("\n")),
        [only] => super::format::shell_word(&only.id),
        _ => "REQUEST".into(),
    };
    let fields = if answerable.iter().any(|request| !request.fields.is_empty()) {
        " --field FIELD=VALUE"
    } else {
        ""
    };
    lines.push(super::format::hint(&[(
        format!(
            "{} agent answer {} {request} ACTION{fields}",
            super::format::program(),
            handles.name(agent)
        ),
        "answers it",
    )]));
    printable_lines(&lines.join("\n"))
}

/// `--field` argument placeholder for `key`, shell-quoted when `key` contains
/// spaces or shell metacharacters so pasting it into a shell keeps it one word.
fn field_flag_value(key: &str) -> String {
    if cagents::process::shell_quote(key) == key {
        format!("{key}=…")
    } else {
        cagents::process::shell_quote(&format!("{key}=…"))
    }
}

/// A field's label and description, omitting duplicates of the shown key or
/// label and separating an unpunctuated label from its description with `: `.
fn field_detail(field: &cagents::chat::Field, shown: &str, used_label: bool) -> String {
    let details: [&str; 2] = if used_label {
        let description = field.description.trim();
        if description.is_empty() {
            [field.id.trim(), ""]
        } else {
            [description, ""]
        }
    } else {
        [field.label.trim(), field.description.trim()]
    };
    let shown = shown.trim();
    let mut out = String::new();
    let mut prev: Option<&str> = None;
    for text in details {
        if text.is_empty()
            || text == shown
            || prev.is_some_and(|seen| text.eq_ignore_ascii_case(seen))
        {
            continue;
        }
        if let Some(seen) = prev {
            if seen.ends_with(['.', '?', '!', ':']) {
                out.push(' ');
            } else {
                out.push_str(": ");
            }
        }
        out.push_str(text);
        prev = Some(text);
    }
    out
}

/// What a choice's label and description add beyond its ID.
fn choice_said(choice: &cagents::chat::Choice) -> Vec<&str> {
    let mut said: Vec<&str> = Vec::new();
    for text in [choice.label.trim(), choice.description.trim()] {
        if !text.is_empty()
            && !text.eq_ignore_ascii_case(&choice.id)
            && !said.iter().any(|&seen| text.eq_ignore_ascii_case(seen))
        {
            said.push(text);
        }
    }
    said
}

/// One indented action or field choice, with any label or description beyond
/// its ID.
fn choice_line(choice: &cagents::chat::Choice) -> String {
    let said = choice_said(choice);
    if said.is_empty() {
        format!("    {}", choice.id)
    } else {
        format!("    {}  {}", choice.id, said.join(": "))
    }
}

/// Says which prompt was answered, by its title where that is known.
fn answered_line(title: Option<&str>, request: &str, action: &str) -> String {
    match title.map(str::trim).filter(|title| !title.is_empty()) {
        Some(title) => format!("Answered \"{}\" with {action}", printable(title)),
        None => format!("Answered {request} with {action}"),
    }
}

/// A refused answer to `agent`, saying how to read what it asks now when the
/// prompt it was for is gone.
fn unanswered(mut error: AppError, agent: &str) -> AppError {
    if error.message.contains(cagents::chat::PROMPT_GONE) {
        error.message.push_str("\n\n");
        error.message.push_str(&super::format::hint(&[(
            format!("{} agent requests {agent}", super::format::program()),
            "lists what it asks now",
        )]));
    }
    error
}

/// What a request asks, as a terminal may print it. A model or a file it
/// changes wrote the text, and someone decides by what they see of it.
fn printable_lines(text: &str) -> String {
    text.lines()
        .map(|line| {
            line.split('\t')
                .map(printable)
                .collect::<Vec<_>>()
                .join("\t")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `--field` values grouped by field, each in the order given.
#[cfg(test)]
fn answers(fields: &[String]) -> Result<Vec<cagents::chat::Answer>, AppError> {
    answers_against_fields(fields, &[])
}

/// `--field` values grouped by field, matching known field IDs before
/// splitting on the first `=`, so a field ID that contains `=` (such as a
/// Claude question) is kept whole.
fn answers_against_fields(
    fields: &[String],
    known: &[cagents::chat::Field],
) -> Result<Vec<cagents::chat::Answer>, AppError> {
    let mut answers: Vec<cagents::chat::Answer> = Vec::new();
    for field in fields {
        let (id, value) = split_field(field, known)
            .ok_or_else(|| AppError::new("agent.answer", format!("{field} is not FIELD=VALUE")))?;
        match answers.iter_mut().find(|answer| answer.field == id) {
            Some(answer) => answer.values.push(value.into()),
            None => answers.push(cagents::chat::Answer {
                field: id.into(),
                values: vec![value.into()],
            }),
        }
    }
    Ok(answers)
}

fn split_field<'a>(field: &'a str, known: &[cagents::chat::Field]) -> Option<(&'a str, &'a str)> {
    known
        .iter()
        .filter_map(|known| {
            let value = field.strip_prefix(known.id.as_str())?.strip_prefix('=')?;
            Some((known.id.len(), (&field[..known.id.len()], value)))
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, pair)| pair)
        .or_else(|| field.split_once('='))
}

#[cfg(test)]
mod tests;
