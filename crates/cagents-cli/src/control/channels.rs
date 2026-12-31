use super::*;
use cagents::{
    model::{CardId, CardKind, id_prefix},
    terminal_ipc::named::RemoveAgentName,
    workspace_model::{
        PaneDestination, PaneMove,
        arrange::{Arranged, Arrangement, Place},
        views::{Pane, Scope, View},
    },
};

fn session_id(pane: &Pane) -> Option<TerminalId> {
    match &pane.kind {
        CardKind::Chat(session) => Some(session.id),
        CardKind::Terminal(session) => Some(session.id),
        _ => None,
    }
}

/// The directory a session pane works in.
fn working_directory(pane: &Pane) -> Option<&std::path::Path> {
    match &pane.kind {
        CardKind::Chat(session) => Some(&session.launch.recipe.working_directory),
        CardKind::Terminal(session) => Some(&session.launch.working_directory),
        _ => None,
    }
}

/// Whether `directory`, which exists on this computer, is outside the
/// project keyed by `repository`: in none of its checkouts or folders. A
/// directory this computer can't read, as on another device, says nothing.
fn works_outside(directory: &std::path::Path, repository: &std::path::Path) -> bool {
    directory.is_dir()
        && cagents::project_location::place_among(
            directory,
            &[cagents::workspace_model::ModelProject {
                repository: repository.to_path_buf(),
                name: String::new(),
                kind: Default::default(),
                ordinal: 0,
            }],
        )
        .project
        .is_none()
}

fn current_agent_pane(agent: &cagents::agent_execution::Agent, pane: &Pane) -> bool {
    use cagents::agent_execution::HostedSession;
    if pane.id != CardId::from_uuid(agent.id.as_uuid()) {
        return false;
    }
    let source = match &pane.kind {
        CardKind::Chat(session) => HostedSession::Chat(session.clone()),
        CardKind::Terminal(session) => HostedSession::Terminal(session.clone()),
        _ => return false,
    };
    source.has_complete_proof()
        && (agent
            .session
            .as_ref()
            .is_some_and(|current| current.same_process(&source))
            || agent.console.as_ref().is_some_and(|console| {
                HostedSession::Terminal(console.clone()).same_process(&source)
            }))
}

#[derive(Clone, Copy)]
enum AgentMatch<'a> {
    Exact(&'a cagents::agent_execution::Agent),
    Prefix(&'a cagents::agent_execution::Agent),
}

impl<'a> AgentMatch<'a> {
    fn agent(self) -> &'a cagents::agent_execution::Agent {
        match self {
            Self::Exact(agent) | Self::Prefix(agent) => agent,
        }
    }
}

/// The open agent `target` names, and whether it matched by exact handle
/// (agent name or full UUID) or only by an ID prefix.
fn requested_agent_match<'a>(
    model: &'a WorkspaceModel,
    target: &str,
) -> Result<Option<AgentMatch<'a>>, AppError> {
    let target = target.trim().to_ascii_lowercase();
    if target.is_empty() {
        return Ok(None);
    }
    let open = model
        .agents
        .iter()
        .filter(|agent| !agent.closed)
        .collect::<Vec<_>>();
    // Match the existing agent commands: exact names, whole IDs, then unique
    // ID prefixes. Never treat a name prefix or substring as a handle.
    let named = open
        .iter()
        .copied()
        .filter(|agent| agent.name.as_deref() == Some(target.as_str()))
        .collect::<Vec<_>>();
    let exact = open
        .iter()
        .copied()
        .filter(|agent| agent.id.to_string() == target)
        .collect::<Vec<_>>();
    let (agents, is_prefix) = if !named.is_empty() {
        (named, false)
    } else if !exact.is_empty() {
        (exact, false)
    } else if let Some(prefix) = id_prefix(&target) {
        (
            open.into_iter()
                .filter(|agent| agent.id.to_string().starts_with(&prefix))
                .collect(),
            true,
        )
    } else {
        (Vec::new(), false)
    };
    if agents.len() > 1 {
        return Err(AppError::new(
            "ambiguous",
            format!(
                "{target:?} matches agents {}; use one of those IDs",
                agents
                    .iter()
                    .map(|agent| agent.id.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    Ok(agents.first().copied().map(|agent| {
        if is_prefix {
            AgentMatch::Prefix(agent)
        } else {
            AgentMatch::Exact(agent)
        }
    }))
}

/// The open agent `target` names, if it names one.
fn requested_agent<'a>(
    model: &'a WorkspaceModel,
    target: &str,
) -> Result<Option<&'a cagents::agent_execution::Agent>, AppError> {
    Ok(requested_agent_match(model, target)?.map(AgentMatch::agent))
}

fn pane_matches_prefix(pane: &Pane, prefix: &str) -> bool {
    pane.id.to_string().starts_with(prefix)
        || session_id(pane).is_some_and(|id| id.to_string().starts_with(prefix))
}

fn find_pane<'a>(
    model: &'a WorkspaceModel,
    target: &str,
) -> Result<(&'a View, &'a Pane), AppError> {
    let target = target.trim().to_ascii_lowercase();
    if target.is_empty() {
        return Err(AppError::new("not_found", "Name a pane, session or agent"));
    }
    // An agent spelling identifies only its authenticated canonical display.
    // A replaced or absent canonical card must not redirect it to a console.
    let requested = requested_agent_match(model, &target)?;
    let target = target.as_str();
    let mut matches: Vec<(&View, &Pane)> = match requested {
        Some(AgentMatch::Exact(agent)) => model
            .views
            .iter()
            .flat_map(|view| {
                view.panes
                    .iter()
                    .filter(|pane| current_agent_pane(agent, pane))
                    .map(move |pane| (view, pane))
            })
            .collect(),
        Some(AgentMatch::Prefix(agent)) => {
            let agent_card = CardId::from_uuid(agent.id.as_uuid());
            let prefix = id_prefix(target);
            let prefix = prefix.as_deref();
            model
                .views
                .iter()
                .flat_map(|view| {
                    view.panes.iter().filter_map(move |pane| {
                        let matched = if pane.id == agent_card {
                            current_agent_pane(agent, pane)
                        } else {
                            prefix.is_some_and(|prefix| pane_matches_prefix(pane, prefix))
                        };
                        matched.then_some((view, pane))
                    })
                })
                .collect()
        }
        None => model
            .views
            .iter()
            .flat_map(|view| {
                view.panes
                    .iter()
                    .filter(|pane| {
                        pane.id.to_string() == target
                            || session_id(pane).is_some_and(|id| id.to_string() == target)
                    })
                    .map(move |pane| (view, pane))
            })
            .collect(),
    };
    if matches.is_empty()
        && requested.is_none()
        && let Some(prefix) = id_prefix(target)
    {
        matches = model
            .views
            .iter()
            .flat_map(|view| {
                view.panes
                    .iter()
                    .filter(|pane| pane_matches_prefix(pane, &prefix))
                    .map(move |pane| (view, pane))
            })
            .collect();
    }
    let mut matches = matches.into_iter();
    let found = matches.next().ok_or_else(|| {
        AppError::new(
            "not_found",
            format!(
                "No open pane matches {target:?}; `{} pane list` lists them",
                format::program()
            ),
        )
    })?;
    if let Some((_, another)) = matches.next() {
        return Err(AppError::new(
            "ambiguous",
            format!(
                "{target:?} matches more than one pane, such as {} and {}; use one of those IDs",
                found.1.id, another.id
            ),
        ));
    }
    Ok(found)
}

/// The pane `target` names, as [`find_pane`] finds it or by the start of its
/// session's ID, as `sessions` prints it.
fn open_pane(
    client: &mut ControlClient,
    model: &WorkspaceModel,
    target: &str,
) -> Result<CardId, AppError> {
    let found = match find_pane(model, target) {
        Err(error) if error.kind == "not_found" => {
            let session = live_session(client, model, target)?.ok_or(error)?;
            find_pane(model, &session.to_string())
        }
        found => found,
    };
    found.map(|(_, pane)| pane.id)
}

/// Moves the named pane, or with no name the calling agent session's own,
/// through the daemon, which authorizes an agent's move and makes a new
/// channel only for the pane it moves.
pub(super) fn move_pane(
    client: &mut ControlClient,
    target: Option<&str>,
    to: PaneDestination,
) -> Result<CommandOutput, AppError> {
    let pane = match target {
        Some(target) => {
            let model = client.read_workspace_model().map_err(protocol_error)?;
            match find_pane(&model, target) {
                Ok((_, pane)) => Some(pane.id),
                // A session no saved pane shows, or one named by the prefix
                // `sessions` prints: the daemon moves its pane or gives it one.
                Err(error) if error.kind == "not_found" => {
                    let session = live_session(client, &model, target)?.ok_or(error)?;
                    Some(CardId::from_uuid(session.as_uuid()))
                }
                Err(error) => return Err(error),
            }
        }
        None => None,
    };
    let moved = client.move_pane(pane, to).map_err(|error| match error {
        ControlError::UnsupportedVersion { .. } => AppError::new(
            "unsupported",
            format!(
                "{} Or move the pane to an existing channel with `--to CHANNEL`.",
                older_service("The running background service is older than this command and can't make a channel in another project.")
            ),
        ),
        error => refusal(error),
    })?;
    let placement = Scope::Channel(moved.channel.id);
    // Where the pane keeps working, when that is another project than the
    // channel's: the move changes only where it is shown.
    let works_in = working_directory(&moved.pane)
        .filter(|directory| works_outside(directory, &moved.channel.repository));
    let mut human = match session_id(&moved.pane).filter(|_| moved.opened) {
        Some(session) => opened_line(&moved, session),
        None => moved_line(&moved, pane.is_none()),
    };
    if let Some(directory) = &works_in {
        human.push_str(&format!(
            " It keeps working in {}.",
            super::format::location(directory, None)
        ));
    }
    let unchanged = moved.from == placement;
    Ok(CommandOutput {
        command: "channel.move",
        data: json!({
            "pane": moved.pane,
            "placement": placement,
            "from": moved.from,
            "channel": moved.channel,
            "created": moved.created,
            "moved": !unchanged,
            "opened": moved.opened,
            "sequence": moved.sequence,
            "works_in": works_in,
        }),
        human,
    })
}

/// Runs `cagents pane`: lists, names, arranges, or opens a file in a pane
/// through the daemon.
pub(super) fn execute_pane(
    command: PaneCommand,
    context: &ProjectChannelContext,
) -> Result<CommandOutput, AppError> {
    match command {
        PaneCommand::List {
            channel,
            all,
            limit,
        } => {
            let mut client = context.connect(false)?;
            let model = client.read_workspace_model().map_err(protocol_error)?;
            listed_panes(
                &model,
                channel,
                all,
                limit,
                &format::program(),
                budget::line_width(),
            )
        }
        PaneCommand::Rename {
            name,
            pane,
            agent_name,
            ..
        } => {
            let mut client = context.connect(true)?;
            match (agent_name, pane) {
                (true, Some(pane)) => {
                    let model = client.read_workspace_model().map_err(protocol_error)?;
                    let pane = open_pane(&mut client, &model, &pane)?;
                    remove_agent_name(&mut client, RemoveAgentName::Pane(pane))
                }
                (_, pane) => rename_pane(&mut client, pane.as_deref(), &name.unwrap_or_default()),
            }
        }
        PaneCommand::Order {
            pane,
            before,
            after,
            first,
            ..
        } => {
            let mut client = context.connect(true)?;
            let model = client.read_workspace_model().map_err(protocol_error)?;
            let mut id = |handle: &str| open_pane(&mut client, &model, handle);
            let own = pane.is_none();
            let pane = pane.as_deref().map(&mut id).transpose()?;
            let place = place(before, after, first)
                .map(|anchor| id(&anchor))
                .transpose()?;
            arrange(&mut client, Arrangement::PaneOrder { pane, place }, own)
        }
        PaneCommand::Width { width, pane } => {
            let mut client = context.connect(true)?;
            let own = pane.is_none();
            let pane = match pane {
                Some(handle) => {
                    let model = client.read_workspace_model().map_err(protocol_error)?;
                    Some(open_pane(&mut client, &model, &handle)?)
                }
                None => None,
            };
            arrange(
                &mut client,
                Arrangement::PaneWidth {
                    pane,
                    fraction: width,
                },
                own,
            )
        }
        PaneCommand::Open { target, channel } => {
            // The daemon reads the path as this directory reads it.
            let here = std::env::current_dir().map_err(|error| {
                AppError::new(
                    "current_dir",
                    format!("Can't read the current directory to find the file: {error}"),
                )
            })?;
            let mut client = context.connect(true)?;
            let channel = channel
                .map(|channel| channel_id(&mut client, channel))
                .transpose()?;
            open_file(&mut client, &here, target, channel)
        }
    }
}

/// One pane in a `cagents pane list` listing, with its owning view and strip
/// position (1-based).
struct ListedPane<'a> {
    pane: &'a Pane,
    scope: &'a Scope,
    channel: Option<&'a ModelChannel>,
    position: usize,
    strip_len: usize,
}

fn pane_kind_label(kind: &CardKind) -> &'static str {
    match kind {
        CardKind::Chat(_) => "chat",
        CardKind::Terminal(_) => "terminal",
        CardKind::Browser(_) => "browser",
        CardKind::Repository(view) if view.selected_file.is_some() => "editor",
        CardKind::Repository(_) => "repository",
        CardKind::PullRequests(_) => "pull_requests",
        CardKind::Settings => "settings",
        CardKind::Accounts => "accounts",
        CardKind::Automations => "automations",
        CardKind::Work => "work",
    }
}

fn pane_list_title(pane: &Pane) -> String {
    match &pane.kind {
        CardKind::Repository(view) => {
            if let Some(file) = &view.selected_file {
                let path = file.display().to_string();
                if pane.user_title.is_some() || pane.agent_title.is_some() {
                    format!("{} ({path})", pane.shown_title())
                } else if !path.is_empty() {
                    path
                } else {
                    pane.shown_title().to_owned()
                }
            } else if !pane.shown_title().is_empty() {
                pane.shown_title().to_owned()
            } else {
                format::location(&view.worktree, None)
            }
        }
        CardKind::PullRequests(view) => {
            let shown = pane.shown_title();
            let renamed = pane.user_title.is_some() || pane.agent_title.is_some();
            if !renamed && let Some(number) = view.selected_number {
                let tag = format!("#{number}");
                if shown.is_empty() || shown.eq_ignore_ascii_case("pull requests") {
                    format!("PR {tag}")
                } else if shown.contains(&tag) {
                    shown.to_owned()
                } else {
                    format!("{shown} ({tag})")
                }
            } else if !shown.is_empty() {
                shown.to_owned()
            } else if let Some(number) = view.selected_number {
                format!("PR #{number}")
            } else {
                "Pull requests".to_owned()
            }
        }
        _ => pane.shown_title().to_owned(),
    }
}

fn pane_list_channel_label(entry: &ListedPane<'_>) -> String {
    match entry.scope {
        Scope::Channel(id) => match entry.channel {
            Some(channel) if !channel.title.is_empty() => channel.title.clone(),
            Some(_) => "New channel".to_owned(),
            None => format::prefix(&id.to_string(), format::MIN_ABBREVIATION).to_owned(),
        },
        Scope::Worktree { path, .. } => format::location(path, None),
    }
}

fn pane_list_row(entry: &ListedPane<'_>) -> Value {
    let mut row = serde_json::Map::new();
    row.insert("id".into(), json!(entry.pane.id));
    row.insert("kind".into(), json!(pane_kind_label(&entry.pane.kind)));
    row.insert("title".into(), json!(pane_list_title(entry.pane)));
    row.insert("position".into(), json!(entry.position));
    row.insert("strip_len".into(), json!(entry.strip_len));
    row.insert("width_fraction".into(), json!(entry.pane.width_fraction));
    match entry.scope {
        Scope::Channel(id) => {
            row.insert("channel".into(), json!(id));
            if let Some(channel) = entry.channel {
                row.insert("channel_title".into(), json!(channel.title));
                row.insert("repository".into(), json!(channel.repository));
                if channel.internal {
                    row.insert("internal".into(), json!(true));
                }
            }
        }
        Scope::Worktree { repository, path } => {
            row.insert("worktree".into(), json!(path));
            row.insert("repository".into(), json!(repository));
        }
    }
    match &entry.pane.kind {
        CardKind::Chat(session) => {
            row.insert("session".into(), json!(session.id));
        }
        CardKind::Terminal(session) => {
            row.insert("session".into(), json!(session.id));
        }
        CardKind::Browser(session) => {
            row.insert("browser".into(), json!(session.id));
            row.insert("url".into(), json!(session.current_url.as_str()));
        }
        CardKind::Repository(view) => {
            if let Some(file) = &view.selected_file {
                row.insert("file".into(), json!(file));
            }
        }
        CardKind::PullRequests(view) => {
            if let Some(number) = view.selected_number {
                row.insert("pull_request".into(), json!(number));
            }
        }
        _ => {}
    }
    Value::Object(row)
}

fn collect_panes<'a>(
    model: &'a WorkspaceModel,
    channel_filter: Option<ChannelId>,
    all: bool,
) -> Vec<ListedPane<'a>> {
    let mut views: Vec<(&'a View, Option<&'a ModelChannel>)> = model
        .views
        .iter()
        .filter_map(|view| match &view.scope {
            Scope::Channel(id) => {
                if let Some(wanted) = channel_filter {
                    (*id == wanted).then(|| (view, model.channel(*id)))
                } else {
                    let channel = model.channel(*id);
                    if !all && channel.is_none_or(|channel| channel.internal) {
                        None
                    } else {
                        Some((view, channel))
                    }
                }
            }
            Scope::Worktree { .. } => channel_filter.is_none().then_some((view, None)),
        })
        .collect();
    views.sort_by(|(left_view, left_channel), (right_view, right_channel)| {
        match (&left_view.scope, &right_view.scope) {
            (Scope::Channel(left_id), Scope::Channel(right_id)) => {
                let left_ord = left_channel.map_or(0, |c| c.ordinal);
                let right_ord = right_channel.map_or(0, |c| c.ordinal);
                right_ord
                    .cmp(&left_ord)
                    .then_with(|| left_id.to_string().cmp(&right_id.to_string()))
            }
            (Scope::Channel(_), Scope::Worktree { .. }) => std::cmp::Ordering::Less,
            (Scope::Worktree { .. }, Scope::Channel(_)) => std::cmp::Ordering::Greater,
            (
                Scope::Worktree {
                    repository: left_repo,
                    path: left_path,
                },
                Scope::Worktree {
                    repository: right_repo,
                    path: right_path,
                },
            ) => left_repo
                .cmp(right_repo)
                .then_with(|| left_path.cmp(right_path)),
        }
    });
    let mut listed = Vec::new();
    for (view, channel) in views {
        let strip_len = view.panes.len();
        for (index, pane) in view.panes.iter().enumerate() {
            listed.push(ListedPane {
                pane,
                scope: &view.scope,
                channel,
                position: index + 1,
                strip_len,
            });
        }
    }
    listed
}

fn pane_list_human(shown: &[ListedPane<'_>], model: &WorkspaceModel, width: usize) -> String {
    // `--pane` resolves across pane IDs, session IDs, and open agent IDs, so
    // abbreviate both printed ID columns against their combined universe.
    let all_ids: Vec<String> = model
        .views
        .iter()
        .flat_map(|view| {
            view.panes.iter().flat_map(|pane| {
                std::iter::once(pane.id.to_string())
                    .chain(session_id(pane).map(|id| id.to_string()))
            })
        })
        .chain(
            model
                .agents
                .iter()
                .filter(|agent| !agent.closed)
                .map(|agent| agent.id.to_string()),
        )
        .collect();
    let shown_pane_ids: Vec<String> = shown
        .iter()
        .map(|entry| entry.pane.id.to_string())
        .collect();
    let pane_len = format::abbreviation_among(
        shown_pane_ids.iter().map(String::as_str),
        all_ids.iter().map(String::as_str),
    );
    let shown_session_ids: Vec<Option<String>> = shown
        .iter()
        .map(|entry| session_id(entry.pane).map(|id| id.to_string()))
        .collect();
    let session_len = format::abbreviation_among(
        shown_session_ids.iter().flatten().map(String::as_str),
        all_ids.iter().map(String::as_str),
    );
    let rows = shown
        .iter()
        .zip(&shown_pane_ids)
        .zip(&shown_session_ids)
        .map(|((entry, pane_id), session_id)| {
            [
                format::prefix(pane_id, pane_len).to_owned(),
                pane_kind_label(&entry.pane.kind).to_owned(),
                pane_list_title(entry.pane),
                session_id
                    .as_deref()
                    .map(|id| format::prefix(id, session_len).to_owned())
                    .unwrap_or_default(),
                pane_list_channel_label(entry),
                format!("{}/{}", entry.position, entry.strip_len),
                format!("{}%", (entry.pane.width_fraction * 100.0).round() as u32),
            ]
        })
        .collect();
    budget::fitted_table(
        [
            "PANE", "KIND", "TITLE", "SESSION", "CHANNEL", "POS", "WIDTH",
        ],
        rows,
        budget::Fit {
            flex: 2,
            paths: &[4],
        },
        width,
        "No panes",
    )
}

fn listed_panes(
    model: &WorkspaceModel,
    channel: Option<Handle<ChannelId>>,
    all: bool,
    limit: Option<usize>,
    program: &str,
    width: usize,
) -> Result<CommandOutput, AppError> {
    let channel_id = channel
        .map(|handle| channel_in(Some(model), handle))
        .transpose()?;
    let entries = collect_panes(model, channel_id, all);
    let human_shown = budget::rows(limit).min(entries.len());
    let human_omitted = entries.len() - human_shown;
    let mut human = pane_list_human(&entries[..human_shown], model, width);
    let mut again = format!("{program} pane list");
    if let Some(id) = channel_id {
        again.push_str(&format!(" --channel {id}"));
    } else if all {
        again.push_str(" --all");
    }
    if let Some(ending) = budget::ending(human_omitted, ["pane", "panes"], &again) {
        human.push('\n');
        human.push_str(&ending);
    }
    let json_shown = match limit {
        Some(_) => budget::rows(limit).min(entries.len()),
        None => entries.len(),
    };
    let rows: Vec<Value> = entries[..json_shown].iter().map(pane_list_row).collect();
    let mut data = json!({
        "panes": rows,
        "sequence": model.sequence,
    });
    if limit.is_some() {
        data["omitted"] = json!(entries.len() - json_shown);
    }
    Ok(CommandOutput {
        command: "pane.list",
        data,
        human,
    })
}

/// The place `--before`, `--after`, `--first` or `--last` names; clap
/// requires exactly one, and `--last` is the one left.
pub(super) fn place<T>(before: Option<T>, after: Option<T>, first: bool) -> Place<T> {
    match (before, after) {
        (Some(anchor), _) => Place::Before(anchor),
        (None, Some(anchor)) => Place::After(anchor),
        (None, None) if first => Place::First,
        (None, None) => Place::Last,
    }
}

/// Arranges a pane, channel or project through the daemon and says how its
/// strip, project or sidebar now reads. `own` is the caller's own pane or
/// channel, named by leaving it out.
pub(super) fn arrange(
    client: &mut ControlClient,
    arrangement: Arrangement,
    own: bool,
) -> Result<CommandOutput, AppError> {
    let (command, kind) = match &arrangement {
        Arrangement::PaneOrder { .. } => ("pane.order", "pane"),
        Arrangement::PaneWidth { .. } => ("pane.width", "pane"),
        Arrangement::ChannelOrder { .. } => ("channel.order", "channel"),
        Arrangement::ProjectOrder { .. } => ("project.order", "project"),
    };
    let width = matches!(arrangement, Arrangement::PaneWidth { .. });
    let arranged = client
        .arrange(arrangement)
        .map_err(refusal)?
        .ok_or_else(|| {
            AppError::new(
                "unsupported",
                older_service("The running background service is older than this command."),
            )
        })?;
    let human = arranged_line(&arranged, kind, own, width);
    Ok(CommandOutput {
        command,
        data: json!({
            "target": arranged.target,
            "order": arranged.order,
            "width": arranged.width,
            "changed": arranged.changed,
            "sequence": arranged.sequence,
        }),
        human,
    })
}

fn arranged_line(arranged: &Arranged, kind: &str, own: bool, width: bool) -> String {
    let name = arranged
        .order
        .iter()
        .find(|item| item.id == arranged.target)
        .map_or(arranged.target.as_str(), |item| item.name.as_str());
    let which = if own {
        format!("Your {kind} \"{name}\"")
    } else {
        format!("The {kind} \"{name}\"")
    };
    if width {
        let percent = arranged.width.map_or_else(String::new, |width| {
            format!("{}% of the strip", (width * 100.0).round())
        });
        return if arranged.changed {
            format!("{which} is now {percent}.")
        } else {
            format!("{which} is already {percent}.")
        };
    }
    let order = arranged
        .order
        .iter()
        .map(|item| format!("\"{}\"", item.name))
        .collect::<Vec<_>>()
        .join(", ");
    let (list, verb) = match kind {
        "pane" => ("The strip", "reads"),
        "channel" => ("Its project", "lists"),
        _ => ("The sidebar", "lists"),
    };
    if arranged.changed {
        format!(
            "Moved {}. {list} now {verb}: {order}.",
            lowercase_first(&which)
        )
    } else {
        format!("{which} is already there. {list} {verb}: {order}.")
    }
}

fn lowercase_first(text: &str) -> String {
    let mut text = text.to_owned();
    text[..1].make_ascii_lowercase();
    text
}

/// Removes the name an agent gave a pane or channel, as the person: the
/// daemon refuses an agent session.
pub(super) fn remove_agent_name(
    client: &mut ControlClient,
    target: RemoveAgentName,
) -> Result<CommandOutput, AppError> {
    let removed = client
        .remove_agent_name(target)
        .map_err(refusal)?
        .ok_or_else(|| {
            AppError::new(
                "unsupported",
                older_service("The running background service is older than this command."),
            )
        })?;
    let (command, which) = match target {
        RemoveAgentName::Pane(id) => ("pane.rename", format!("pane {id}")),
        RemoveAgentName::Channel(id) => ("channel.rename", format!("channel {id}")),
    };
    let human = match (removed.removed, &removed.person) {
        (false, _) => format!("No agent has named {which}; nothing to remove."),
        (true, Some(person)) => format!(
            "Removed the name an agent gave {which}; it still shows your name \"{person}\"."
        ),
        (true, None) => {
            format!("Removed the name an agent gave {which}; it shows its automatic title.")
        }
    };
    Ok(CommandOutput {
        command,
        data: json!({
            "removed": removed.removed,
            "person": removed.person,
            "sequence": removed.sequence,
        }),
        human,
    })
}

/// Opens `target`, read from `here`, in an editor pane in `channel`, or else
/// in the calling session's own, which the answer names: it needn't show a
/// pane of the session.
fn open_file(
    client: &mut ControlClient,
    here: &std::path::Path,
    target: cagents::control::grammar::FileTarget,
    channel: Option<ChannelId>,
) -> Result<CommandOutput, AppError> {
    let line = target.line.map(std::num::NonZeroU32::get);
    let opened = client
        .open_file(cagents::workspace_model::FileOpen {
            path: here.join(&target.path),
            line,
            channel,
        })
        .map_err(versioned_refusal)?;
    let file = opened.path.display();
    let at = line.map_or_else(String::new, |line| format!(" at line {line}"));
    let channel = channel_name(&opened.channel);
    let human = if opened.opened {
        format!("Opened {file}{at} in a pane in channel {channel}.")
    } else if let Some(line) = line {
        format!(
            "{file} was already open in channel {channel}; it goes to line {line} unless the user is typing in it."
        )
    } else {
        format!("{file} was already open in channel {channel}.")
    };
    Ok(CommandOutput {
        command: "pane.open",
        data: json!({
            "pane": opened.pane.id,
            "channel": opened.channel.id,
            "path": opened.path,
            "line": line,
            "opened": opened.opened,
            "sequence": opened.sequence,
        }),
        human,
    })
}

/// A channel as a person reads its name, with its ID.
fn channel_name(channel: &cagents::workspace_model::ModelChannel) -> String {
    let title = if channel.title.is_empty() {
        "New channel"
    } else {
        channel.title.as_str()
    };
    format!("\"{title}\" ({})", channel.id)
}

/// Names the pane `target` names, or the calling agent session's own, or
/// with an empty `name` removes the name this caller gave it.
fn rename_pane(
    client: &mut ControlClient,
    target: Option<&str>,
    name: &str,
) -> Result<CommandOutput, AppError> {
    let pane = match target {
        Some(target) => {
            let model = client.read_workspace_model().map_err(protocol_error)?;
            Some(open_pane(client, &model, target)?)
        }
        None => None,
    };
    let renamed = client
        .rename(
            cagents::workspace_model::RenameTarget::Pane(pane),
            name.to_owned(),
        )
        .map_err(versioned_refusal)?;
    let shown = renamed.pane.as_ref().ok_or_else(|| {
        AppError::new(
            "protocol",
            "the background service named the pane but did not report it",
        )
    })?;
    let human = pane_renamed_line(
        shown,
        renamed.by_agent,
        pane.is_none(),
        name.trim().is_empty(),
    );
    Ok(CommandOutput {
        command: "pane.rename",
        data: json!({
            "pane": shown,
            "by_agent": renamed.by_agent,
            "shown": shown.shown_title(),
            "sequence": renamed.sequence,
        }),
        human,
    })
}

/// Names a channel through the daemon, as [`execute_pane`] names a pane.
pub(super) fn rename_channel(
    client: &mut ControlClient,
    channel: Option<ChannelId>,
    name: &str,
) -> Result<CommandOutput, AppError> {
    let renamed = client
        .rename(
            cagents::workspace_model::RenameTarget::Channel(channel),
            name.to_owned(),
        )
        .map_err(versioned_refusal)?;
    let shown = renamed.channel.as_ref().ok_or_else(|| {
        AppError::new(
            "protocol",
            "the background service named the channel but did not report it",
        )
    })?;
    let human = channel_renamed_line(
        shown,
        renamed.by_agent,
        channel.is_none(),
        name.trim().is_empty(),
    );
    Ok(CommandOutput {
        command: "channel.rename",
        data: json!({
            "channel": shown,
            "by_agent": renamed.by_agent,
            "sequence": renamed.sequence,
        }),
        human,
    })
}

fn pane_renamed_line(pane: &Pane, by_agent: bool, own: bool, cleared: bool) -> String {
    let which = if own {
        "your pane".to_owned()
    } else {
        format!("pane {}", pane.id)
    };
    let shown = pane.shown_title();
    match (cleared, by_agent && pane.user_title.is_some()) {
        (true, _) => format!(
            "Removed {} name for {which}; it shows \"{shown}\".",
            if by_agent { "your" } else { "the" }
        ),
        (false, true) => format!(
            "Gave {which} your name, but the person named it \"{shown}\", which shows instead."
        ),
        (false, false) => format!("Named {which} \"{shown}\"."),
    }
}

/// Says what a channel shows after a rename. Only an agent names a channel
/// without naming its ID, and it needs none to tell which channel it named.
fn channel_renamed_line(
    channel: &cagents::workspace_model::ModelChannel,
    by_agent: bool,
    own: bool,
    cleared: bool,
) -> String {
    let which = if own {
        "your channel".to_owned()
    } else {
        format!("channel {}", channel.id)
    };
    let shown = if channel.title.is_empty() {
        "New channel"
    } else {
        channel.title.as_str()
    };
    let hidden =
        by_agent && !cleared && channel.title_source == cagents::model::ChannelTitleSource::Manual;
    match (cleared, hidden) {
        (true, _) => format!(
            "Removed {} name for {which}; it shows \"{shown}\".",
            if by_agent { "your" } else { "the" }
        ),
        (false, true) => format!(
            "Gave {which} your name, but the person named it \"{shown}\", which shows instead."
        ),
        (false, false) => format!("Named {which} \"{shown}\"."),
    }
}

fn versioned_refusal(error: ControlError) -> AppError {
    match error {
        ControlError::UnsupportedVersion { .. } => AppError::new(
            "unsupported",
            older_service("The running background service is older than this command."),
        ),
        error => refusal(error),
    }
}

/// Whether `target`, which no pane matches, may be the start of a session's
/// ID. An agent's name or ID never is, even when that agent has no pane: it
/// must not reach another session.
fn may_name_a_session(model: &WorkspaceModel, target: &str) -> Result<bool, AppError> {
    Ok(starts_an_id(target.trim()) && requested_agent(model, target)?.is_none())
}

/// The live chat or terminal `target` names by its full ID or by a prefix
/// shared with no other, as `sessions` prints it.
fn live_session(
    client: &mut ControlClient,
    model: &WorkspaceModel,
    target: &str,
) -> Result<Option<TerminalId>, AppError> {
    if !may_name_a_session(model, target)? {
        return Ok(None);
    }
    let directory =
        super::sessions::read_with(client, cagents::agent_execution::directory::Scope::All)?;
    let chats = directory
        .caller
        .iter()
        .chain(&directory.sessions)
        .map(|member| &member.session)
        .filter(|entry| entry.surface == cagents::agent_execution::directory::Surface::Chat)
        .map(|entry| entry.id);
    let terminals = client.list().map_err(protocol_error)?;
    let terminals = terminals.into_iter().map(|terminal| terminal.session.id);
    only_id(chats.chain(terminals), target, "session")
}

/// The running terminal `target` names by its full ID or by a prefix shared
/// with no other, such as one `cagents terminal spawn` started.
fn live_terminal(client: &mut ControlClient, target: &str) -> Result<Option<TerminalId>, AppError> {
    // Only what can start an ID, so a name or a stray letter finds nothing.
    if !starts_an_id(target.trim()) {
        return Ok(None);
    }
    let terminals = client.list().map_err(protocol_error)?;
    only_id(
        terminals.into_iter().map(|terminal| terminal.session.id),
        target,
        "terminal",
    )
}

/// The one ID among `ids` that starts with `target`; `what` they identify.
pub(super) fn only_id(
    ids: impl Iterator<Item = TerminalId>,
    target: &str,
    what: &str,
) -> Result<Option<TerminalId>, AppError> {
    let target = target.trim().to_ascii_lowercase();
    let mut found: Vec<TerminalId> = Vec::new();
    for id in ids {
        if id.to_string().starts_with(&target) && !found.contains(&id) {
            found.push(id);
        }
    }
    match found.as_slice() {
        [] => Ok(None),
        [id] => Ok(Some(*id)),
        several => Err(AppError::new(
            "ambiguous",
            format!(
                "More than one {what}'s ID starts with {target:?}; use more of one: {}",
                several
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
}

/// The terminal `handle` names. A whole ID is taken as it is; only the start
/// of one is looked up.
pub(super) fn terminal_id(
    client: &mut ControlClient,
    handle: Handle<TerminalId>,
) -> Result<TerminalId, AppError> {
    match handle {
        Handle::Id(id) => Ok(id),
        Handle::Named(target) => live_terminal(client, &target)?.ok_or_else(|| {
            AppError::new(
                "not_found",
                format!(
                    "No terminal's ID starts with {target:?}; `{} terminal list --all` lists them",
                    super::format::program()
                ),
            )
        }),
    }
}

/// The channel `handle` names. A whole ID is taken as it is; anything else is
/// looked up in the shared model.
pub(super) fn channel_id(
    client: &mut ControlClient,
    handle: Handle<ChannelId>,
) -> Result<ChannelId, AppError> {
    let model = match &handle {
        Handle::Id(_) => None,
        Handle::Named(_) => Some(client.read_workspace_model().map_err(protocol_error)?),
    };
    channel_in(model.as_ref(), handle)
}

/// The channel `handle` names, with its record from the shared model when it is
/// open there. A whole ID absent from the model still returns its ID so a keyed
/// retry or the daemon itself can judge it.
pub(super) fn channel_with_record(
    client: &mut ControlClient,
    handle: Handle<ChannelId>,
) -> Result<(ChannelId, Option<ModelChannel>), AppError> {
    let model = client.read_workspace_model().map_err(protocol_error)?;
    let id = channel_in(Some(&model), handle)?;
    let channel = model.channel(id).cloned();
    Ok((id, channel))
}

/// The channel `handle` names among those of `model`: the only one with that
/// title, or else the only one whose ID starts so.
pub(super) fn channel_in(
    model: Option<&WorkspaceModel>,
    handle: Handle<ChannelId>,
) -> Result<ChannelId, AppError> {
    let named = match handle {
        Handle::Id(id) => return Ok(id),
        Handle::Named(named) => named,
    };
    let channels = || model.into_iter().flat_map(|model| &model.channels);
    let title = named.to_lowercase();
    // Listings leave an automation's own channels out, so their titles can't
    // be what the caller read.
    let mut found: Vec<_> = channels()
        .filter(|channel| {
            !title.is_empty() && !channel.internal && channel.title.trim().to_lowercase() == title
        })
        .collect();
    if found.is_empty() && starts_an_id(&title) {
        found = channels()
            .filter(|channel| channel.id.to_string().starts_with(&title))
            .collect();
    }
    match found.as_slice() {
        [channel] => Ok(channel.id),
        [] => Err(AppError::new(
            "not_found",
            format!(
                "No channel has the title {named:?} or an ID that starts so; `{} channel list` lists them",
                super::format::program()
            ),
        )),
        several => Err(AppError::new(
            "ambiguous",
            format!(
                "{named:?} fits more than one channel; name one by its ID: {}",
                several
                    .iter()
                    .map(|channel| {
                        format!(
                            "{} {:?} in {}",
                            channel.id,
                            channel.title,
                            super::format::project_location(&channel.repository)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
}

/// The channel `--channel` scopes a listing or a resume to: the caller's own
/// when it is given without one.
pub(super) fn named_scope(channel: &str) -> Result<Option<ChannelId>, AppError> {
    if channel.is_empty() {
        return Ok(None);
    }
    let Ok(handle) = channel.parse::<Handle<ChannelId>>();
    match handle {
        Handle::Id(id) => Ok(Some(id)),
        named => channel_id(&mut super::control_daemon_client()?, named).map(Some),
    }
}

/// One line saying where a session that no saved pane showed now does.
fn opened_line(moved: &PaneMove, session: TerminalId) -> String {
    let channel = &moved.channel;
    let title = if channel.title.is_empty() {
        "New channel"
    } else {
        channel.title.as_str()
    };
    let made = if moved.created { "new " } else { "" };
    let shown = match &moved.pane.kind {
        CardKind::Terminal(_) => format!("Terminal {session}"),
        _ => format!("Session {session} had no pane. It"),
    };
    format!(
        "{shown} now shows in {made}channel \"{title}\" ({}) in {}; open that channel to see it.",
        channel.id,
        checkout_location(channel)
    )
}

/// Where a channel's panes work, as a person names it: its linked worktree,
/// or the project's checkout rather than the Git directory that keys it.
fn checkout_location(channel: &cagents::workspace_model::ModelChannel) -> String {
    let checkout = channel
        .checkout
        .as_deref()
        .unwrap_or_else(|| cagents::workspace_model::primary_checkout(&channel.repository));
    super::format::location(checkout, None)
}

/// The daemon's refusal says what to do instead; keep it as its sentence.
fn refusal(error: ControlError) -> AppError {
    match error {
        ControlError::Remote {
            code: code @ (ProtocolErrorCode::PermissionDenied | ProtocolErrorCode::InvalidRequest),
            message,
            ..
        } => {
            let kind = if code == ProtocolErrorCode::PermissionDenied {
                "permission_denied"
            } else {
                "invalid_target"
            };
            AppError::new(kind, message)
        }
        // Anything else, such as a busy daemon, keeps its retry guidance.
        error => protocol_error(error),
    }
}

/// One line saying where the pane is now.
fn moved_line(moved: &PaneMove, own: bool) -> String {
    let channel = &moved.channel;
    let title = if channel.title.is_empty() {
        "New channel"
    } else {
        channel.title.as_str()
    };
    let pane = if own {
        "your pane".to_owned()
    } else {
        format!("pane \"{}\"", moved.pane.shown_title())
    };
    let repository = checkout_location(channel);
    if moved.from == Scope::Channel(channel.id) {
        let mut pane = pane;
        pane[..1].make_ascii_uppercase();
        format!("{pane} is already in channel \"{title}\" ({}).", channel.id)
    } else if moved.created {
        format!(
            "Created channel \"{title}\" ({}) in {repository} and moved {pane} into it.",
            channel.id
        )
    } else {
        format!(
            "Moved {pane} to channel \"{title}\" ({}) in {repository}.",
            channel.id
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::{
        agent::Provider,
        agent_execution::{Agent, HostedSession, Origin, Spec, Surface, Target},
        control::grammar::FileTarget,
        model::{AgentId, BootId, HostIncarnation, HostSessionId, LaunchRecipe},
        terminal::ipc::ProtocolError,
        terminal_ipc::TerminalDescriptor,
    };

    fn fixture() -> (WorkspaceModel, Pane, ChannelId) {
        let source = ChannelId::new();
        let to = ChannelId::new();
        let terminal = TerminalSession {
            id: TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec![],
                working_directory: "/repo".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::Live {
                host_session_id: HostSessionId::new("live"),
                boot_id: BootId::new("boot"),
                host_incarnation: HostIncarnation::new("host"),
            },
        };
        let agent_id = AgentId::new();
        let pane = Pane {
            id: CardId::from_uuid(agent_id.as_uuid()),
            title: "live worker".into(),
            user_title: Some("my worker".into()),
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.6,
            kind: CardKind::Terminal(terminal.clone()),
            scope: Some("/repo/tree".into()),
        };
        let model = WorkspaceModel {
            identity: uuid::Uuid::new_v4(),
            sequence: 5,
            channels: [source, to]
                .into_iter()
                .map(|id| ModelChannel {
                    id,
                    repository: "/repo/.git".into(),
                    title: "channel".into(),
                    title_source: Default::default(),
                    ordinal: 1,
                    checkout: None,
                    internal: false,
                    agent_title: None,
                })
                .collect(),
            views: vec![View {
                scope: Scope::Channel(source),
                revision: 4,
                panes: vec![pane.clone()],
                retired: vec![],
                chat_pane_successions: Vec::new(),
            }],
            agents: vec![Agent {
                name: Some("worker".into()),
                id: agent_id,
                origin: Origin::User,
                spec: Spec {
                    provider: Provider::Claude,
                    account: None,
                    target: Target {
                        repository: "/repo/.git".into(),
                        directory: "/repo/tree".into(),
                        placement: Some(Scope::Channel(source)),
                    },
                    surface: Surface::Terminal,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                },
                placement: Scope::Channel(source),
                session: Some(HostedSession::Terminal(terminal)),
                console: None,
                created_ms: 0,
                closed: false,
            }],
            ..WorkspaceModel::default()
        };
        (model, pane, to)
    }

    #[test]
    fn channel_move_parses_a_required_destination_and_resolves_each_identity() {
        let (model, pane, to) = fixture();
        let targets = [
            pane.id.to_string(),
            pane.id.to_string().to_uppercase(),
            session_id(&pane).unwrap().to_string(),
            model.agents[0].id.to_string(),
            model.agents[0].id.to_string()[..8].to_owned(),
            "WORKER".into(),
        ];
        for target in targets {
            let cli = Cli::try_parse_from([
                "cagents",
                "channel",
                "move",
                &target,
                "--to",
                &to.to_string(),
            ])
            .unwrap();
            assert!(
                matches!(cli.command, TopCommand::Channel { command: ChannelCommand::Move { target: Some(asked), to: Some(destination), new: None, project: None } } if asked == target && destination == Handle::Id(to))
            );
            assert_eq!(find_pane(&model, &target).unwrap().1, &pane);
        }
        assert!(Cli::try_parse_from(["cagents", "channel", "move", "worker"]).is_err());
        assert!(Cli::try_parse_from(["cagents", "channel", "move"]).is_err());
        assert!(
            Cli::try_parse_from([
                "cagents",
                "channel",
                "move",
                "--to",
                &to.to_string(),
                "--new",
                "Both"
            ])
            .is_err()
        );
        let own =
            Cli::try_parse_from(["cagents", "channel", "move", "--new", "Auth refactor"]).unwrap();
        assert!(matches!(
            own.command,
            TopCommand::Channel {
                command: ChannelCommand::Move { target: None, to: None, new: Some(title), project: None }
            } if title == "Auth refactor"
        ));
        // #6630: a new channel in another project; `--repository` as
        // `channel spawn` names it. A project names where `--new` goes, so
        // it means nothing beside `--to`.
        for flag in ["--project", "--repository"] {
            let elsewhere = Cli::try_parse_from([
                "cagents",
                "channel",
                "move",
                "worker",
                "--new",
                "Docs",
                flag,
                "/src/docs",
            ])
            .unwrap();
            assert!(matches!(
                elsewhere.command,
                TopCommand::Channel {
                    command: ChannelCommand::Move { new: Some(title), project: Some(project), .. }
                } if title == "Docs" && project == std::path::Path::new("/src/docs")
            ));
        }
        assert!(
            Cli::try_parse_from([
                "cagents",
                "channel",
                "move",
                "--to",
                &to.to_string(),
                "--project",
                "/src/docs"
            ])
            .is_err()
        );
        assert_eq!(find_pane(&model, "absent").unwrap_err().kind, "not_found");
        let mut ambiguous = model.clone();
        let mut other = ambiguous.agents[0].clone();
        other.id = AgentId::new();
        ambiguous.agents.push(other);
        assert_eq!(
            find_pane(&ambiguous, "worker").unwrap_err().kind,
            "ambiguous"
        );
        assert_eq!(
            find_pane(&ambiguous, &pane.id.to_string()).unwrap().1,
            &pane
        );
    }

    #[test]
    fn a_session_prefix_never_stands_in_for_an_agent() {
        let (mut model, _, _) = fixture();
        model.agents[0].id = "1a2b3c4d-0000-4000-8000-000000000001".parse().unwrap();
        // The agent's main pane is gone, so nothing it is called finds a pane.
        model.views[0].panes.clear();
        for target in ["worker", "1a2b3c4d", " 1A2B "] {
            assert_eq!(find_pane(&model, target).unwrap_err().kind, "not_found");
            assert!(!may_name_a_session(&model, target).unwrap(), "{target}");
        }
        // Even a name that reads like the start of an ID.
        model.agents[0].name = Some("beef".into());
        assert!(!may_name_a_session(&model, "beef").unwrap());
        // Too short, or no ID at all.
        for target in ["", " ", "b", "9f8", "absent"] {
            assert!(!may_name_a_session(&model, target).unwrap(), "{target}");
        }
        for target in ["9f8e", "9f8e7d6c", "9F8E7D6C-0000-4000-8000-000000000003"] {
            assert!(may_name_a_session(&model, target).unwrap(), "{target}");
        }
    }

    #[test]
    fn a_session_prefix_has_to_fit_one_session() {
        let first: TerminalId = "9f8e7d6c-0000-4000-8000-000000000003".parse().unwrap();
        let second: TerminalId = "9f8e1111-0000-4000-8000-000000000004".parse().unwrap();
        let find = |target| only_id([first, second, first].into_iter(), target, "session");
        assert_eq!(find(" 9F8E7D6C ").unwrap(), Some(first));
        assert_eq!(find("9f8effff").unwrap(), None);
        let several = find("9f8e").unwrap_err();
        assert_eq!(several.kind, "ambiguous");
        assert!(several.message.contains(&first.to_string()));
        assert!(several.message.contains(&second.to_string()));
    }

    #[test]
    fn agent_handles_require_unique_prefixes_and_prefer_exact_names() {
        let (mut model, mut pane, _) = fixture();
        model.agents[0].id = "1a2b3c4d-0000-4000-8000-000000000001".parse().unwrap();
        pane.id = CardId::from_uuid(model.agents[0].id.as_uuid());
        model.views[0].panes[0] = pane.clone();
        assert_eq!(find_pane(&model, " 1A2B3C4D ").unwrap().1, &pane);
        let mut other = model.agents[0].clone();
        other.id = "1a2b9999-0000-4000-8000-000000000002".parse().unwrap();
        other.name = None;
        let mut other_pane = pane.clone();
        other_pane.id = CardId::from_uuid(other.id.as_uuid());
        let CardKind::Terminal(session) = &mut other_pane.kind else {
            unreachable!()
        };
        session.id = TerminalId::new();
        other.session = Some(HostedSession::Terminal(session.clone()));
        model.views[0].panes.push(other_pane.clone());
        model.agents.push(other);
        assert_eq!(find_pane(&model, "1a2b").unwrap_err().kind, "ambiguous");
        assert_eq!(find_pane(&model, "1a2b3c4d").unwrap().1, &pane);
        assert_eq!(find_pane(&model, "1a2b9999").unwrap().1, &other_pane);
        assert_eq!(
            find_pane(&model, &model.agents[0].id.to_string())
                .unwrap()
                .1,
            &pane
        );
        for missing in ["1a2bffff", "0000-4000-8000", "work", " ", "1a2", "1"] {
            assert_eq!(find_pane(&model, missing).unwrap_err().kind, "not_found");
        }
        model.agents[1].name = Some("1a2b".into());
        assert_eq!(find_pane(&model, "1a2b").unwrap().1, &other_pane);
        // Once the second agent is closed, its name no longer wins over
        // prefixes. While its pane stays open in the view, `1a2b` collides
        // across both open pane IDs; once its pane is removed too, `1a2b`
        // resolves to the remaining open agent's pane.
        model.agents[1].closed = true;
        assert_eq!(find_pane(&model, "1a2b").unwrap_err().kind, "ambiguous");
        model.views[0].panes.pop();
        assert_eq!(find_pane(&model, "1a2b").unwrap().1, &pane);
        // One open agent's ID starts with it, but nothing is named that.
        assert_eq!(find_pane(&model, "1a2").unwrap_err().kind, "not_found");
    }

    #[test]
    fn agent_handles_choose_the_canonical_pane_without_claiming_its_console() {
        let (mut model, mut canonical, _) = fixture();
        canonical.id = CardId::from_uuid(model.agents[0].id.as_uuid());
        let CardKind::Terminal(terminal) = &canonical.kind else {
            unreachable!()
        };
        let console = Pane {
            id: CardId::new(),
            ..canonical.clone()
        };
        canonical.kind = CardKind::Chat(cagents::chat::Session {
            id: terminal.id,
            launch: cagents::chat::Launch {
                provider: Provider::Claude,
                recipe: terminal.launch.clone(),
                session_id: None,
                draft_model: None,
            },
            proof: terminal.continuity.live_proof(),
            terminal: Some(Box::new(terminal.clone())),
            owned_codex_listener: None,
            native_continuity: Default::default(),
        });
        let CardKind::Chat(session) = &canonical.kind else {
            unreachable!()
        };
        model.agents[0].session = Some(HostedSession::Chat(session.clone()));
        model.agents[0].console = session.terminal.as_deref().cloned();
        model.views[0].panes = vec![canonical.clone(), console.clone()];
        for handle in [
            "worker".into(),
            model.agents[0].id.to_string(),
            model.agents[0].id.to_string()[..8].to_owned(),
        ] {
            assert_eq!(find_pane(&model, &handle).unwrap().1, &canonical);
        }
        assert_eq!(
            find_pane(&model, &session.id.to_string()).unwrap_err().kind,
            "ambiguous"
        );
        assert_eq!(
            find_pane(&model, &console.id.to_string()).unwrap().1,
            &console
        );
    }

    #[test]
    fn agent_handles_refuse_missing_replaced_or_unproved_canonical_panes() {
        let (model, pane, _) = fixture();
        let mut alias_only = model.clone();
        alias_only.views[0].panes[0].id = CardId::new();
        let alias = alias_only.views[0].panes[0].clone();
        assert_eq!(
            find_pane(&alias_only, &alias.id.to_string()).unwrap().1,
            &alias
        );
        assert_eq!(
            find_pane(&alias_only, &session_id(&alias).unwrap().to_string())
                .unwrap()
                .1,
            &alias
        );
        let mut replaced = model.clone();
        let CardKind::Terminal(session) = &mut replaced.views[0].panes[0].kind else {
            unreachable!()
        };
        session.id = TerminalId::new();
        let mut unproved = model.clone();
        let CardKind::Terminal(session) = &mut unproved.views[0].panes[0].kind else {
            unreachable!()
        };
        session.continuity = TerminalContinuity::Live {
            host_session_id: HostSessionId::new(""),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("host"),
        };
        unproved.agents[0].session = Some(HostedSession::Terminal(session.clone()));
        for invalid in [alias_only, replaced, unproved] {
            for handle in [
                "worker".into(),
                model.agents[0].id.to_string(),
                model.agents[0].id.to_string()[..8].to_owned(),
            ] {
                assert_eq!(find_pane(&invalid, &handle).unwrap_err().kind, "not_found");
            }
        }
        assert_eq!(find_pane(&model, &pane.id.to_string()).unwrap().1, &pane);
    }

    fn envelope(request_id: u64, message: ServerMessage) -> ServerEnvelope {
        ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: proof(),
            message,
        }
    }
    fn proof() -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new("live"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("host"),
        }
    }

    /// Serves one connection: answers `Connect`, then each request in turn
    /// with `reply`, and checks that nothing follows.
    fn serve(
        mut reply: impl FnMut(ClientRequest) -> ServerMessage + Send + 'static,
        requests: usize,
    ) -> (ControlClient, thread::JoinHandle<()>) {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        server_stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let server = thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(connect.request, ClientRequest::Connect { .. }));
            write_frame(
                &mut server_stream,
                &envelope(
                    connect.request_id,
                    ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof(),
                            resumed: vec![],
                        },
                    },
                ),
            )
            .unwrap();
            for _ in 0..requests {
                let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                let message = reply(request.request);
                write_frame(&mut server_stream, &envelope(request.request_id, message)).unwrap();
            }
            assert!(
                read_frame::<ClientEnvelope>(&mut server_stream)
                    .unwrap()
                    .is_none(),
                "the move sent a request it was not expected to"
            );
        });
        (ControlClient::from_stream(client_stream).unwrap(), server)
    }

    fn moved(model: &WorkspaceModel, pane: &Pane, to: ChannelId, created: bool) -> ServerMessage {
        ServerMessage::Response {
            response: ServerResponse::PaneMoved(PaneMove {
                pane: pane.clone(),
                from: model.views[0].scope.clone(),
                channel: model.channel(to).unwrap().clone(),
                created,
                sequence: model.sequence + 1,
                opened: false,
            }),
        }
    }

    fn renamed(pane: Option<Pane>, channel: Option<ModelChannel>, by_agent: bool) -> ServerMessage {
        ServerMessage::Response {
            response: ServerResponse::Renamed(cagents::workspace_model::Renamed {
                pane,
                channel,
                by_agent,
                sequence: 9,
            }),
        }
    }

    #[test]
    fn pane_and_channel_rename_parse_a_name_or_a_clear() {
        let parse = |arguments: &[&str]| {
            Cli::try_parse_from(std::iter::once("cagents").chain(arguments.iter().copied()))
        };
        let cli = parse(&["pane", "rename", "Lead"]).unwrap();
        assert!(matches!(
            cli.command,
            TopCommand::Pane { command: PaneCommand::Rename { name: Some(name), pane: None, clear: false, agent_name: false } } if name == "Lead"
        ));
        let cli = parse(&["pane", "rename", "--clear", "--pane", "abc"]).unwrap();
        assert!(matches!(
            cli.command,
            TopCommand::Pane { command: PaneCommand::Rename { name: None, pane: Some(pane), clear: true, agent_name: false } } if pane == "abc"
        ));
        assert!(parse(&["pane", "rename"]).is_err(), "a name or --clear");
        assert!(parse(&["pane", "rename", "Lead", "--clear"]).is_err());
        assert!(
            parse(&["pane", "rename", "  "]).is_err(),
            "a blank name is no clear"
        );
        assert!(parse(&["channel", "rename", ""]).is_err());
        let channel = ChannelId::new();
        let cli = parse(&[
            "channel",
            "rename",
            "Release",
            "--channel",
            &channel.to_string(),
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            TopCommand::Channel { command: ChannelCommand::Rename { name: Some(name), channel: Some(id), clear: false, agent_name: false } } if name == "Release" && id == Handle::Id(channel)
        ));
        assert!(parse(&["channel", "rename"]).is_err());
        // The person removes an agent's name only with a clear and a target.
        let cli = parse(&["pane", "rename", "--clear", "--agent-name", "--pane", "abc"]).unwrap();
        assert!(matches!(
            cli.command,
            TopCommand::Pane { command: PaneCommand::Rename { name: None, pane: Some(pane), clear: true, agent_name: true } } if pane == "abc"
        ));
        let cli = parse(&[
            "channel",
            "rename",
            "--clear",
            "--agent-name",
            "--channel",
            &channel.to_string(),
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            TopCommand::Channel { command: ChannelCommand::Rename { name: None, channel: Some(id), clear: true, agent_name: true } } if id == Handle::Id(channel)
        ));
        assert!(parse(&["pane", "rename", "--agent-name", "--pane", "abc"]).is_err());
        assert!(parse(&["pane", "rename", "--clear", "--agent-name"]).is_err());
        assert!(parse(&["channel", "rename", "--clear", "--agent-name"]).is_err());
    }

    #[test]
    fn an_agents_pane_name_says_when_the_persons_shows_instead() {
        let (model, pane, _) = fixture();
        let target = pane.id.to_string();
        let served = model.clone();
        let mut named = pane.clone();
        named.agent_title = Some("Lead".into());
        named.user_title = Some("Mine".into());
        let reply = named.clone();
        let (mut client, server) = serve(
            move |request| match request {
                ClientRequest::ReadWorkspaceModel => ServerMessage::Response {
                    response: ServerResponse::WorkspaceModel {
                        model: served.clone(),
                    },
                },
                ClientRequest::Rename { target, name } => {
                    assert_eq!(
                        target,
                        cagents::workspace_model::RenameTarget::Pane(Some(reply.id))
                    );
                    assert_eq!(name, "Lead");
                    renamed(Some(reply.clone()), None, true)
                }
                other => panic!("a rename sends only a read and the rename, not {other:?}"),
            },
            2,
        );
        let output = rename_pane(&mut client, Some(&target), "Lead").unwrap();
        drop(client);
        server.join().unwrap();
        assert_eq!(output.command, "pane.rename");
        assert_eq!(output.data["shown"], json!("Mine"));
        assert_eq!(output.data["by_agent"], json!(true));
        assert_eq!(
            output.human,
            format!(
                "Gave pane {} your name, but the person named it \"Mine\", which shows instead.",
                pane.id
            )
        );

        // With no pane named, the daemon names the caller's own.
        let mut own = pane.clone();
        own.agent_title = Some("Lead".into());
        own.user_title = None;
        let (mut client, server) = serve(
            move |request| match request {
                ClientRequest::Rename { target, .. } => {
                    assert_eq!(target, cagents::workspace_model::RenameTarget::Pane(None));
                    renamed(Some(own.clone()), None, true)
                }
                other => panic!("an own rename reads nothing first, not {other:?}"),
            },
            1,
        );
        let output = rename_pane(&mut client, None, "Lead").unwrap();
        drop(client);
        server.join().unwrap();
        assert_eq!(output.human, "Named your pane \"Lead\".");
    }

    #[test]
    fn clearing_a_channel_name_says_what_shows_now() {
        let (model, _, to) = fixture();
        let mut shown = model.channel(to).unwrap().clone();
        shown.title = "Release".into();
        shown.title_source = cagents::model::ChannelTitleSource::Agent;
        shown.agent_title = Some("Release".into());
        let (mut client, server) = serve(
            move |request| match request {
                ClientRequest::Rename { target, name } => {
                    assert_eq!(
                        target,
                        cagents::workspace_model::RenameTarget::Channel(Some(to))
                    );
                    assert_eq!(name, "");
                    renamed(None, Some(shown.clone()), false)
                }
                other => panic!("a channel rename sends only the rename, not {other:?}"),
            },
            1,
        );
        let output = rename_channel(&mut client, Some(to), "").unwrap();
        drop(client);
        server.join().unwrap();
        assert_eq!(output.command, "channel.rename");
        assert_eq!(
            output.human,
            format!("Removed the name for channel {to}; it shows \"Release\".")
        );
    }

    #[test]
    fn an_agent_naming_its_own_channel_hears_about_your_channel() {
        let (model, _, to) = fixture();
        let mut shown = model.channel(to).unwrap().clone();
        shown.title = "Release".into();
        shown.title_source = cagents::model::ChannelTitleSource::Agent;
        shown.agent_title = Some("Release".into());
        let reply = shown.clone();
        let (mut client, server) = serve(
            move |request| match request {
                ClientRequest::Rename { target, name } => {
                    assert_eq!(
                        target,
                        cagents::workspace_model::RenameTarget::Channel(None)
                    );
                    assert_eq!(name, "Release");
                    renamed(None, Some(reply.clone()), true)
                }
                other => panic!("an own channel rename sends only the rename, not {other:?}"),
            },
            1,
        );
        let output = rename_channel(&mut client, None, "Release").unwrap();
        drop(client);
        server.join().unwrap();
        assert_eq!(output.human, "Named your channel \"Release\".");

        // The person's name outranks the agent's, and the line says so.
        shown.title = "Mine".into();
        shown.title_source = cagents::model::ChannelTitleSource::Manual;
        assert_eq!(
            channel_renamed_line(&shown, true, true, false),
            "Gave your channel your name, but the person named it \"Mine\", which shows instead."
        );
        assert_eq!(
            channel_renamed_line(&shown, true, true, true),
            "Removed your name for your channel; it shows \"Mine\"."
        );
        assert_eq!(
            channel_renamed_line(&shown, true, false, false),
            format!(
                "Gave channel {to} your name, but the person named it \"Mine\", which shows instead."
            )
        );
    }

    #[test]
    fn a_named_pane_moves_through_the_daemon_and_says_where_it_is() {
        let (model, pane, to) = fixture();
        let target = model.agents[0].id.to_string()[..8].to_owned();
        let served = model.clone();
        let expected = pane.clone();
        let (mut client, server) = serve(
            move |request| match request {
                ClientRequest::ReadWorkspaceModel => ServerMessage::Response {
                    response: ServerResponse::WorkspaceModel {
                        model: served.clone(),
                    },
                },
                ClientRequest::MovePane {
                    pane, destination, ..
                } => {
                    assert_eq!(pane, Some(expected.id));
                    assert_eq!(destination, PaneDestination::Channel(to));
                    moved(&served, &expected, to, false)
                }
                other => panic!("a move sends only a read and the move, not {other:?}"),
            },
            2,
        );
        let output = move_pane(&mut client, Some(&target), PaneDestination::Channel(to)).unwrap();
        drop(client);
        server.join().unwrap();
        assert_eq!(output.command, "channel.move");
        assert_eq!(output.data["placement"], json!(Scope::Channel(to)));
        assert_eq!(output.data["from"], json!(model.views[0].scope));
        assert_eq!(output.data["moved"], json!(true));
        assert_eq!(output.data["created"], json!(false));
        assert_eq!(output.data["pane"], serde_json::to_value(&pane).unwrap());
        assert_eq!(
            output.human,
            format!("Moved pane \"my worker\" to channel \"channel\" ({to}) in /repo.")
        );
    }

    #[test]
    fn an_agent_moves_its_own_pane_into_a_channel_it_names() {
        let (mut model, pane, _) = fixture();
        let made = ChannelId::new();
        model.channels.push(ModelChannel {
            id: made,
            repository: "/repo/.git".into(),
            title: "Auth refactor".into(),
            title_source: Default::default(),
            ordinal: 3,
            checkout: None,
            internal: false,
            agent_title: None,
        });
        let served = model.clone();
        let expected = pane.clone();
        let (mut client, server) = serve(
            move |request| {
                let ClientRequest::MovePane {
                    pane: None,
                    destination: PaneDestination::NewChannel { title, .. },
                    ..
                } = request
                else {
                    panic!("an agent's own move names no pane and reads nothing first: {request:?}")
                };
                assert_eq!(title, "Auth refactor");
                moved(&served, &expected, made, true)
            },
            1,
        );
        let output = move_pane(
            &mut client,
            None,
            PaneDestination::NewChannel {
                id: made,
                title: "Auth refactor".into(),
            },
        )
        .unwrap();
        drop(client);
        server.join().unwrap();
        assert_eq!(output.data["created"], json!(true));
        assert_eq!(
            output.human,
            format!(
                "Created channel \"Auth refactor\" ({made}) in /repo and moved your pane into it."
            )
        );
    }

    #[test]
    fn a_pane_already_in_the_channel_says_so() {
        let (model, pane, _) = fixture();
        let Scope::Channel(here) = model.views[0].scope else {
            unreachable!()
        };
        let moved = PaneMove {
            pane,
            from: Scope::Channel(here),
            channel: model.channel(here).unwrap().clone(),
            created: false,
            sequence: 5,
            opened: false,
        };
        assert_eq!(
            moved_line(&moved, true),
            format!("Your pane is already in channel \"channel\" ({here}).")
        );
    }

    /// #3825: a line names the checkout a person opened, never the Git
    /// directory that keys the project, and a channel on a linked worktree
    /// names that worktree.
    #[test]
    fn a_move_names_the_checkout_rather_than_the_git_directory() {
        let (model, pane, to) = fixture();
        let mut moved = PaneMove {
            pane,
            from: model.views[0].scope.clone(),
            channel: model.channel(to).unwrap().clone(),
            created: false,
            sequence: 5,
            opened: false,
        };
        let line = moved_line(&moved, true);
        assert!(line.ends_with(") in /repo."), "{line}");
        assert!(!line.contains(".git"), "{line}");

        moved.channel.checkout = Some("/srv/repo-fix".into());
        assert_eq!(
            moved_line(&moved, true),
            format!("Moved your pane to channel \"channel\" ({to}) in /srv/repo-fix.")
        );

        // A folder project is its own checkout.
        moved.channel.checkout = None;
        moved.channel.repository = "/srv/notes".into();
        assert!(moved_line(&moved, true).ends_with(") in /srv/notes."));
    }

    #[test]
    fn a_refusal_keeps_the_daemons_sentence_and_an_unknown_handle_sends_no_move() {
        let sentence = "Pane 1 belongs to another session. Ask the person to move it";
        let (mut client, server) = serve(
            move |_| {
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::PermissionDenied,
                    sentence,
                    false,
                ))
            },
            1,
        );
        let error = move_pane(
            &mut client,
            None,
            PaneDestination::Channel(ChannelId::new()),
        )
        .err()
        .unwrap();
        drop(client);
        server.join().unwrap();
        assert_eq!(error.kind, "permission_denied");
        assert_eq!(error.message, sentence);

        // Anything else keeps the daemon's code and whether to try again.
        let (mut client, server) = serve(
            |_| {
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::ViewConflict,
                    "The view changed",
                    true,
                ))
            },
            1,
        );
        let error = move_pane(
            &mut client,
            None,
            PaneDestination::Channel(ChannelId::new()),
        )
        .err()
        .unwrap();
        drop(client);
        server.join().unwrap();
        assert_eq!(error.kind, "protocol");
        assert_eq!(error.details.unwrap()["retryable"], true);

        // Neither a pane's name nor enough of an ID: no session is looked for
        // by it, and nothing moves.
        for handle in ["absent", "1a2"] {
            let (model, _, to) = fixture();
            let (mut client, server) = serve(
                move |request| match request {
                    ClientRequest::ReadWorkspaceModel => ServerMessage::Response {
                        response: ServerResponse::WorkspaceModel {
                            model: model.clone(),
                        },
                    },
                    other => panic!("{handle} is taken for an ID: {other:?}"),
                },
                1,
            );
            let error = move_pane(&mut client, Some(handle), PaneDestination::Channel(to))
                .err()
                .unwrap();
            drop(client);
            server.join().unwrap();
            assert_eq!(error.kind, "not_found");
        }

        // Nor does a terminal that has gone.
        let (model, _, to) = fixture();
        let (mut client, server) = serve(
            move |request| ServerMessage::Response {
                response: match request {
                    ClientRequest::ReadWorkspaceModel => ServerResponse::WorkspaceModel {
                        model: model.clone(),
                    },
                    ClientRequest::Agent { .. } => return sessions_reply(vec![]),
                    ClientRequest::ListPage { after: None } => ServerResponse::ListedPage {
                        terminals: vec![],
                        complete: true,
                    },
                    other => panic!("an unknown terminal sends no move: {other:?}"),
                },
            },
            3,
        );
        let error = move_pane(&mut client, Some("abcd1234"), PaneDestination::Channel(to))
            .err()
            .unwrap();
        drop(client);
        server.join().unwrap();
        assert_eq!(error.kind, "not_found");
    }

    /// A terminal started from the command line, which windows show in panes
    /// of their own, moves by the ID its listing prints (#5705).
    #[test]
    fn a_terminal_no_saved_pane_shows_moves_by_its_id() {
        let (model, _, to) = fixture();
        let terminal = TerminalDescriptor::relaunchable(
            TerminalId::new(),
            LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: Vec::new(),
                working_directory: "/fixture".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            None,
        );
        let id = terminal.session.id;
        let (mut client, server) = serve(
            move |request| ServerMessage::Response {
                response: match request {
                    ClientRequest::ReadWorkspaceModel => ServerResponse::WorkspaceModel {
                        model: model.clone(),
                    },
                    ClientRequest::Agent { .. } => return sessions_reply(vec![]),
                    ClientRequest::ListPage { after: None } => ServerResponse::ListedPage {
                        terminals: vec![terminal.clone()],
                        complete: true,
                    },
                    ClientRequest::MovePane {
                        pane, destination, ..
                    } => {
                        assert_eq!(pane, Some(CardId::from_uuid(id.as_uuid())));
                        assert_eq!(destination, PaneDestination::Channel(to));
                        let mut pane = model.views[0].panes[0].clone();
                        pane.kind = CardKind::Terminal(terminal.session.clone());
                        ServerResponse::PaneMoved(PaneMove {
                            pane,
                            from: Scope::Worktree {
                                repository: "/repo/.git".into(),
                                path: "/repo".into(),
                            },
                            channel: model.channel(to).unwrap().clone(),
                            created: false,
                            sequence: model.sequence + 1,
                            opened: true,
                        })
                    }
                    other => panic!("unexpected request {other:?}"),
                },
            },
            4,
        );
        let output = move_pane(
            &mut client,
            Some(&id.to_string()[..8]),
            PaneDestination::Channel(to),
        )
        .unwrap();
        drop(client);
        server.join().unwrap();
        assert!(
            output.human.starts_with(&format!(
                "Terminal {id} now shows in channel \"channel\" ({to}) in /repo; open that channel to see it."
            )),
            "{}",
            output.human
        );
    }

    fn sessions_reply(sessions: Vec<cagents::agent_execution::directory::Member>) -> ServerMessage {
        use cagents::agent_execution::directory::{Context, Sessions};
        ServerMessage::Response {
            response: ServerResponse::Agent(cagents::agent_execution::Reply::Context(Context {
                sessions: Sessions {
                    caller: None,
                    scope: cagents::agent_execution::directory::Scope::All,
                    sessions,
                },
                lineage_channel: None,
            })),
        }
    }

    #[test]
    fn move_reports_whether_the_daemon_opened_a_new_pane() {
        for opened in [true, false] {
            let (model, old_pane, to) = fixture();
            let mut entry = super::super::sessions::tests::entry();
            entry.delegation = None;
            entry.view_scope = None;
            let session = entry.id;
            let target = session.to_string()[..8].to_owned();
            let served = model.clone();
            let (mut client, server) = serve(
                move |request| match request {
                    ClientRequest::ReadWorkspaceModel => ServerMessage::Response {
                        response: ServerResponse::WorkspaceModel {
                            model: served.clone(),
                        },
                    },
                    ClientRequest::Agent { .. } => {
                        sessions_reply(vec![super::super::sessions::tests::live(entry.clone())])
                    }
                    ClientRequest::ListPage { after: None } => ServerMessage::Response {
                        response: ServerResponse::ListedPage {
                            terminals: Vec::new(),
                            complete: true,
                        },
                    },
                    ClientRequest::MovePane {
                        pane, destination, ..
                    } => {
                        assert_eq!(pane, Some(CardId::from_uuid(session.as_uuid())));
                        assert_eq!(destination, PaneDestination::Channel(to));
                        let mut pane = served.views[0].panes[0].clone();
                        if opened {
                            pane.id = CardId::new();
                        }
                        let CardKind::Terminal(terminal) = pane.kind else {
                            unreachable!()
                        };
                        pane.kind = CardKind::Chat(cagents::chat::Session {
                            id: session,
                            launch: cagents::chat::Launch {
                                provider: Provider::Claude,
                                session_id: Some("resumed thread".into()),
                                recipe: LaunchRecipe {
                                    program: "claude".into(),
                                    ..terminal.launch
                                },
                                draft_model: None,
                            },
                            proof: terminal.continuity.live_proof(),
                            terminal: None,
                            owned_codex_listener: None,
                            native_continuity: Default::default(),
                        });
                        ServerMessage::Response {
                            response: ServerResponse::PaneMoved(PaneMove {
                                pane,
                                from: Scope::Worktree {
                                    repository: "/repo/.git".into(),
                                    path: "/repo".into(),
                                },
                                channel: served.channel(to).unwrap().clone(),
                                created: false,
                                sequence: served.sequence + 1,
                                opened,
                            }),
                        }
                    }
                    other => panic!("unexpected request {other:?}"),
                },
                4,
            );
            let output =
                move_pane(&mut client, Some(&target), PaneDestination::Channel(to)).unwrap();
            drop(client);
            server.join().unwrap();
            assert_eq!(output.data["opened"], json!(opened));
            assert_eq!(output.data["moved"], json!(true));
            if opened {
                assert_eq!(
                    output.human,
                    format!(
                        "Session {session} had no pane. It now shows in channel \"channel\" ({to}) in /repo; open that channel to see it."
                    )
                );
            } else {
                assert_eq!(output.data["pane"]["id"], json!(old_pane.id));
                assert!(output.human.starts_with("Moved"), "{}", output.human);
                assert!(!output.human.contains("had no pane"));
            }
        }
    }

    fn file_opened(model: &WorkspaceModel, channel: ChannelId, opened: bool) -> ServerMessage {
        let pane = Pane {
            id: CardId::new(),
            title: "lib.rs".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: CardKind::Repository(cagents::model::RepositoryView {
                project: cagents::model::ProjectId::from_uuid(uuid::Uuid::nil()),
                repository: "/repo/.git".into(),
                worktree: "/repo".into(),
                selected_file: Some("src/lib.rs".into()),
                reveal: None,
            }),
            scope: None,
        };
        ServerMessage::Response {
            response: ServerResponse::FileOpened(Box::new(cagents::workspace_model::FileOpened {
                pane,
                channel: model.channel(channel).unwrap().clone(),
                path: "src/lib.rs".into(),
                opened,
                sequence: 9,
            })),
        }
    }

    #[test]
    fn pane_open_parses_a_file_and_an_optional_line() {
        let parse = |arguments: &[&str]| {
            Cli::try_parse_from(std::iter::once("cagents").chain(arguments.iter().copied()))
        };
        let target = |arguments: &[&str]| match parse(arguments).unwrap().command {
            TopCommand::Pane {
                command: PaneCommand::Open { target, channel },
            } => (
                target.path,
                target.line.map(std::num::NonZeroU32::get),
                channel,
            ),
            other => panic!("not a pane open: {other:?}"),
        };
        assert_eq!(
            target(&["pane", "open", "src/lib.rs"]),
            ("src/lib.rs".into(), None, None)
        );
        assert_eq!(
            target(&["pane", "open", "src/lib.rs:120"]),
            ("src/lib.rs".into(), Some(120), None)
        );
        // A compiler's `PATH:LINE:COLUMN` opens at the line.
        assert_eq!(
            target(&["pane", "open", "src/lib.rs:120:5"]),
            ("src/lib.rs".into(), Some(120), None)
        );
        // Only digits after the last colon are a line.
        assert_eq!(
            target(&["pane", "open", "notes:draft.md"]),
            ("notes:draft.md".into(), None, None)
        );
        assert_eq!(
            target(&["pane", "open", "build.log:"]),
            ("build.log:".into(), None, None)
        );
        // A file whose own name ends that way is the file.
        let directory = tempfile::tempdir().unwrap();
        let odd = directory.path().join("report:12");
        std::fs::write(&odd, "").unwrap();
        let odd = odd.to_str().unwrap();
        assert_eq!(target(&["pane", "open", odd]), (odd.into(), None, None));
        let channel = ChannelId::new();
        assert_eq!(
            target(&["pane", "open", "a.rs:3", "--channel", &channel.to_string()]),
            ("a.rs".into(), Some(3), Some(Handle::Id(channel)))
        );
        assert!(parse(&["pane", "open"]).is_err());
        assert!(parse(&["pane", "open", ""]).is_err());
        let error = parse(&["pane", "open", "a.rs:0"]).unwrap_err().to_string();
        assert!(error.contains("lines count from 1"), "{error}");
        let error = parse(&["pane", "open", "a.rs:4294967296"])
            .unwrap_err()
            .to_string();
        assert!(error.contains("too large"), "{error}");
    }

    #[test]
    fn pane_open_sends_the_file_from_here_and_says_where_it_opened() {
        let (model, _, to) = fixture();
        let served = model.clone();
        let (mut client, server) = serve(
            move |request| match request {
                ClientRequest::OpenFile(request) => {
                    assert_eq!(request.path, std::path::Path::new("/repo/src/lib.rs"));
                    assert_eq!(request.line, Some(120));
                    assert_eq!(request.channel, None);
                    file_opened(&served, to, true)
                }
                other => panic!("an open sends only the open, not {other:?}"),
            },
            1,
        );
        let target = FileTarget {
            path: "src/lib.rs".into(),
            line: std::num::NonZeroU32::new(120),
        };
        let output = open_file(&mut client, "/repo".as_ref(), target.clone(), None).unwrap();
        drop(client);
        server.join().unwrap();
        assert_eq!(output.command, "pane.open");
        assert_eq!(
            output.human,
            format!("Opened src/lib.rs at line 120 in a pane in channel \"channel\" ({to}).")
        );
        assert_eq!(output.data["opened"], json!(true));
        assert_eq!(output.data["line"], json!(120));
        assert_eq!(output.data["channel"], json!(to));

        // Another channel is named, and a file already open says where.
        let served = model.clone();
        let (mut client, server) = serve(
            move |request| match request {
                ClientRequest::OpenFile(request) => {
                    assert_eq!(request.channel, Some(to));
                    file_opened(&served, to, false)
                }
                other => panic!("an open sends only the open, not {other:?}"),
            },
            1,
        );
        let output = open_file(&mut client, "/elsewhere".as_ref(), target, Some(to)).unwrap();
        drop(client);
        server.join().unwrap();
        assert_eq!(
            output.human,
            format!(
                "src/lib.rs was already open in channel \"channel\" ({to}); it goes to line 120 unless the user is typing in it."
            )
        );

        let served = model.clone();
        let (mut client, server) = serve(move |_| file_opened(&served, to, true), 1);
        let target = FileTarget {
            path: "/repo/src/lib.rs".into(),
            line: None,
        };
        let output = open_file(&mut client, "/elsewhere".as_ref(), target, Some(to)).unwrap();
        drop(client);
        server.join().unwrap();
        assert_eq!(
            output.human,
            format!("Opened src/lib.rs in a pane in channel \"channel\" ({to}).")
        );
    }

    #[test]
    fn pane_open_keeps_the_daemons_refusal_as_its_sentence() {
        let (mut client, server) = serve(
            |_| {
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "/etc/passwd isn't a file of this channel's project, so it can't open in a pane there. Open a file in the project or one of its worktrees",
                    false,
                ))
            },
            1,
        );
        let target = FileTarget {
            path: "/etc/passwd".into(),
            line: None,
        };
        let error = open_file(&mut client, "/repo".as_ref(), target, None)
            .err()
            .unwrap();
        drop(client);
        server.join().unwrap();
        assert_eq!(error.kind, "invalid_target");
        assert!(
            error
                .message
                .contains("isn't a file of this channel's project")
        );
    }

    #[test]
    fn arranging_commands_parse_one_place_a_width_and_an_optional_target() {
        let parse = |arguments: &[&str]| {
            Cli::try_parse_from(std::iter::once("cagents").chain(arguments.iter().copied()))
        };
        assert!(matches!(
            parse(&["pane", "order", "--last"]).unwrap().command,
            TopCommand::Pane {
                command: PaneCommand::Order {
                    pane: None,
                    last: true,
                    ..
                }
            }
        ));
        assert!(matches!(
            parse(&["pane", "order", "--pane", "lead", "--after", "docs"]).unwrap().command,
            TopCommand::Pane { command: PaneCommand::Order { pane: Some(pane), after: Some(after), .. } }
                if pane == "lead" && after == "docs"
        ));
        // Exactly one place.
        assert!(parse(&["pane", "order", "--pane", "lead"]).is_err());
        assert!(parse(&["pane", "order", "lead", "--first"]).is_err());
        assert!(parse(&["pane", "order", "--first", "--last"]).is_err());
        assert!(matches!(
            parse(&["pane", "width", "50%"]).unwrap().command,
            TopCommand::Pane { command: PaneCommand::Width { width, pane: None } } if width == 0.5
        ));
        assert!(matches!(
            parse(&["pane", "width", "1/2", "--pane", "lead"]).unwrap().command,
            TopCommand::Pane { command: PaneCommand::Width { width, pane: Some(pane) } }
                if width == 0.5 && pane == "lead"
        ));
        assert!(parse(&["pane", "width"]).is_err());
        assert!(parse(&["pane", "width", "lead", "1/2"]).is_err());
        // A width too narrow for every window is a usage error, before
        // anything is sent.
        let error = parse(&["pane", "width", "25%"]).unwrap_err();
        assert!(error.to_string().contains("from a third"), "{error}");
        let channel = ChannelId::new();
        let cli = parse(&["channel", "order", "--before", &channel.to_string()]).unwrap();
        assert!(matches!(
            cli.command,
            TopCommand::Channel { command: ChannelCommand::Order { channel: None, before: Some(before), .. } }
                if before == Handle::Id(channel)
        ));
        assert!(parse(&["channel", "order", &channel.to_string(), "--first"]).is_err());
        assert!(matches!(
            parse(&["channel", "order", "--channel", &channel.to_string(), "--first"]).unwrap().command,
            TopCommand::Channel { command: ChannelCommand::Order { channel: Some(named), first: true, .. } }
                if named == Handle::Id(channel)
        ));
        assert!(matches!(
            parse(&["project", "order", "/work/a", "--first"])
                .unwrap()
                .command,
            TopCommand::Project {
                command: ProjectCommand::Order { first: true, .. }
            }
        ));
        assert!(parse(&["project", "order", "--first"]).is_err());
        assert_eq!(place(Some(1), None, false), Place::Before(1));
        assert_eq!(place(None, Some(1), false), Place::After(1));
        assert_eq!(place::<u8>(None, None, true), Place::First);
        assert_eq!(place::<u8>(None, None, false), Place::Last);
    }

    #[test]
    fn a_daemon_without_arranging_is_told_to_restart_and_sent_nothing() {
        let (mut client, server) = serve(|request| panic!("unexpected {request:?}"), 0);
        let Err(error) = arrange(
            &mut client,
            Arrangement::PaneOrder {
                pane: None,
                place: Place::First,
            },
            true,
        ) else {
            panic!("an older daemon arranged a pane");
        };
        assert_eq!(error.kind, "unsupported");
        assert!(
            error
                .message
                .starts_with("The running background service is older than this command."),
            "{}",
            error.message
        );
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn arranging_says_how_the_strip_channels_or_projects_now_read() {
        use cagents::workspace_model::arrange::ArrangedItem;
        let item = |id: &str, name: &str| ArrangedItem {
            id: id.into(),
            name: name.into(),
        };
        let mut arranged = Arranged {
            target: "b".into(),
            order: vec![item("a", "Docs"), item("b", "Lead")],
            width: None,
            changed: true,
            sequence: 3,
        };
        assert_eq!(
            arranged_line(&arranged, "pane", true, false),
            "Moved your pane \"Lead\". The strip now reads: \"Docs\", \"Lead\"."
        );
        assert_eq!(
            arranged_line(&arranged, "channel", false, false),
            "Moved the channel \"Lead\". Its project now lists: \"Docs\", \"Lead\"."
        );
        arranged.changed = false;
        assert_eq!(
            arranged_line(&arranged, "project", false, false),
            "The project \"Lead\" is already there. The sidebar lists: \"Docs\", \"Lead\"."
        );
        arranged.width = Some(1.0 / 3.0);
        assert_eq!(
            arranged_line(&arranged, "pane", true, true),
            "Your pane \"Lead\" is already 33% of the strip."
        );
        arranged.changed = true;
        assert_eq!(
            arranged_line(&arranged, "pane", false, true),
            "The pane \"Lead\" is now 33% of the strip."
        );
    }

    #[test]
    fn pane_list_parses_options_and_aliases() {
        let parse = |arguments: &[&str]| {
            Cli::parse_arguments(std::iter::once("cagents").chain(arguments.iter().copied()))
        };
        assert!(matches!(
            parse(&["pane", "list"]).unwrap().command,
            TopCommand::Pane {
                command: PaneCommand::List {
                    channel: None,
                    all: false,
                    limit: None
                }
            }
        ));
        assert!(matches!(
            parse(&["panes", "ls", "--all", "--limit", "5"])
                .unwrap()
                .command,
            TopCommand::Pane {
                command: PaneCommand::List {
                    channel: None,
                    all: true,
                    limit: Some(5)
                }
            }
        ));
        assert!(matches!(
            parse(&["pane", "ls", "--channel", "Main"]).unwrap().command,
            TopCommand::Pane {
                command: PaneCommand::List {
                    channel: Some(Handle::Named(name)),
                    all: false,
                    limit: None
                }
            } if name == "Main"
        ));
        assert!(parse(&["pane", "list", "--channel", "Main", "--all"]).is_err());
    }

    #[test]
    fn pane_list_renders_kinds_prefixes_positions_filtering_and_json() {
        let (mut model, terminal_pane, other_channel_id) = fixture();
        let main_channel_id = model.channels[0].id;
        model.channels[0].title = "Main".into();
        model.channels[0].ordinal = 10;
        model.channels[1].title = "Internal Bot".into();
        model.channels[1].ordinal = 5;
        model.channels[1].internal = true;

        let editor_id: CardId = "abcdef00-0000-4000-8000-000000000001".parse().unwrap();
        let browser_id: CardId = "abcdef00-1000-4000-8000-000000000002".parse().unwrap();
        let editor_pane = Pane {
            id: editor_id,
            title: "lib.rs".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.4,
            kind: CardKind::Repository(cagents::model::RepositoryView {
                project: cagents::model::ProjectId::new(),
                repository: "/repo/.git".into(),
                worktree: "/repo".into(),
                selected_file: Some("src/lib.rs".into()),
                reveal: None,
            }),
            scope: None,
        };
        let browser_pane = Pane {
            id: browser_id,
            title: "Local".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: CardKind::Browser(cagents::model::BrowserSession {
                id: cagents::model::BrowserId::new(),
                current_url: "http://localhost:3000/dashboard".parse().unwrap(),
                history: vec!["http://localhost:3000/dashboard".parse().unwrap()],
                history_index: 0,
                scroll_x: 0.0,
                scroll_y: 0.0,
                fidelity: cagents::model::BrowserRestoreFidelity::UrlOnly,
            }),
            scope: None,
        };
        model.views[0].panes.push(editor_pane.clone());
        model.views.push(View {
            scope: Scope::Channel(other_channel_id),
            revision: 1,
            panes: vec![browser_pane.clone()],
            retired: vec![],
            chat_pane_successions: Vec::new(),
        });

        // Default listing excludes internal automation channels and still uses
        // prefixes unique across the whole workspace model (so `abcdef00-0`
        // won't collide with `browser_pane`'s `abcdef00-1`).
        let output = listed_panes(&model, None, false, None, "cagents", 120).unwrap();
        assert_eq!(output.command, "pane.list");
        assert_eq!(output.data["panes"].as_array().unwrap().len(), 2);
        assert_eq!(output.data["panes"][0]["id"], terminal_pane.id.to_string());
        assert_eq!(output.data["panes"][0]["kind"], "terminal");
        assert_eq!(output.data["panes"][0]["position"], 1);
        assert_eq!(output.data["panes"][0]["strip_len"], 2);
        assert_eq!(output.data["panes"][1]["id"], editor_id.to_string());
        assert_eq!(output.data["panes"][1]["kind"], "editor");
        assert_eq!(output.data["panes"][1]["file"], "src/lib.rs");
        assert_eq!(output.data["panes"][1]["position"], 2);
        assert!(output.data.get("omitted").is_none());
        assert!(
            output.human.contains("PANE")
                && output.human.contains("KIND")
                && output.human.contains("TITLE")
                && output.human.contains("CHANNEL")
                && output.human.contains("POS")
                && output.human.contains("WIDTH"),
            "{}",
            output.human
        );
        assert!(
            output.human.contains("abcdef00-0  editor    src/lib.rs"),
            "{}",
            output.human
        );
        assert!(
            output.human.contains("1/2") && output.human.contains("60%"),
            "{}",
            output.human
        );
        assert!(
            output.human.contains("2/2") && output.human.contains("40%"),
            "{}",
            output.human
        );
        assert!(!output.human.contains("Internal Bot"), "{}", output.human);

        // Prefixes printed by `pane list` resolve back through `find_pane`.
        assert_eq!(find_pane(&model, "abcdef00-0").unwrap().1, &editor_pane);
        assert_eq!(find_pane(&model, "abcdef00-1").unwrap().1, &browser_pane);
        assert_eq!(find_pane(&model, "abcdef00").unwrap_err().kind, "ambiguous");

        // `--all` includes internal channels.
        let all = listed_panes(&model, None, true, None, "cagents", 120).unwrap();
        assert_eq!(all.data["panes"].as_array().unwrap().len(), 3);
        assert!(
            all.human.contains("abcdef00-1  browser   localhost:3000"),
            "{}",
            all.human
        );
        assert!(all.human.contains("Internal Bot"), "{}", all.human);

        // `--channel` filters by channel name or ID.
        let by_name = listed_panes(
            &model,
            Some(Handle::Named("Main".into())),
            false,
            None,
            "cagents",
            120,
        )
        .unwrap();
        assert_eq!(by_name.data["panes"].as_array().unwrap().len(), 2);
        let by_id = listed_panes(
            &model,
            Some(Handle::Id(other_channel_id)),
            false,
            None,
            "cagents",
            120,
        )
        .unwrap();
        assert_eq!(by_id.data["panes"].as_array().unwrap().len(), 1);
        assert_eq!(by_id.data["panes"][0]["kind"], "browser");
        // No session panes in this channel -> SESSION column is omitted.
        assert!(!by_id.human.contains("SESSION"), "{}", by_id.human);

        // `--limit` paginates both human output and JSON.
        let limited = listed_panes(
            &model,
            Some(Handle::Id(main_channel_id)),
            false,
            Some(1),
            "cagents",
            120,
        )
        .unwrap();
        assert_eq!(limited.data["panes"].as_array().unwrap().len(), 1);
        assert_eq!(limited.data["omitted"], 1);
        assert!(limited.human.contains("+1 more pane"), "{}", limited.human);
        assert!(
            limited.human.contains(&format!(
                "`cagents pane list --channel {main_channel_id} --limit 0`"
            )),
            "{}",
            limited.human
        );

        // Empty model prints "No panes".
        let empty = listed_panes(
            &WorkspaceModel::default(),
            None,
            false,
            None,
            "cagents",
            120,
        )
        .unwrap();
        assert_eq!(empty.human, "No panes");
        assert_eq!(empty.data["panes"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn find_pane_and_pane_list_handle_cross_namespace_prefix_collisions() {
        let (mut model, mut terminal_pane, _) = fixture();
        // Bug A: one pane's `pane.id` collides with another pane's `session_id`
        // on the first 8 chars; neither self-collides, and both are ambiguous
        // at the shared prefix while unambiguous once expanded past the hyphen.
        let agent_id: AgentId = "11112222-0000-4000-8000-000000000001".parse().unwrap();
        model.agents[0].id = agent_id;
        terminal_pane.id = CardId::from_uuid(agent_id.as_uuid());
        let shared_session: TerminalId = "cafe0000-1000-4000-8000-000000000002".parse().unwrap();
        let CardKind::Terminal(session) = &mut terminal_pane.kind else {
            unreachable!()
        };
        session.id = shared_session;
        model.agents[0].session = Some(HostedSession::Terminal(session.clone()));
        model.views[0].panes[0] = terminal_pane.clone();

        let editor_pane = Pane {
            id: "cafe0000-2000-4000-8000-000000000003".parse().unwrap(),
            title: "main.rs".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: CardKind::Repository(cagents::model::RepositoryView {
                project: cagents::model::ProjectId::new(),
                repository: "/repo/.git".into(),
                worktree: "/repo".into(),
                selected_file: Some("src/main.rs".into()),
                reveal: None,
            }),
            scope: None,
        };
        model.views[0].panes.push(editor_pane.clone());

        assert_eq!(find_pane(&model, "cafe0000").unwrap_err().kind, "ambiguous");
        assert!(
            find_pane(&model, "cafe0000")
                .unwrap_err()
                .message
                .contains("matches more than one pane")
        );
        assert_eq!(find_pane(&model, "cafe0000-1").unwrap().1, &terminal_pane);
        assert_eq!(find_pane(&model, "cafe0000-2").unwrap().1, &editor_pane);

        // `pane_list_human` abbreviates PANE and SESSION against the combined
        // universe so neither column emits the ambiguous `cafe0000` prefix.
        let listed = listed_panes(&model, None, false, None, "cagents", 120).unwrap();
        assert!(listed.human.contains("cafe0000-1"), "{}", listed.human);
        assert!(listed.human.contains("cafe0000-2"), "{}", listed.human);

        // A pane whose `pane.id == session_id` does not self-collide on prefix.
        let mut self_same = model.clone();
        self_same.agents.clear();
        let same_uuid = uuid::Uuid::parse_str("deadbeef-0000-4000-8000-000000000009").unwrap();
        let mut self_pane = terminal_pane.clone();
        self_pane.id = CardId::from_uuid(same_uuid);
        if let CardKind::Terminal(s) = &mut self_pane.kind {
            s.id = TerminalId::from_uuid(same_uuid);
        }
        self_same.views[0].panes = vec![self_pane.clone()];
        assert_eq!(find_pane(&self_same, "deadbeef").unwrap().1, &self_pane);

        // Bug B: open agent ID prefix collides with an unrelated editor pane.
        let mut colliding_editor = editor_pane.clone();
        colliding_editor.id = "11112222-9000-4000-8000-000000000004".parse().unwrap();
        model.views[0].panes.push(colliding_editor.clone());

        // Agent has a canonical pane AND colliding_editor shares `11112222` ->
        // ambiguous at the shared prefix, distinct once extended.
        assert_eq!(find_pane(&model, "11112222").unwrap_err().kind, "ambiguous");
        assert_eq!(find_pane(&model, "11112222-0").unwrap().1, &terminal_pane);
        assert_eq!(
            find_pane(&model, "11112222-9").unwrap().1,
            &colliding_editor
        );

        // Headless open agent (no pane in `model.views`) + distinct editor pane
        // sharing prefix -> resolves to the editor pane, and `pane_list_human`
        // still expands the editor's prefix past the open agent's ID.
        let mut headless = model.clone();
        headless.views[0].panes = vec![colliding_editor.clone()];
        assert_eq!(
            find_pane(&headless, "11112222").unwrap().1,
            &colliding_editor
        );
        let headless_listed = listed_panes(&headless, None, false, None, "cagents", 120).unwrap();
        assert!(
            headless_listed.human.contains("11112222-9"),
            "{}",
            headless_listed.human
        );

        // Canonical-agent security invariant: a replaced/unproved card whose
        // `pane.id == CardId::from_uuid(agent.id)` is NEVER returned by prefix.
        let mut unproved = model.clone();
        let mut bad_card = terminal_pane.clone();
        if let CardKind::Terminal(s) = &mut bad_card.kind {
            s.id = TerminalId::new();
        }
        unproved.views[0].panes = vec![bad_card];
        assert_eq!(
            find_pane(&unproved, "11112222").unwrap_err().kind,
            "not_found"
        );
    }

    #[test]
    fn pane_list_covers_worktrees_pull_requests_and_channel_edge_cases() {
        let (mut model, _, other_channel_id) = fixture();
        model.channels[0].title = "Alpha".into();
        model.channels[1].title = "Empty".into();
        // `other_channel_id` has no view in `model.views`.
        let empty = listed_panes(
            &model,
            Some(Handle::Id(other_channel_id)),
            false,
            None,
            "cagents",
            120,
        )
        .unwrap();
        assert_eq!(empty.human, "No panes");
        assert_eq!(empty.data["panes"].as_array().unwrap().len(), 0);

        // Missing channel returns not_found.
        assert_eq!(
            listed_panes(
                &model,
                Some(Handle::Named("NoSuchChannel".into())),
                false,
                None,
                "cagents",
                120,
            )
            .err()
            .unwrap()
            .kind,
            "not_found"
        );

        // Ambiguous channel title returns ambiguous.
        let mut dup = model.clone();
        dup.channels[1].title = "Alpha".into();
        assert_eq!(
            listed_panes(
                &dup,
                Some(Handle::Named("Alpha".into())),
                false,
                None,
                "cagents",
                120,
            )
            .err()
            .unwrap()
            .kind,
            "ambiguous"
        );

        // Worktree view and PullRequests pane with default title + selected PR.
        let pr_pane = Pane {
            id: "feed1234-0000-4000-8000-000000000001".parse().unwrap(),
            title: "Pull requests".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: CardKind::PullRequests(cagents::model::PullRequestView {
                repository: "/repo/.git".into(),
                selected_number: Some(42),
                file_panel_width: None,
                file_panel_collapsed: None,
            }),
            scope: None,
        };
        model.views.push(View {
            scope: Scope::Worktree {
                repository: "/repo/.git".into(),
                path: "/repo/.worktrees/review".into(),
            },
            revision: 1,
            panes: vec![pr_pane],
            retired: vec![],
            chat_pane_successions: Vec::new(),
        });
        let listed = listed_panes(&model, None, false, None, "cagents", 120).unwrap();
        let panes = listed.data["panes"].as_array().unwrap();
        assert_eq!(panes.len(), 2);
        // Channel views come before worktree views.
        assert_eq!(panes[1]["kind"], "pull_requests");
        assert_eq!(panes[1]["title"], "PR #42");
        assert_eq!(panes[1]["pull_request"], 42);
        assert_eq!(panes[1]["worktree"], "/repo/.worktrees/review");
        assert!(listed.human.contains("PR #42"), "{}", listed.human);
        assert!(
            listed.human.contains("/repo/.worktrees/review"),
            "{}",
            listed.human
        );
    }
}
