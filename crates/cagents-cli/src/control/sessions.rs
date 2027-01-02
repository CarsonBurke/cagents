use super::fields::{self, Detail, Row as Fields};
use super::format::listing_output;
use super::*;
use cagents::agent::standing::Standing;
use cagents::agent_execution::{
    Operation, Reply,
    directory::{
        Entry, Listed as Selection, Listing as DaemonListing, Member, Members, Owner,
        PanePlacement, PromptCache, Relation, Scope, SessionAccount, Sessions, Shown, Surface,
        TtlBasis, UsageLimit, WakeCost, Warmth,
    },
};
use cagents::control::grammar::sessions::*;
use cagents::model::ChannelId;
use cagents::workspace_model::primary_checkout;

mod elsewhere;
use elsewhere::{Elsewhere, Remote};
use unicode_width::UnicodeWidthStr;

/// Who is calling, and which other sessions share its channel or checkout.
pub(super) fn whoami(arguments: FieldsArgs) -> Result<CommandOutput, AppError> {
    let directory = read(Scope::Containing(current_directory()?))?;
    let peers = related(&directory);
    let now = now_ms();
    Ok(listing_output(
        "whoami",
        &directory,
        super::human_output(),
        |directory| {
            whoami_human(
                directory,
                &peers,
                &super::format::program(),
                Bounds::new(None),
                now,
            )
        },
        |directory| {
            listing_json(
                json!({ "scope": fields::word(&directory.scope) }),
                directory.caller.iter().chain(peers.iter().copied()),
                None,
                &arguments.fields,
                now,
            )
        },
    ))
}

/// The sessions `whoami` lists beside the caller: its relatives, and peers
/// in its channel or checkout; everyone in scope for a caller outside
/// cagents.
fn related(directory: &Sessions) -> Vec<&Member> {
    let channel = directory.caller.as_ref().and_then(|me| me.session.channel);
    directory
        .sessions
        .iter()
        .filter(|member| {
            let entry = &member.session;
            directory.caller.is_none()
                || entry.relation != Relation::Peer
                || channel.is_some() && entry.channel == channel
                || shares_checkout(directory, entry)
        })
        .collect()
}

/// The caller first, then `peers`, in one listing cut to `bounds`, then
/// what to run next. `program` names this CLI in those commands.
fn whoami_human(
    directory: &Sessions,
    peers: &[&Member],
    program: &str,
    bounds: Bounds,
    now: u64,
) -> String {
    let channel = directory.caller.as_ref().and_then(|me| me.session.channel);
    let (shown, omitted) = ranked(
        directory.caller.iter().chain(peers.iter().copied()),
        beside(directory),
        bounds.rows,
    );
    let nowhere = Elsewhere::default();
    let more = omitted_line(&omitted, &nowhere);
    let left_out = more.is_some();
    let listed = list_human(
        shown.into_iter().map(Row::from),
        channel,
        None,
        more,
        bounds,
        now,
    );
    let human = match &directory.caller {
        Some(_) => listed.text,
        None if peers.is_empty() => "Not running inside a cagents chat or terminal".to_owned(),
        None => format!(
            "Not running inside a cagents chat or terminal\n\n{}",
            listed.text
        ),
    };
    let mut steps = Vec::new();
    if left_out {
        steps.push((format!("{program} ls --limit 0"), "lists all of them here"));
    }
    steps.extend(conversing(program, peers.iter().copied(), &nowhere));
    if channel.is_some() {
        steps.push((
            format!("{program} ls --channel"),
            "lists your channel, including chats that ended",
        ));
    }
    with_hint(human, &steps, bounds.width)
}

/// How to read and message the listed `sessions`, and to look up what agents
/// ask each other most, where any has a conversation to read; a plain shell
/// has none.
fn conversing<'a>(
    program: &str,
    mut sessions: impl Iterator<Item = &'a Member>,
    elsewhere: &Elsewhere,
) -> Vec<(String, &'static str)> {
    if sessions.any(|member| !elsewhere.is_shell(member)) {
        vec![
            (format!("{program} transcript SESSION"), "reads one"),
            (format!("{program} send SESSION MESSAGE"), "messages one"),
            (
                format!("{program} work show 123"),
                "says who holds pull request 123",
            ),
        ]
    } else {
        Vec::new()
    }
}

/// `human`, then a hint of `steps` where there are any, its lines no
/// wider than `width`.
fn with_hint(mut human: String, steps: &[(String, &str)], width: usize) -> String {
    if !steps.is_empty() {
        human.push('\n');
        human.push_str(&super::budget::hint(steps, width));
    }
    human
}

/// How much of a listing its human text shows: how many rows, and how many
/// columns each takes.
#[derive(Debug, Clone, Copy)]
pub(super) struct Bounds {
    pub rows: usize,
    pub width: usize,
}

impl Bounds {
    /// `limit` rows, as `--limit` gives them, as wide as standard output.
    fn new(limit: Option<usize>) -> Self {
        Self {
            rows: super::budget::rows(limit),
            width: super::budget::line_width(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct WatchOptions {
    interval: Duration,
    json_output: bool,
    clear_screen: bool,
}

/// Whether `cagents ls --watch` may emit ANSI screen-clearing sequences:
/// only when standard output is a terminal with a non-empty, non-`dumb`
/// `TERM`.
fn supports_clear_screen(is_terminal: bool, term: Option<&str>) -> bool {
    is_terminal
        && term.is_some_and(|term| {
            let term = term.trim();
            !term.is_empty() && !term.eq_ignore_ascii_case("dumb")
        })
}

/// Re-run `cagents ls` at `interval`, emitting a new frame only when the
/// rendered snapshot changes.
pub(super) fn watch(
    arguments: &SessionsArgs,
    interval: Duration,
    json_output: bool,
) -> Result<(), AppError> {
    let stdout = io::stdout();
    let clear_screen =
        supports_clear_screen(stdout.is_terminal(), std::env::var("TERM").ok().as_deref());
    let mut writer = io::BufWriter::new(stdout.lock());
    watch_loop(
        || list(arguments.clone()),
        &mut writer,
        WatchOptions {
            interval,
            json_output,
            clear_screen,
        },
        |duration| {
            thread::sleep(duration);
            true
        },
    )
}

fn watch_loop(
    mut fetch: impl FnMut() -> Result<CommandOutput, AppError>,
    writer: &mut impl Write,
    options: WatchOptions,
    mut wait: impl FnMut(Duration) -> bool,
) -> Result<(), AppError> {
    let mut last_emitted: Option<String> = None;
    loop {
        let mut output = fetch()?;
        let frame = if options.json_output {
            super::withhold_launch_environments(&mut output.data);
            json!({ "ok": true, "command": output.command, "data": output.data }).to_string()
        } else {
            output.human
        };
        if last_emitted.as_deref() != Some(frame.as_str()) {
            let write_result = if options.json_output {
                writeln!(writer, "{frame}").and_then(|()| writer.flush())
            } else if options.clear_screen {
                let secs = options.interval.as_secs();
                writeln!(
                    writer,
                    "\x1b[2J\x1b[HWatching chats and terminals every {secs}s (Ctrl-C to stop)\n\n{frame}"
                )
                .and_then(|()| writer.flush())
            } else {
                let prefix = if last_emitted.is_some() { "---\n" } else { "" };
                writeln!(writer, "{prefix}{frame}").and_then(|()| writer.flush())
            };
            if let Err(error) = write_result {
                if error.kind() == io::ErrorKind::BrokenPipe {
                    return Ok(());
                }
                return Err(AppError::new("io", error));
            }
            last_emitted = Some(frame);
        }
        if !wait(options.interval) {
            return Ok(());
        }
    }
}

pub(super) fn list(arguments: SessionsArgs) -> Result<CommandOutput, AppError> {
    let limit = arguments.limit;
    let filter = cagents::agent_execution::topology::SessionFilter {
        provider: arguments.provider,
        attention: arguments.attention,
    };
    if let Some(channel) = arguments.channel.as_deref() {
        return members(
            super::channels::named_scope(channel)?,
            arguments.all,
            limit,
            filter,
            &arguments.fields.fields,
        );
    }
    let human = super::human_output();
    let linked_devices = linked_devices_mode(&arguments, cagents::device::is_remote(), human);
    let counts_elsewhere = linked_devices == LinkedDevices::Count;
    let containing = !arguments.all && arguments.project.is_none();
    let (scope, mut again) = if arguments.all {
        (Scope::All, "ls --all".to_owned())
    } else if let Some(project) = arguments.project {
        let again = format!(
            "ls --project {}",
            super::format::shell_word(&project.to_string_lossy())
        );
        (Scope::Project(super::project_argument(project)?), again)
    } else {
        (Scope::Containing(current_directory()?), "ls".to_owned())
    };
    if let Some(provider) = filter.provider {
        again.push_str(&format!(" --provider {}", provider.executable()));
    }
    if filter.attention {
        again.push_str(" --attention");
    }
    let selected = &arguments.fields.fields;
    let channel_titles_wanted = arguments.rollup && human;
    // The daemon leaves sessions only `--all` shows out of this read, and
    // says how many.
    let Found {
        listing: DaemonListing::Sessions(listing),
        answerers_left_out,
        devices,
        omitted_devices,
        channel_titles,
    } = read_listing(
        Selection::Scope(scope),
        arguments.all,
        channel_titles_wanted,
        linked_devices,
    )?
    else {
        return Err(unexpected_reply());
    };
    let mut directory = listing.context.into_sessions();
    let mut elsewhere = Elsewhere::join(devices, &mut directory);
    if counts_elsewhere {
        elsewhere.count_only(&mut directory, filter);
    }
    let known_channels = if channel_titles_wanted {
        directory_channels(&directory)
    } else {
        Vec::new()
    };
    let directory = filter.filter_sessions(directory);
    if arguments.tree {
        let topology = cagents::agent_execution::topology::build_topology(&directory);
        let scope_word = fields::word(&directory.scope);
        return Ok(listing_output(
            "sessions",
            &topology,
            human,
            |topology| {
                append_omitted_devices(
                    topology_human(topology),
                    &omitted_devices,
                    &super::format::program(),
                )
            },
            |topology| {
                json!({
                    "scope": scope_word,
                    "topology": topology,
                })
            },
        ));
    }
    if arguments.rollup {
        let report = cagents::agent_execution::topology::build_rollup_at(&directory, now_ms());
        let scope_word = fields::word(&directory.scope);
        return Ok(listing_output(
            "sessions",
            &report,
            human,
            |report| {
                append_omitted_devices(
                    rollup_human(report, &channel_titles, &known_channels),
                    &omitted_devices,
                    &super::format::program(),
                )
            },
            |report| {
                json!({
                    "scope": scope_word,
                    "rollup": report,
                })
            },
        ));
    }
    // Selected fields report no pane placement.
    let placement = if selected.is_empty() {
        listing.placement
    } else {
        BTreeMap::new()
    };
    // The daemon widens a directory outside every open project to all of them.
    let widened = containing && directory.scope == Scope::All;
    let now = now_ms();
    Ok(listing_output(
        "sessions",
        &directory,
        human,
        |directory| {
            let program = super::format::program();
            sessions_human(
                directory,
                &placement,
                &Listing {
                    program: &program,
                    again: &format!("{program} {again}"),
                    widened,
                    answerers_left_out,
                    elsewhere: &elsewhere,
                    omitted_devices: &omitted_devices,
                },
                Bounds::new(limit),
                now,
            )
        },
        |directory| {
            let everyone = directory.caller.iter().chain(&directory.sessions);
            // Scripts get every row unless they ask for fewer.
            let (rows, omitted) = match limit {
                Some(_) => ranked(everyone, beside(directory), super::budget::rows(limit)),
                None => (everyone.collect(), Vec::new()),
            };
            let mut data = listing_json_with(
                json!({ "scope": fields::word(&directory.scope) }),
                rows,
                None,
                selected,
                now,
                &elsewhere,
            );
            annotate_placement(&mut data, &placement);
            if limit.is_some() {
                data["omitted"] = json!(omitted.len());
            }
            if answerers_left_out > 0 {
                data["answerers_left_out"] = json!(answerers_left_out);
            }
            // Selected fields print the rows alone.
            if selected.is_empty() {
                elsewhere.report(&mut data);
            }
            data
        },
    ))
}

/// Add placement warnings to the full listing while retaining `no_pane`
/// for consumers that use it to find conversations to open in a channel.
fn annotate_placement(data: &mut Value, placement: &BTreeMap<TerminalId, PanePlacement>) {
    let Some(rows) = data.get_mut("sessions").and_then(Value::as_array_mut) else {
        return;
    };
    for row in rows {
        let listed = row
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse::<TerminalId>().ok());
        match listed.and_then(|id| placement.get(&id)) {
            Some(PanePlacement::Unshown) => row["no_pane"] = json!(true),
            Some(PanePlacement::Ambiguous) => row["pane_ambiguous"] = json!(true),
            None => {}
        }
    }
}

fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

#[cfg(test)]
pub(super) fn format_member_line(member: &Member) -> String {
    format_member_line_at(member, now_ms())
}

pub(super) fn format_member_line_at(member: &Member, now: u64) -> String {
    format_member_line_with_len(member, now, super::format::MIN_ABBREVIATION)
}

fn format_member_line_with_len(member: &Member, now: u64, id_len: usize) -> String {
    let id = member.session.id.to_string();
    let short = super::format::prefix(&id, id_len);
    let provider = member
        .session
        .provider
        .map_or("shell", |provider| provider.executable());
    // A plain shell has no state to name.
    let state = member
        .state_label()
        .map(|state| format!("{}  ", state.replace(' ', "_")))
        .unwrap_or_default();
    let title = member
        .session
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map_or_else(|| "(untitled)".to_owned(), super::format::plain);
    let mut extras = Vec::new();
    if member.session.relation == Relation::Myself {
        extras.push("me".to_owned());
    }
    if let Some(context) = &member.context {
        let mut label = format!("ctx {}", format_tokens(context.tokens));
        if let Some(fraction) = context.used_fraction() {
            label.push_str(&format!(" ({:.0}%)", fraction * 100.0));
        }
        extras.push(label);
    }
    if let Some(limit) = &member.limit {
        extras.push(super::format::plain(&stopped_phrase(limit, now)));
    }
    if let Some(needs) = needs(member) {
        extras.push(needs_phrase(
            &super::format::plain(needs),
            asked_at_ms(member),
            now,
        ));
    }
    if member.limit.is_none() {
        extras.extend(left_going(member, now));
    }
    if let Some(at) = member.active_at {
        extras.push(format!("active {}", super::format::relative_time(at, now)));
    }
    // A limit already says what failed.
    if let Some(failure) = member.failure.as_deref().filter(|_| member.limit.is_none()) {
        extras.push(format!("failed: {}", super::format::plain(failure)));
    }
    if extras.is_empty() {
        format!("{short}  {provider}  {state}{title}")
    } else {
        format!(
            "{short}  {provider}  {state}{title}  [{}]",
            extras.join(", ")
        )
    }
}

fn push_topology_node(
    node: &cagents::agent_execution::topology::TopologyNode,
    prefix: &str,
    connector: Option<&str>,
    now: u64,
    id_len: usize,
    lines: &mut Vec<String>,
) {
    match connector {
        Some(connector) => lines.push(format!(
            "{prefix}{connector}{}",
            format_member_line_with_len(&node.member, now, id_len)
        )),
        None => lines.push(format_member_line_with_len(&node.member, now, id_len)),
    }
    let count = node.children.len();
    for (index, child) in node.children.iter().enumerate() {
        let is_last = index + 1 == count;
        let child_connector = if is_last { "└─ " } else { "├─ " };
        let next_prefix = match connector {
            None => String::new(),
            Some("├─ ") => format!("{prefix}│  "),
            Some(_) => format!("{prefix}   "),
        };
        push_topology_node(
            child,
            &next_prefix,
            Some(child_connector),
            now,
            id_len,
            lines,
        );
    }
}

fn collect_topology_ids(
    node: &cagents::agent_execution::topology::TopologyNode,
    ids: &mut Vec<String>,
) {
    ids.push(node.member.session.id.to_string());
    for child in &node.children {
        collect_topology_ids(child, ids);
    }
}

fn topology_human(topology: &cagents::agent_execution::topology::Topology) -> String {
    topology_human_at(topology, now_ms())
}

fn topology_human_at(topology: &cagents::agent_execution::topology::Topology, now: u64) -> String {
    if topology.roots.is_empty() {
        return "No chats or terminals".to_owned();
    }
    let mut ids = Vec::new();
    for root in &topology.roots {
        collect_topology_ids(root, &mut ids);
    }
    for approval in &topology.approvals {
        ids.push(approval.session_id.to_string());
    }
    let id_len = super::format::abbreviation(ids.iter().map(String::as_str));
    let mut flags = vec![format!("{} delegated", topology.delegated_agents)];
    if topology.pending_requests > 0 {
        flags.push(format!("{} pending", topology.pending_requests));
    }
    let states = counted(&[
        (topology.active_sessions, "working", true),
        (topology.waiting_sessions, "waiting", true),
        (topology.rate_limited_sessions, "limited", false),
        (topology.failed_sessions, "failed", false),
        (topology.starting_sessions, "starting", false),
        (topology.stopping_sessions, "stopping", false),
        (topology.background_sessions, "background", false),
        (topology.left_running_sessions, "left running", false),
        (topology.scheduled_sessions, "scheduled", false),
        (topology.idle_sessions, "idle", true),
        (topology.unknown_sessions, "unknown", false),
        (topology.shell_sessions, "shell", false),
        (topology.exited_sessions, "exited", true),
    ]);
    let mut lines = vec![format!(
        "Chats and terminals: {} total ({states}; {})",
        topology.total_sessions,
        flags.join(", "),
    )];
    for root in &topology.roots {
        push_topology_node(root, "", None, now, id_len, &mut lines);
    }
    if !topology.approvals.is_empty() {
        lines.push(format!("Pending approvals ({}):", topology.approvals.len()));
        for approval in &topology.approvals {
            let label = approval
                .title
                .as_deref()
                .filter(|title| !title.is_empty())
                .map_or_else(|| "untitled".to_owned(), super::format::plain);
            let meta = match approval.asked_at_ms {
                Some(since_ms) => {
                    format!("{label}, waiting {}", super::format::elapsed(since_ms, now))
                }
                None => label,
            };
            let id = approval.session_id.to_string();
            lines.push(format!(
                "  {} ({meta}): {}",
                super::format::prefix(&id, id_len),
                approval.summary
            ));
        }
    }
    lines.join("\n")
}

/// Each count with its word, leaving out those of none unless they are
/// `always` said.
fn counted(states: &[(usize, &str, bool)]) -> String {
    states
        .iter()
        .filter(|(count, _, always)| *always || *count > 0)
        .map(|(count, word, _)| format!("{count} {word}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_scope_summary(rollup: &cagents::agent_execution::topology::ScopeRollup) -> String {
    let mut parts = vec![cagents::control::chats_and_terminals(
        rollup.total_sessions as u64,
    )];
    let states = counted(&[
        (rollup.active_sessions, "working", false),
        (rollup.waiting_sessions, "waiting", false),
        (rollup.rate_limited_sessions, "limited", false),
        (rollup.failed_sessions, "failed", false),
        (rollup.starting_sessions, "starting", false),
        (rollup.stopping_sessions, "stopping", false),
        (rollup.background_sessions, "background", false),
        (rollup.left_running_sessions, "left running", false),
        (rollup.scheduled_sessions, "scheduled", false),
        (rollup.idle_sessions, "idle", false),
        (rollup.unknown_sessions, "unknown", false),
        (rollup.shell_sessions, "shell", false),
        (rollup.exited_sessions, "exited", false),
    ]);
    if !states.is_empty() {
        parts.push(format!("({states})"));
    }
    if rollup.delegated_agents > 0 {
        parts.push(format!("{} delegated", rollup.delegated_agents));
    }
    if rollup.pending_requests > 0 {
        parts.push(format!("{} pending", rollup.pending_requests));
    }
    if rollup.total_context_tokens > 0 {
        let mut ctx = format!("ctx {}", format_tokens(rollup.total_context_tokens));
        if let Some(max) = rollup.max_context_fraction {
            ctx.push_str(&format!(" (max {:.0}%)", max * 100.0));
        }
        parts.push(ctx);
    }
    if rollup.cold_cache_sessions > 0 {
        parts.push(format!(
            "{} cold cache ({})",
            rollup.cold_cache_sessions,
            format_tokens(rollup.cold_cache_tokens)
        ));
    }
    parts.join("  ")
}

fn format_counted_breakdown(counts: &BTreeMap<String, usize>) -> String {
    let mut entries: Vec<(&str, usize)> = counts.iter().map(|(k, &v)| (k.as_str(), v)).collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    entries
        .into_iter()
        .map(|(name, count)| format!("{} {count}", super::format::plain(name)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn directory_channels(directory: &Sessions) -> Vec<ChannelId> {
    directory
        .caller
        .iter()
        .chain(&directory.sessions)
        .filter_map(|member| member.session.channel)
        .collect()
}

fn rollup_human(
    report: &cagents::agent_execution::topology::RollupReport,
    channel_titles: &BTreeMap<ChannelId, String>,
    known_channels: &[ChannelId],
) -> String {
    if report.projects.is_empty() {
        return "No chats or terminals".to_owned();
    }
    let mut lines = vec![format!("Total: {}", format_scope_summary(&report.totals))];
    if !report.totals.providers.is_empty() {
        lines.push(format!(
            "Providers: {}",
            format_counted_breakdown(&report.totals.providers)
        ));
    }
    if !report.totals.accounts.is_empty() {
        lines.push(format!(
            "Accounts: {}",
            format_counted_breakdown(&report.totals.accounts)
        ));
    }
    for project in &report.projects {
        lines.push(format!(
            "{}  {}",
            super::format::plain(&project.project_name),
            format_scope_summary(&project.rollup)
        ));
        let count = project.worktrees.len();
        for (index, worktree) in project.worktrees.iter().enumerate() {
            let connector = if index + 1 == count {
                "└─ "
            } else {
                "├─ "
            };
            let name = worktree
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| worktree.path.display().to_string());
            lines.push(format!(
                "  {connector}{}  {}",
                super::format::plain(&name),
                format_scope_summary(&worktree.rollup)
            ));
        }
    }
    if !report.channels.is_empty() {
        lines.push("Channels:".to_owned());
        let ids: Vec<String> = report
            .channels
            .iter()
            .map(|channel| channel.channel.to_string())
            .collect();
        let known_ids: Vec<String> = channel_titles
            .keys()
            .chain(known_channels)
            .map(ToString::to_string)
            .collect();
        let length = super::format::abbreviation_among(
            ids.iter().map(String::as_str),
            known_ids.iter().map(String::as_str),
        );
        for (channel, id) in report.channels.iter().zip(&ids) {
            let short = super::format::prefix(id, length);
            let label = channel_titles
                .get(&channel.channel)
                .and_then(|title| super::format::shown(title))
                .map_or_else(
                    || short.to_owned(),
                    |title| format!("{} ({short})", super::format::clip(&title, TITLE_WIDTH)),
                );
            lines.push(format!(
                "  {label}  {}",
                format_scope_summary(&channel.rollup)
            ));
        }
    }
    lines.join("\n")
}

/// How a listing's hints name commands: `program` is this CLI, and `again`
/// the command that lists the same sessions. `widened` says the caller is
/// outside every open project, so the daemon listed all of them.
/// `answerers_left_out` counts the sessions of automations that answer
/// permission prompts that only `--all` lists. `elsewhere` says which of the
/// sessions run on linked devices. `omitted_devices` names linked devices
/// whose sessions this listing intentionally left out.
struct Listing<'a> {
    program: &'a str,
    again: &'a str,
    widened: bool,
    answerers_left_out: u32,
    elsewhere: &'a Elsewhere,
    omitted_devices: &'a [String],
}

/// A one-line parenthesized note naming linked computers this listing omitted.
/// When `program` is `Some`, it also names `<program> ls --all` directly (for
/// views without a separate `hint:` section, such as `--tree` and `--rollup`).
fn omitted_devices_note(
    devices: &[String],
    program: Option<&str>,
    width: Option<usize>,
) -> Option<String> {
    let mut names: Vec<String> = devices
        .iter()
        .filter_map(|name| super::format::shown(name))
        .collect();
    if names.is_empty() {
        return None;
    }
    names.sort();
    names.dedup();
    let label = if names.len() == 1 {
        "linked computer omitted"
    } else {
        "linked computers omitted"
    };
    let mut note = format!("{label}: {}", names.join(", "));
    if let Some(program) = program {
        note.push_str(&format!("; `{program} ls --all` lists linked computers"));
    }
    if let Some(width) = width {
        note = super::format::clip(&note, width.saturating_sub(2));
    }
    Some(format!("({note})"))
}

fn append_omitted_devices(mut text: String, omitted_devices: &[String], program: &str) -> String {
    if let Some(note) = omitted_devices_note(omitted_devices, Some(program), None) {
        text.push('\n');
        text.push_str(&note);
    }
    text
}

/// How a hint names the `count` sessions of automations that answer
/// permission prompts a listing left out; `None` when it left out none. It
/// is short, since a hint breaks lines only between its steps.
fn answerers_left_out(count: u32) -> Option<String> {
    let agents = if count == 1 { "agent" } else { "agents" };
    (count > 0).then(|| format!("{count} permission-answering {agents}"))
}

/// The sessions in scope that `bounds` has room for, those that need
/// attention first; what it left out; then what to run next.
fn sessions_human(
    directory: &Sessions,
    placement: &BTreeMap<TerminalId, PanePlacement>,
    listing: &Listing,
    bounds: Bounds,
    now: u64,
) -> String {
    let program = listing.program;
    let channel = directory.caller.as_ref().and_then(|me| me.session.channel);
    let (shown, omitted) = ranked(
        directory.caller.iter().chain(directory.sessions.iter()),
        beside(directory),
        bounds.rows,
    );
    let more: Vec<String> = omitted_line(&omitted, listing.elsewhere)
        .into_iter()
        .chain(listing.elsewhere.notes(bounds.width))
        .chain(omitted_devices_note(
            listing.omitted_devices,
            None,
            Some(bounds.width),
        ))
        .collect();
    let listed = list_human(
        shown.iter().map(|member| Row {
            placement: placement.get(&member.session.id).copied(),
            remote: listing.elsewhere.get(member.session.id),
            ..Row::from(*member)
        }),
        channel,
        listing
            .widened
            .then_some("not run in an open project, so listing all of them"),
        (!more.is_empty()).then(|| more.join("\n")),
        bounds,
        now,
    );
    let human = listed.text;
    // What `--all` adds: every project, past one project's listing, linked
    // computers, and the sessions of automations that answer permission
    // prompts. The count is of those this listing left out, so name its
    // project as theirs.
    let answerers = answerers_left_out(listing.answerers_left_out);
    let has_omitted_devices = !listing.omitted_devices.is_empty() || listing.elsewhere.counts();
    let everything = match (&directory.scope, has_omitted_devices, answerers) {
        (Scope::All, false, Some(answerers)) => Some(format!("also lists {answerers}")),
        (Scope::All, true, None) => Some("also lists linked computers".to_owned()),
        (Scope::All, true, Some(answerers)) => {
            Some(format!("also lists linked computers and {answerers}"))
        }
        (_, false, Some(answerers)) => Some(format!(
            "lists every project, and this project's {answerers}"
        )),
        (_, true, Some(answerers)) => Some(format!(
            "lists every project, linked computers, and this project's {answerers}"
        )),
        (Scope::Project(_), false, None) => Some("lists every project".to_owned()),
        (Scope::Project(_), true, None) => {
            Some("lists every project and linked computers".to_owned())
        }
        (_, true, None) => Some("also lists linked computers".to_owned()),
        (_, false, None) => None,
    };
    let mut steps = Vec::new();
    if !omitted.is_empty() {
        steps.push((format!("{} --limit 0", listing.again), "lists them all"));
        if !matches!(directory.scope, Scope::Project(_)) && projects(&omitted).len() > 1 {
            steps.push((
                format!("{program} ls --project NAME"),
                "lists one project's",
            ));
        }
    }
    steps.extend(conversing(
        program,
        directory.sessions.iter(),
        listing.elsewhere,
    ));
    if shown.iter().any(|member| {
        listing
            .elsewhere
            .get(member.session.id)
            .is_some_and(|remote| remote.shell)
    }) {
        steps.push((
            "cagents --device DEVICE terminal snapshot SESSION".to_owned(),
            "reads a device's shell",
        ));
    }
    if shown
        .iter()
        .any(|member| placement.get(&member.session.id) == Some(&PanePlacement::Unshown))
    {
        steps.push((
            format!("{program} channel move SESSION --to CHANNEL"),
            "shows one with no pane in a channel",
        ));
    }
    if shown
        .iter()
        .any(|member| placement.get(&member.session.id) == Some(&PanePlacement::Ambiguous))
    {
        steps.push((
            format!("{program} channel move PANE --to CHANNEL"),
            "moves a specific pane when several show the same chat",
        ));
    }
    if let Some(everything) = &everything {
        steps.push((format!("{program} ls --all"), everything.as_str()));
    }
    if listed.accounts_left_out {
        steps.push((
            format!("{program} account list"),
            "shows what is left of every account",
        ));
    }
    with_hint(human, &steps, bounds.width)
}

/// Whether a peer works beside the caller: in its channel or its checkout.
fn beside(directory: &Sessions) -> impl Fn(&Entry) -> bool + '_ {
    let channel = directory.caller.as_ref().and_then(|me| me.session.channel);
    move |entry| channel.is_some() && entry.channel == channel || shares_checkout(directory, entry)
}

/// How soon a listing shows `member`, and so whether a limit keeps it,
/// lowest first: the caller; its parent; its agents (held up first, then
/// working or with something running in the background, then idle); live
/// peers held up (limited, waiting on the user, failed, or running an agent
/// that needs attention); working peers, or those with something running in
/// the background; peers `beside` the caller; then the rest.
/// A session that has exited is held up by nothing, however it ended.
fn urgency(member: &Member, beside: &impl Fn(&Entry) -> bool) -> u8 {
    let entry = &member.session;
    let live = !member.exited;
    let held = cagents::agent_execution::topology::member_needs_attention(member);
    let active = live && (entry.state.goes_on() || entry.state.runs_in_background());
    match entry.relation {
        Relation::Myself => 0,
        Relation::Parent => 1,
        Relation::Child if held => 2,
        Relation::Child if active => 3,
        Relation::Child => 4,
        Relation::Peer if held => 5,
        Relation::Peer if active => 6,
        Relation::Peer if beside(entry) => 7,
        Relation::Peer => 8,
    }
}

/// `members` in the order a listing shows them, by [`urgency`] and then the
/// most recently active first: the first `rows`, and the rest.
pub(super) fn ranked<'a>(
    members: impl IntoIterator<Item = &'a Member>,
    beside: impl Fn(&Entry) -> bool,
    rows: usize,
) -> (Vec<&'a Member>, Vec<&'a Member>) {
    let mut members: Vec<&Member> = members.into_iter().collect();
    members.sort_by_key(|member| {
        (
            urgency(member, &beside),
            std::cmp::Reverse(member.active_at),
        )
    });
    let omitted = members.split_off(rows.min(members.len()));
    (members, omitted)
}

/// The projects `members` are in, each with how many are; a session in
/// none is in "no project".
fn projects(members: &[&Member]) -> BTreeMap<String, usize> {
    let mut projects = BTreeMap::new();
    for member in members {
        let name = member
            .session
            .project_name
            .as_deref()
            .map_or_else(|| "no project".to_owned(), super::format::plain);
        *projects.entry(name).or_default() += 1;
    }
    projects
}

/// The line that says what a listing left out: how many sessions, in which
/// states, and, where they span projects, in which projects.
fn omitted_line(omitted: &[&Member], elsewhere: &Elsewhere) -> Option<String> {
    let mut states: BTreeMap<String, usize> = BTreeMap::new();
    for member in omitted {
        let state = elsewhere
            .state(member)
            .unwrap_or(if elsewhere.is_shell(member) {
                "shell"
            } else {
                "unknown"
            });
        *states.entry(state.to_owned()).or_default() += 1;
    }
    let mut detail = super::budget::tally(states.into_iter().collect(), "states");
    let projects = projects(omitted);
    if projects.len() > 1 {
        detail.push_str("; ");
        detail.push_str(&super::budget::tally(
            projects.into_iter().collect(),
            "projects",
        ));
    }
    super::budget::more(omitted.len(), super::budget::CHATS_AND_TERMINALS, &detail)
}

/// A listed session as `--json` reports it: its directory entry, with its
/// usage limit and account, and its prompt cache where a message would find
/// it cold. Its `state` reads `Limited` while a usage limit stops it,
/// whatever activity the provider last reported.
pub(super) fn session_json(member: &Member, now: u64) -> Value {
    let mut value = json!(member.session);
    value["lineage_channel"] = json!(member.session.lineage_channel);
    if member.limit.is_some() {
        value["state"] = json!("Limited");
    }
    value["limit"] = json!(member.limit);
    value["account"] = json!(member.account);
    value["failure"] = json!(member.failure);
    if member.cold_context(now).is_some() {
        value["cache"] = cache_json(member, now, Detail::Sparse);
    }
    value
}

/// A session's prompt cache at `now` as `--json` reports it.
pub(super) fn cache_json(member: &Member, now: u64, detail: Detail) -> Value {
    member.prompt_cache().map_or(Value::Null, |cache| {
        prompt_cache_json(&cache, member.warmth(now), detail)
    })
}

/// A prompt cache as `--json` reports it: whether it is `cold`, when it
/// likely expires in Unix seconds, the context in tokens a message would read
/// again were it cold, and whether its lifetime was `reported` by the
/// provider, `observed`, `assumed` from the provider's documentation, or
/// `guessed` where nothing says.
pub(super) fn prompt_cache_json(cache: &PromptCache, warmth: Warmth, detail: Detail) -> Value {
    Fields::new(detail)
        .put("cold", warmth == Warmth::Cold)
        .put("expires_at", fields::seconds(cache.expires_at()))
        .put("context_tokens", cache.context_tokens)
        .put(
            "basis",
            match cache.basis {
                TtlBasis::Assumed => "assumed",
                TtlBasis::Observed => "observed",
                TtlBasis::Reported => "reported",
                TtlBasis::Guessed => "guessed",
            },
        )
        .into_value()
}

/// A listing of `members` as `--json` reports it: `data`, which names the
/// listing's scope, with a row for each member, the caller first, and each
/// account they run on once, with what is left of it. `channel` is the
/// one the listing names, which its rows then leave out. With `selected`
/// fields, only the rows, with only those fields.
pub(super) fn listing_json<'a>(
    data: Value,
    members: impl IntoIterator<Item = &'a Member>,
    channel: Option<ChannelId>,
    selected: &[String],
    now: u64,
) -> Value {
    listing_json_with(data, members, channel, selected, now, &Elsewhere::default())
}

/// [`listing_json`] of `members` of which some run on linked devices, as
/// `elsewhere` says: only the row of one of those has a `device`.
fn listing_json_with<'a>(
    mut data: Value,
    members: impl IntoIterator<Item = &'a Member>,
    channel: Option<ChannelId>,
    selected: &[String],
    now: u64,
    elsewhere: &Elsewhere,
) -> Value {
    let members: Vec<&Member> = members.into_iter().collect();
    let detail = Detail::of(selected);
    let rows = members
        .iter()
        .map(|member| {
            let mut row = session_row(member, channel, detail, now);
            elsewhere.annotate(&mut row, member);
            row
        })
        .collect();
    if detail == Detail::Complete {
        return json!({ "sessions": fields::select(rows, selected) });
    }
    data["sessions"] = Value::Array(rows);
    let accounts = accounts_json(members);
    if !accounts.is_empty() {
        data["accounts"] = Value::Object(accounts);
    }
    data
}

/// A listed session as `--json` reports it, with only the facts it has.
/// `relation` is `me`, `parent` or `child`, and left out for a peer.
/// `surface` is left out for a chat. `state` is the one a listing shows:
/// `limited`, how it failed or `exited` outrank the provider's last activity,
/// and a live terminal with no observed agent has none. `exited` is left out
/// where the state says it, so one with it was stopped by what its state
/// names. `needs` is what it waits for an answer to. `background` says, for a
/// person,
/// what an agent at rest left running or when it runs again. `project`
/// is the open project's name, `worktree` the checkout containing
/// `directory` where that is not `directory` itself, and `account` the ID
/// the listing's `accounts` describe. `channel` is left out where the
/// listing names it, `lineage` where it is the session's own ID, and
/// `owner` where it is the caller. `active_at` is in Unix seconds. `cache`
/// is left out unless a message at `now` would find it cold.
pub(super) fn session_row(
    member: &Member,
    channel: Option<ChannelId>,
    detail: Detail,
    now: u64,
) -> Value {
    let entry = &member.session;
    let delegation = entry.delegation.as_ref();
    let relation = match entry.relation {
        Relation::Myself => "me",
        Relation::Parent => "parent",
        Relation::Child => "child",
        Relation::Peer => "peer",
    };
    let surface = match entry.surface {
        Surface::Chat => "chat",
        Surface::Terminal => "terminal",
    };
    let worktree_view = match &entry.view_scope {
        Some(cagents::agent_execution::Placement::Worktree { path, .. }) => Some(path),
        _ => None,
    };
    let owner = delegation.map(|delegation| match &delegation.owner {
        Owner::User => json!("user"),
        Owner::Session(lineage) => json!(lineage),
        Owner::Automation(id) => json!({ "automation": id }),
    });
    Fields::new(detail)
        .put("id", entry.id)
        .put_unless("relation", relation, entry.relation == Relation::Peer)
        .put(
            "provider",
            entry.provider.map(|provider| provider.executable()),
        )
        .put_unless("surface", surface, entry.surface == Surface::Chat)
        .put(
            "state",
            member.state_label().map(|state| state.replace(' ', "_")),
        )
        .put_unless(
            "exited",
            member.exited,
            member.shown() == Some(Shown::Exited),
        )
        .put("needs", needs(member))
        .put("asked_at_ms", asked_at_ms(member))
        .put("background", left_going(member, now))
        .put("title", &entry.title)
        .put("project", &entry.project_name)
        .put("directory", &entry.directory)
        .put_unless(
            "worktree",
            &entry.worktree,
            entry.worktree.is_some() && entry.worktree == entry.directory,
        )
        .put("worktree_view", worktree_view)
        .put_unless(
            "channel",
            entry.channel,
            entry.channel.is_some() && entry.channel == channel,
        )
        .put_unless(
            "channel_repository",
            &entry.channel_repository,
            entry.channel_repository.is_some() && entry.channel_repository == entry.project,
        )
        .put_unless("lineage", entry.lineage, entry.lineage.0 == entry.id)
        .put(
            "lineage_channel",
            entry.lineage_channel.as_ref().map(|home| {
                Fields::new(detail)
                    .put("id", home.id)
                    .put_unless(
                        "repository",
                        &home.repository,
                        entry.project.as_ref() == Some(&home.repository),
                    )
                    .into_value()
            }),
        )
        .put("agent", delegation.map(|delegation| delegation.agent))
        // An agent the caller owns needs no owner named.
        .put_unless("owner", owner, entry.relation == Relation::Child)
        .put("run", delegation.and_then(|delegation| delegation.run))
        .put(
            "run_state",
            delegation
                .and_then(|delegation| delegation.run_state)
                .map(fields::word),
        )
        .put(
            "account",
            member.account.as_ref().map(|account| &account.id),
        )
        .put(
            "limit",
            member
                .limit
                .as_ref()
                .map(|limit| usage_limit_json(limit, detail)),
        )
        .put("failure", &member.failure)
        .put("active_at", member.active_at.map(fields::seconds))
        .put(
            "context",
            member.context.map(|context| {
                Fields::new(detail)
                    .put("tokens", context.tokens)
                    .put("budget", context.budget)
                    .put("used_fraction", context.used_fraction())
                    .into_value()
            }),
        )
        .put_unless(
            "cache",
            cache_json(member, now, detail),
            member.cold_context(now).is_none(),
        )
        .into_value()
}

/// Each account `members` run on, once, by its ID: its label, how it
/// stands, and what each of its windows has left as a whole percentage,
/// with when it resets in Unix seconds. `stale` marks a reading too old to
/// plan on.
pub(super) fn accounts_json(members: Vec<&Member>) -> serde_json::Map<String, Value> {
    let mut accounts = serde_json::Map::new();
    for account in members
        .into_iter()
        .filter_map(|member| member.account.as_ref())
    {
        if accounts.contains_key(account.id.as_str()) {
            continue;
        }
        let windows: Vec<Value> = account
            .remaining
            .iter()
            .map(|window| {
                Fields::new(Detail::Sparse)
                    .put("window", &window.window.label)
                    .put(
                        "left_percent",
                        cagents::account::percent_left(window.window.used),
                    )
                    .put("resets_at", window.window.resets_at)
                    .put("binding", window.window.binding)
                    .put("reset", window.reset_elapsed)
                    .into_value()
            })
            .collect();
        // An account nothing is known of yet still gets an entry, so every
        // row's `account` names one.
        accounts.insert(
            account.id.as_str().to_owned(),
            Fields::new(Detail::Sparse)
                .put("label", &account.label)
                .put("status", account.status.map(fields::word))
                .put("windows", windows)
                .put("stale", account.stale)
                .put("ordinary_usage_allowed", account.ordinary_usage_allowed)
                .into_value(),
        );
    }
    accounts
}

/// A usage limit as a compact row: what it is, and when it resets, as the
/// provider worded it and, where the account's usage reading dates it, in
/// Unix seconds.
pub(super) fn usage_limit_json(limit: &UsageLimit, detail: Detail) -> Value {
    Fields::new(detail)
        .put("summary", &limit.summary)
        .put("reset", &limit.reset)
        .put("resets_at", limit.resets_at)
        .into_value()
}

/// When a usage limit resets: "resets in 9 hr". A reset the account's usage
/// reading dates is given relative to `now`, in Unix milliseconds; otherwise
/// as the provider worded it.
pub(super) fn reset_phrase(limit: &UsageLimit, now: u64) -> Option<String> {
    match (limit.resets_at.filter(|at| *at >= 0), &limit.reset) {
        (Some(at), _) => Some(format!(
            "resets {}",
            super::format::relative_time((at as u64).saturating_mul(1000), now)
        )),
        (None, Some(reset)) => Some(format!("resets {reset}")),
        (None, None) => None,
    }
}

/// A usage limit in a phrase: "Claude weekly limit reached, resets in 9 hr".
pub(super) fn limit_phrase(limit: &UsageLimit, now: u64) -> String {
    match reset_phrase(limit, now) {
        Some(reset) => format!("{}, {reset}", limit.summary),
        None => limit.summary.clone(),
    }
}

/// A limited session's word on its limit in a tree, with when it resets
/// first: "stopped, resets in 2 hr: Claude weekly limit reached".
fn stopped_phrase(limit: &UsageLimit, now: u64) -> String {
    match reset_phrase(limit, now) {
        Some(reset) => format!("stopped, {reset}: {}", limit.summary),
        None => format!("stopped: {}", limit.summary),
    }
}

/// An account and what is left of it, in a phrase:
/// "claude me@example.com: 17% of Weekly left, resets in 3 days". The
/// account is named by its provider and its label or email, which
/// `--account` takes, and by its whole ID only when nothing names it.
pub(super) fn account_phrase(account: &SessionAccount, now: u64) -> String {
    account_phrase_for_model(account, None, None, now)
}

/// Like [`account_phrase`], choosing the model pool `model` draws on for
/// Antigravity when known.
pub(super) fn account_phrase_for_model(
    account: &SessionAccount,
    provider: Option<cagents::agent::Provider>,
    model: Option<&str>,
    now: u64,
) -> String {
    let name = match shown_label(account) {
        Some(label) => format!(
            "{} {}",
            account
                .id
                .as_str()
                .split_once('/')
                .map_or("", |(provider, _)| provider),
            super::format::clip(&label, LABEL_WIDTH)
        ),
        None => account.id.to_string(),
    };
    format!(
        "{name}: {}",
        allowance_phrase(account, provider, model, now)
    )
}

/// What is left of an account: "17% of Weekly left, resets in 3 days",
/// followed by the shorter limit on the same models when it is nearly gone
/// or used up.
fn allowance_phrase(
    account: &SessionAccount,
    provider: Option<cagents::agent::Provider>,
    model: Option<&str>,
    now: u64,
) -> String {
    let focus = provider.map_or(cagents::account::AllowanceFocus::Main, |provider| {
        cagents::account::AllowanceFocus::for_model(provider, model)
    });
    let summary = account.summary(focus);
    let (left, resets) = allowance(summary, account.standing(), now, false);
    if summary.limited_beyond || summary.lead.is_none() {
        return left;
    }
    let mut phrase = format!("{left} left");
    if let Some(resets) = resets {
        phrase.push_str(&format!(", resets {resets}"));
    }
    if let Some(note) = shorter_warning_text(summary.shorter, now, true) {
        phrase.push_str(&format!("; {note}"));
    }
    if account.stale {
        phrase.push_str(" (as last read; may be out of date)");
    }
    phrase
}

/// The shorter limit on the same models, in words, only when it is next to
/// its end (`Critical`) or used up (`Out`).
fn shorter_warning_text(
    shorter: Option<(
        &cagents::account::UsageWindow,
        cagents::account::ShorterState,
    )>,
    now: u64,
    phrase: bool,
) -> Option<String> {
    let (window, state) = shorter?;
    let status = match state {
        cagents::account::ShorterState::Calm => return None,
        cagents::account::ShorterState::Out => "out".to_owned(),
        cagents::account::ShorterState::Critical => {
            format!("{}% left", cagents::account::percent_left(window.used))
        }
    };
    let name = cagents::account::window_name(window);
    let resets = window
        .reset_ms()
        .filter(|at| *at > now)
        .map(|at| super::format::relative_time(at, now));
    Some(match resets {
        Some(resets) if phrase => format!("{name}: {status}, resets {resets}"),
        Some(resets) => format!("{name}: {status} ({resets})"),
        None => format!("{name}: {status}"),
    })
}

/// What is left of `summary`'s leading window, as a whole percentage such as
/// `"17% of Weekly"` (plus the shorter limit when `include_shorter` is set and
/// it warns), or why nothing says; and when the window resets, such as
/// `"in 3 days"`.
pub(super) fn allowance(
    summary: cagents::account::UsageSummary<'_>,
    standing: Option<cagents::account::UsageStatus>,
    now: u64,
    include_shorter: bool,
) -> (String, Option<String>) {
    use cagents::account::UsageStatus;
    let Some(window) = (!summary.limited_beyond).then_some(summary.lead).flatten() else {
        return (
            match standing {
                Some(UsageStatus::NeedsLogin) => "needs sign-in",
                Some(UsageStatus::Limited) => "limited",
                _ if summary.refilled => "reset since last read",
                _ => "usage limit unknown",
            }
            .into(),
            None,
        );
    };
    let mut left = format!(
        "{}% of {}",
        cagents::account::percent_left(window.used),
        cagents::account::summary_label(window)
    );
    if include_shorter && let Some(note) = shorter_warning_text(summary.shorter, now, false) {
        left.push_str(&format!("; {note}"));
    }
    let resets = window
        .reset_ms()
        .filter(|at| *at > now)
        .map(|at| super::format::relative_time(at, now));
    (left, resets)
}

/// Everyone in a channel, with how recently each worked and how it ended.
fn members(
    channel: Option<ChannelId>,
    answerers: bool,
    limit: Option<usize>,
    filter: cagents::agent_execution::topology::SessionFilter,
    selected: &[String],
) -> Result<CommandOutput, AppError> {
    let Found {
        listing: DaemonListing::Members(members),
        answerers_left_out,
        ..
    } = read_listing(
        Selection::Channel(channel),
        answerers,
        false,
        LinkedDevices::Skip,
    )?
    else {
        return Err(unexpected_reply());
    };
    let members = filter.filter_members(members);
    let now = now_ms();
    let mut again = match channel {
        Some(channel) => format!("ls --channel {channel}"),
        None => "ls --channel".to_owned(),
    };
    if answerers {
        again.push_str(" --all");
    }
    if let Some(provider) = filter.provider {
        again.push_str(&format!(" --provider {}", provider.executable()));
    }
    if filter.attention {
        again.push_str(" --attention");
    }
    Ok(listing_output(
        "sessions",
        &members,
        super::human_output(),
        |members| {
            let program = super::format::program();
            members_human(
                members,
                answerers_left_out,
                &program,
                &format!("{program} {again}"),
                Bounds::new(limit),
                now,
            )
        },
        |members| {
            let Members {
                channel,
                caller,
                sessions,
            } = members;
            let everyone = caller.iter().chain(sessions);
            let (rows, omitted) = match limit {
                Some(_) => ranked(everyone, |_| false, super::budget::rows(limit)),
                None => (everyone.collect(), Vec::new()),
            };
            let mut data = listing_json(
                json!({ "channel": channel }),
                rows,
                Some(*channel),
                selected,
                now,
            );
            if limit.is_some() {
                data["omitted"] = json!(omitted.len());
            }
            if answerers_left_out > 0 {
                data["answerers_left_out"] = json!(answerers_left_out);
            }
            data
        },
    ))
}

/// A channel's members that `bounds` has room for, those that need
/// attention first, and what it left out, including the `answerers_left_out`
/// sessions of automations that answer permission prompts that only `--all`
/// lists. `again` lists the same channel.
fn members_human(
    members: &Members,
    answerers_left_out: u32,
    program: &str,
    again: &str,
    bounds: Bounds,
    now: u64,
) -> String {
    let Members {
        channel,
        caller,
        sessions,
    } = members;
    let answerers = self::answerers_left_out(answerers_left_out)
        .map(|answerers| format!("also lists {answerers}"));
    if caller.is_none() && sessions.is_empty() {
        let none = format!("No chats or terminals in channel {channel}");
        return match &answerers {
            Some(answerers) => with_hint(
                none,
                &[(format!("{again} --all"), answerers.as_str())],
                bounds.width,
            ),
            None => none,
        };
    }
    let whose = if caller.is_some() {
        "your channel"
    } else {
        "channel"
    };
    // Every row shares the channel the listing names, so none is marked.
    let (shown, omitted) = ranked(caller.iter().chain(sessions), |_| false, bounds.rows);
    let listed = list_human(
        shown.into_iter().map(Row::from),
        None,
        Some(&format!("{whose} {channel}")),
        omitted_line(&omitted, &Elsewhere::default()),
        bounds,
        now,
    );
    let human = listed.text;
    let mut steps = Vec::new();
    if !omitted.is_empty() {
        steps.push((format!("{again} --limit 0"), "lists them all"));
    }
    // Exited members can still be read, but not messaged.
    if caller
        .iter()
        .chain(sessions)
        .any(|member| member.session.provider.is_some())
    {
        steps.push((format!("{program} transcript SESSION"), "reads one"));
    }
    if let Some(answerers) = &answerers {
        steps.push((format!("{again} --all"), answerers.as_str()));
    }
    if listed.accounts_left_out {
        steps.push((
            format!("{program} account list"),
            "shows what is left of every account",
        ));
    }
    with_hint(human, &steps, bounds.width)
}

/// One listed session, with what a member view adds to it.
pub(super) struct Row<'a> {
    entry: &'a Entry,
    state: Option<&'static str>,
    failure: Option<&'a str>,
    active_at: Option<u64>,
    limit: Option<&'a UsageLimit>,
    account: Option<&'a SessionAccount>,
    member: &'a Member,
    placement: Option<PanePlacement>,
    /// Where it runs, when that is on a linked device.
    remote: Option<&'a Remote>,
}

impl<'a> Row<'a> {
    /// What the provider is called, or a plain shell, which has none.
    fn provider(&self) -> &'a str {
        let provider = match self.remote {
            Some(remote) => remote.provider.as_deref(),
            None => self.entry.provider.map(|provider| provider.executable()),
        };
        provider.unwrap_or(if self.is_shell() { "shell" } else { "unknown" })
    }

    fn is_shell(&self) -> bool {
        self.remote
            .map_or(self.entry.provider.is_none(), |remote| remote.shell)
    }

    /// `id`, of the session or its agent, as commands here take it.
    fn handle(&self, id: &str) -> String {
        match self.remote {
            Some(remote) => remote.handle(id),
            None => id.to_owned(),
        }
    }
}

impl<'a> From<&'a Member> for Row<'a> {
    fn from(member: &'a Member) -> Self {
        Self {
            entry: &member.session,
            state: member.state_label(),
            failure: member.failure.as_deref(),
            active_at: member.active_at,
            limit: member.limit.as_ref(),
            account: member.account.as_ref(),
            member,
            placement: None,
            remote: None,
        }
    }
}

/// What a session waits for the person, or its owner, to answer.
fn needs(member: &Member) -> Option<&str> {
    let request = member.request.as_ref().filter(|_| !member.exited)?;
    Some(&request.summary)
}

/// Unix milliseconds when `member`'s leading pending request was first
/// observed, when it is live and known.
fn asked_at_ms(member: &Member) -> Option<u64> {
    member
        .request
        .as_ref()
        .filter(|_| !member.exited)
        .and_then(|request| request.asked_at_ms)
}

/// `needs: {summary}`, or `needs (waiting {elapsed}): {summary}` when the
/// request's observation time is known.
fn needs_phrase(summary: &str, asked_at: Option<u64>, now: u64) -> String {
    match asked_at {
        Some(since_ms) => format!(
            "needs (waiting {}): {summary}",
            super::format::elapsed(since_ms, now)
        ),
        None => format!("needs: {summary}"),
    }
}

/// What an agent that does nothing itself left running, or when it runs
/// again, in the words every view says it.
pub(super) fn left_going(member: &Member, now: u64) -> Option<String> {
    member
        .background
        .as_ref()
        .filter(|_| !member.exited)
        .map(|left| super::format::plain(&left.sentence(member.session.state, now)))
}

pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// A listing's human text, and whether its account table left out an
/// account its rows name.
pub(super) struct Listed {
    pub text: String,
    pub accounts_left_out: bool,
}

/// Session rows, each on one line of at most `bounds.width` columns unless
/// what a row never cuts takes more (see [`essential_width`]), then
/// each account they run on that needs attention and what is left of it,
/// once however many rows share it. A row names its account where that is
/// short of its allowance, or is not the one most of its provider's rows
/// use, which is named once after them. Session and agent IDs are the shortest
/// prefixes that tell them apart, which every command that names one takes.
/// A project every
/// row shares is named once, with where it is, rather than on each row, and
/// directories are shown relative to it. `channel` is the caller's, so a
/// session sharing it is marked. `scope` names what else every row shares,
/// beside the project. Where any row is of a session on a linked device,
/// each names the computer it runs on, and that session's ID and its agent's
/// carry the device's name, as commands take them, but for a plain shell's:
/// `terminal` commands take the device apart. Callers choose and order the
/// rows.
pub(super) fn list_human<'a>(
    rows: impl IntoIterator<Item = Row<'a>>,
    channel: Option<cagents::model::ChannelId>,
    scope: Option<&str>,
    more: Option<String>,
    bounds: Bounds,
    now: u64,
) -> Listed {
    let rows: Vec<Row<'a>> = rows.into_iter().collect();
    let Some(first) = rows.first() else {
        let mut text = "No live chats or terminals".to_owned();
        if let Some(more) = more {
            text.push('\n');
            text.push_str(&more);
        }
        return Listed {
            text,
            accounts_left_out: false,
        };
    };
    let ids: Vec<String> = rows
        .iter()
        .flat_map(|row| {
            std::iter::once(row.entry.id.to_string()).chain(
                row.entry
                    .delegation
                    .as_ref()
                    .map(|delegation| delegation.agent.to_string()),
            )
        })
        .collect();
    let length = super::format::abbreviation(ids.iter().map(String::as_str));
    let shared = first.entry.project.as_deref().filter(|project| {
        rows.iter()
            .all(|row| row.entry.project.as_deref() == Some(*project))
    });
    let mut accounts: Vec<&SessionAccount> = Vec::new();
    for account in rows.iter().filter_map(|row| row.account) {
        if !accounts.iter().any(|known| known.id == account.id) {
            accounts.push(account);
        }
    }
    let mut names = AccountNames::of(&accounts);
    let usual = usual_accounts(&rows);
    let names_account = |row: &Row<'_>| {
        row.account
            .is_some_and(|account| !usual.contains(&&account.id))
    };
    // Named only where there is more than one to tell apart.
    let here = if rows.iter().any(|row| row.remote.is_some()) {
        "local"
    } else {
        ""
    };
    let mut cells: Vec<[String; 6]> = rows
        .iter()
        .map(|row| {
            let id = row.entry.id.to_string();
            let id = super::format::prefix(&id, length);
            [
                if row.is_shell() {
                    id.to_owned()
                } else {
                    row.handle(id)
                },
                row.remote.map_or_else(|| here.to_owned(), Remote::devices),
                row.provider().into(),
                row.remote
                    .map_or(row.state, |remote| remote.state)
                    .unwrap_or("-")
                    .into(),
                row.account
                    .filter(|_| names_account(row))
                    .map(|account| names.name(&account.id))
                    .unwrap_or_default(),
                String::new(),
            ]
        })
        .collect();
    // Each row keeps to one line: its context gets what the columns before
    // it leave.
    const HEADERS: [&str; 6] = [
        "SESSION", "DEVICE", "PROVIDER", "STATE", "ACCOUNT", "CONTEXT",
    ];
    let parts: Vec<Vec<Part>> = rows
        .iter()
        .map(|row| context_parts(row, length, shared.is_none(), channel, now))
        .collect();
    for (cells, parts) in cells.iter_mut().zip(&parts) {
        cells[5] = joined(parts, TITLE_WIDTH);
    }
    let needed = parts
        .iter()
        .map(|parts| desired_context_width(parts))
        .fold(MIN_CONTEXT_WIDTH, usize::max);
    let kept = super::format::columns_in_use(&cells);
    let width_before = |cells: &[[String; 6]]| -> usize {
        (0..5)
            .filter(|&index| kept[index])
            .map(|index| {
                cells
                    .iter()
                    .map(|row| unicode_width::UnicodeWidthStr::width(row[index].as_str()))
                    .chain(std::iter::once(HEADERS[index].len()))
                    .max()
                    .unwrap_or(0)
                    + 2
            })
            .sum()
    };
    let mut before = width_before(&cells);
    // Where the columns before it leave the context too little room, the
    // accounts are named in fewer columns to make it, the same in the
    // account table, still told apart.
    let short = (before + needed).saturating_sub(bounds.width);
    if kept[4] && short > 0 {
        let widest = cells.iter().map(|row| row[4].width()).max().unwrap_or(0);
        names = AccountNames::within(
            &accounts,
            widest.saturating_sub(short).max(MIN_ACCOUNT_WIDTH),
        );
        for (cells, row) in cells.iter_mut().zip(&rows) {
            if let Some(account) = row.account.filter(|_| names_account(row)) {
                cells[4] = names.name(&account.id);
            }
        }
        before = width_before(&cells);
    }
    let room = bounds.width.saturating_sub(before).max(MIN_CONTEXT_WIDTH);
    for (cells, parts) in cells.iter_mut().zip(parts) {
        cells[5] = fitted(parts, room);
    }
    let mut human = super::format::table_of(HEADERS, cells, kept, "No live chats or terminals");
    if let Some(more) = more {
        human.push('\n');
        human.push_str(&more);
    }
    let project = shared.map(|project| {
        let name = super::format::plain(first.entry.project_name.as_deref().unwrap_or_default());
        format!(
            "project {name} at {}",
            super::format::location(primary_checkout(project), None)
        )
    });
    // Rows on linked devices don't tell their accounts.
    let on = if here.is_empty() { "on" } else { "here on" };
    let usual = usual.iter().filter_map(|id| {
        let (provider, _) = id.as_str().split_once('/')?;
        let others = rows.iter().filter_map(|row| row.account).any(|account| {
            account.id != **id
                && account
                    .id
                    .as_str()
                    .split_once('/')
                    .is_some_and(|(other, _)| other == provider)
        });
        let unless = if others {
            " unless a row names another"
        } else {
            ""
        };
        Some(format!("{provider} {on} {}{unless}", names.name(id)))
    });
    let shares: Vec<String> = project
        .into_iter()
        .chain(scope.map(str::to_owned))
        .chain(usual)
        .collect();
    if !shares.is_empty() {
        human.push_str(&format!("\n({})", shares.join("; ")));
    }
    let pressing: Vec<&SessionAccount> = accounts
        .iter()
        .copied()
        .filter(|account| pressing(account, &rows))
        .collect();
    if !pressing.is_empty() {
        human.push_str("\n\n");
        human.push_str(&super::format::sparse_table(
            ["ACCOUNT", "LEFT", "RESETS"],
            pressing
                .iter()
                .map(|account| {
                    let summary = account.summary(cagents::account::AllowanceFocus::Main);
                    let (mut left, resets) = allowance(summary, account.standing(), now, true);
                    if account.stale {
                        left.push_str(" (stale)");
                    }
                    [
                        names.name(&account.id),
                        left,
                        resets.unwrap_or_else(|| "-".into()),
                    ]
                })
                .collect(),
            "",
        ));
    }
    Listed {
        text: human,
        accounts_left_out: pressing.len() < accounts.len(),
    }
}

/// Whether a listing's account table names `account`: a listed row on it
/// is limited, or its reading says it is limited or running low on its main
/// allowance (or needs sign-in). A stale reading is no basis for saying it
/// runs low, nor is a special allowance running out alone. What is left of
/// every account is in `cagents account list`.
fn pressing(account: &SessionAccount, rows: &[Row<'_>]) -> bool {
    use cagents::account::{AllowanceFocus, UsageStatus};
    rows.iter()
        .any(|row| row.limit.is_some() && row.account.is_some_and(|other| other.id == account.id))
        || account.status == Some(UsageStatus::NeedsLogin)
        || (!account.stale
            && account.standing().is_some()
            && account.summary(AllowanceFocus::Main).needs_attention)
}

/// The accounts rows leave out: for each provider the one that most of its
/// rows use, unless that needs attention. None for a provider with a row
/// here whose account is unknown, which would read as being on it.
fn usual_accounts<'a>(rows: &[Row<'a>]) -> Vec<&'a cagents::account::AccountId> {
    let mut used: BTreeMap<&str, BTreeMap<&str, (usize, Option<&'a SessionAccount>)>> =
        BTreeMap::new();
    for row in rows
        .iter()
        .filter(|row| row.remote.is_none() && !row.is_shell())
    {
        let id = row.account.map_or("", |account| account.id.as_str());
        let provider = id
            .split_once('/')
            .map_or(row.provider(), |(provider, _)| provider);
        let accounts = used.entry(provider).or_default();
        let (count, account) = accounts.entry(id).or_default();
        *count += 1;
        *account = row.account;
    }
    used.values()
        .filter(|accounts| !accounts.contains_key(""))
        .filter_map(|accounts| {
            let all: usize = accounts.values().map(|(count, _)| count).sum();
            let (_, account) = accounts.values().find(|(count, _)| count * 2 > all)?;
            account.filter(|account| !pressing(account, rows))
        })
        .map(|account| &account.id)
        .collect()
}

/// The fewest columns a row's context is cut to, however wide the columns
/// before it, so that a narrow terminal still shows what a row is.
const MIN_CONTEXT_WIDTH: usize = 40;

/// The fewest columns an account's name is cut to so a row's context has
/// [`MIN_CONTEXT_WIDTH`].
const MIN_ACCOUNT_WIDTH: usize = 12;

/// The fewest columns a title is cut to before a row's optional facts give
/// way, as much as reads as what the session is about.
const READABLE_TITLE_WIDTH: usize = 32;

/// The fewest columns a title is ever cut to.
const MIN_TITLE_WIDTH: usize = 16;

/// The fewest columns why a session stopped or waits is cut to before a row's
/// project gives way, enough for how long it has waited and when it can go on.
const MIN_REASON_WIDTH: usize = 28;

/// The fewest columns a reason is shortened to before dropping it altogether
/// rather than crushing a readable title or leaving an illegible stub.
const MIN_SHORT_REASON_WIDTH: usize = 12;

/// A token count in a few characters, such as `120k` or `1.2M`.
pub(super) fn token_count(tokens: u64) -> String {
    match tokens {
        0..1_000 => tokens.to_string(),
        1_000..1_000_000 => format!("{}k", tokens / 1_000),
        _ => format!("{}.{}M", tokens / 1_000_000, tokens / 100_000 % 10),
    }
}

/// That a message woke a session at this `cost`. `who` names the session,
/// such as `It` after a line that names it.
pub(super) fn cold_wake(who: &str, cost: WakeCost) -> String {
    format!(
        "{who} had been inactive for {}, so waking it rereads {} tokens.",
        inactive(cost),
        token_count(cost.context_tokens)
    )
}

/// That a message was not sent since waking its recipient has this `cost`.
pub(super) fn asks_first(cost: WakeCost) -> String {
    format!(
        "Not sent: the chat has been inactive for {}, so waking it rereads {} tokens. Send with --anyway if it's worth it.",
        inactive(cost),
        token_count(cost.context_tokens)
    )
}

/// How long the session was inactive, as a listing says when it was active,
/// with its unit spelled out for a sentence.
fn inactive(cost: WakeCost) -> String {
    let ago = super::format::elapsed(0, cost.inactive_ms);
    let (amount, unit) = ago.split_once(' ').unwrap_or((&ago, ""));
    let unit = match unit {
        "min" => "minute",
        "hr" => "hour",
        _ => return ago,
    };
    let plural = if matches!(amount, "1" | "<1") {
        ""
    } else {
        "s"
    };
    format!("{amount} {unit}{plural}")
}

/// One fact in a row's context, and how readily it gives way when the row
/// has no room for all of them.
enum Part {
    /// Shown whatever room there is, though the context may still be cut.
    Kept(String),
    /// The row's title, which is cut before anything gives way.
    Title(String),
    /// Whole however narrow the row, which exceeds its room rather than cut
    /// one. These come first, after the title.
    Essential(String),
    /// Why the session stopped, waits or goes on, cut before a title no
    /// longer reads.
    Reason(String),
    /// Left out where there is no room for it, the lowest rank first. Each
    /// of these is in `--json`.
    Optional(Rank, String),
}

/// The order in which a row's optional facts give way, first to last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Directory,
    View,
    Project,
}

/// `parts` in one phrase, with the title cut to `title_width` columns.
fn joined(parts: &[Part], title_width: usize) -> String {
    parts
        .iter()
        .map(|part| match part {
            Part::Kept(text)
            | Part::Essential(text)
            | Part::Reason(text)
            | Part::Optional(_, text) => text.clone(),
            Part::Title(title) => format!("\"{}\"", super::format::clip(title, title_width)),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The columns `parts` take of a row however narrow: its title at its
/// shortest and what is never cut.
fn essential_width(parts: &[Part]) -> usize {
    let widths = parts.iter().filter_map(|part| match part {
        Part::Title(title) => {
            Some(super::format::clip(title, MIN_TITLE_WIDTH).width() + "\"\"".len())
        }
        Part::Essential(text) => Some(text.width()),
        Part::Kept(_) | Part::Reason(_) | Part::Optional(..) => None,
    });
    widths
        .reduce(|sum, width| sum + "; ".len() + width)
        .unwrap_or(0)
}

/// The columns `parts` want before earlier columns (such as `ACCOUNT`) stay
/// wide: a readable title, every essential fact, and a legible piece of any
/// reason.
fn desired_context_width(parts: &[Part]) -> usize {
    let widths = parts.iter().filter_map(|part| match part {
        Part::Title(title) => {
            Some(super::format::clip(title, READABLE_TITLE_WIDTH).width() + "\"\"".len())
        }
        Part::Essential(text) => Some(text.width()),
        Part::Reason(text) => Some(text.width().min(MIN_REASON_WIDTH)),
        Part::Kept(_) | Part::Optional(..) => None,
    });
    widths
        .reduce(|sum, width| sum + "; ".len() + width)
        .unwrap_or(0)
}

/// Shorten the longest reasons first down to `min_width`. Give each its share
/// of the columns left, starting with the shortest so any room it spares goes
/// to the rest. Clip each at most once, however long a provider's message is.
fn shorten_reasons(parts: &mut [Part], over: usize, min_width: usize) {
    if over == 0 {
        return;
    }
    let mut reasons: Vec<_> = parts
        .iter_mut()
        .filter_map(|part| match part {
            Part::Reason(text) => Some((text.width(), text)),
            _ => None,
        })
        .collect();
    reasons.sort_by_key(|(width, _)| *width);
    let mut room = reasons
        .iter()
        .map(|(width, _)| width)
        .sum::<usize>()
        .saturating_sub(over);
    let count = reasons.len();
    for (index, (width, text)) in reasons.into_iter().enumerate() {
        let share = room.div_ceil(count - index).max(min_width);
        if width > share {
            *text = super::format::clip(text, share);
        }
        room = room.saturating_sub(text.width());
    }
}

/// `parts` in at most `room` columns, or as many as [`essential_width`] says:
/// the title cut first, down to [`READABLE_TITLE_WIDTH`], then where it runs
/// left out, then reasons cut down to [`MIN_REASON_WIDTH`], then the project
/// left out, then reasons cut further (down to [`MIN_SHORT_REASON_WIDTH`]) or
/// dropped before the title is crushed below [`READABLE_TITLE_WIDTH`], then
/// the title cut down to [`MIN_TITLE_WIDTH`], and what still does not fit cut.
fn fitted(mut parts: Vec<Part>, room: usize) -> String {
    let room = room.max(essential_width(&parts));
    let over =
        |parts: &[Part], title_width| joined(parts, title_width).width().saturating_sub(room);
    let title = parts
        .iter()
        .find_map(|part| match part {
            Part::Title(title) => Some(title.width().min(TITLE_WIDTH)),
            _ => None,
        })
        .unwrap_or(0);
    // The widest the title can be with `parts` in the room, but no narrower
    // than `min_width`. A title cut at a space loses that space too, so a
    // first guess can be a column too wide.
    let fit_title = |parts: &[Part], min_width: usize| {
        let min_width = min_width.min(title);
        let mut width = title.saturating_sub(over(parts, title)).max(min_width);
        while width > min_width && over(parts, width) > 0 {
            width -= 1;
        }
        width
    };
    // Facts give way before a title is cut below a readable width.
    let readable = title.min(READABLE_TITLE_WIDTH);
    let give_way = |parts: &mut Vec<Part>, rank: Rank| {
        if over(parts, readable) > 0 {
            parts.retain(|part| !matches!(part, Part::Optional(given, _) if *given == rank));
        }
    };
    give_way(&mut parts, Rank::Directory);
    give_way(&mut parts, Rank::View);
    let excess = over(&parts, readable);
    shorten_reasons(&mut parts, excess, MIN_REASON_WIDTH);
    // Across projects it says where the row is, so it gives way last.
    give_way(&mut parts, Rank::Project);
    // Reasons yield below MIN_REASON_WIDTH (or drop when only an illegible
    // stub would fit) before the title is crushed below READABLE_TITLE_WIDTH,
    // and never hold budget that `format::clip` would immediately chop off.
    while over(&parts, readable) > 0 {
        let reason_widths: Vec<usize> = parts
            .iter()
            .filter_map(|part| match part {
                Part::Reason(text) => Some(text.width()),
                _ => None,
            })
            .collect();
        if reason_widths.is_empty() {
            break;
        }
        let excess = over(&parts, readable);
        let reducible: usize = reason_widths
            .iter()
            .map(|&width| width.saturating_sub(MIN_SHORT_REASON_WIDTH))
            .sum();
        if reducible >= excess {
            shorten_reasons(&mut parts, excess, MIN_SHORT_REASON_WIDTH);
            if over(&parts, readable) == 0 {
                break;
            }
        }
        let has_other = reason_widths.len() > 1
            || parts
                .iter()
                .any(|part| matches!(part, Part::Title(_) | Part::Essential(_) | Part::Kept(_)));
        if !has_other {
            shorten_reasons(&mut parts, excess, 1);
            break;
        }
        if let Some(last_reason) = parts
            .iter()
            .rposition(|part| matches!(part, Part::Reason(_)))
        {
            parts.remove(last_reason);
        } else {
            break;
        }
    }
    let title_width = fit_title(&parts, MIN_TITLE_WIDTH);
    let leading = parts
        .iter()
        .take_while(|part| matches!(part, Part::Title(_) | Part::Essential(_)))
        .count();
    let essential = joined(&parts[..leading], title_width);
    if essential.width() >= room {
        return essential;
    }
    super::format::clip(&joined(&parts, title_width), room)
}

/// The facts a row's context joins. `projects` says whether rows span projects,
/// so each names its own and shows its directory in full.
fn context_parts(
    row: &Row<'_>,
    length: usize,
    projects: bool,
    channel: Option<cagents::model::ChannelId>,
    now: u64,
) -> Vec<Part> {
    use cagents::agent_execution::{State, directory::Owner};
    let entry = row.entry;
    let checkout = entry.project.as_deref().map(primary_checkout);
    // Across projects a relative path would have no stated base.
    let root = checkout.filter(|_| !projects);
    let shown = |path: &std::path::Path| {
        (Some(path) != checkout).then(|| super::format::location(path, root))
    };
    let mut context = Vec::new();
    if let Some(title) = entry.title.as_deref().filter(|title| !title.is_empty()) {
        context.push(Part::Title(super::format::plain(title)));
    }
    if let Some(at) = row.active_at {
        context.push(Part::Essential(format!(
            "active {}",
            super::format::relative_time(at, now)
        )));
    }
    // Whoever messages the session learns the cost nowhere else beforehand.
    if let Some(tokens) = row.member.cold_context(now) {
        context.push(Part::Essential(format!(
            "cache cold ({} tokens)",
            token_count(tokens)
        )));
    }
    if let Some(limit) = row.limit {
        // Its state says that a limit stopped it; when it can go on is what
        // a row cut short must still say. A date fits; a provider's own
        // wording may not.
        context.extend(
            reset_phrase(limit, now)
                .map(|reset| Part::Essential(super::format::clip(&reset, MIN_REASON_WIDTH))),
        );
        context.push(Part::Reason(limit.summary.clone()));
    }
    if let Some(needs) = needs(row.member) {
        let summary = super::format::clip(&super::format::plain(needs), TITLE_WIDTH);
        context.push(Part::Reason(needs_phrase(
            &summary,
            asked_at_ms(row.member),
            now,
        )));
    }
    if row.limit.is_none()
        && let Some(going) = left_going(row.member, now)
    {
        context.push(Part::Reason(going));
    }
    // A limit already says what failed.
    if let Some(failure) = row.failure.filter(|_| row.limit.is_none()) {
        context.push(Part::Reason(format!(
            "failed: {}",
            super::format::plain(failure)
        )));
    }
    if projects && let Some(project) = &entry.project_name {
        context.push(Part::Optional(
            Rank::Project,
            format!("[{}]", super::format::plain(project)),
        ));
    }
    if let Some(directory) = entry.directory.as_deref().and_then(shown) {
        context.push(Part::Optional(Rank::Directory, directory));
    }
    if let Some(cagents::agent_execution::Placement::Worktree { path, .. }) = &entry.view_scope
        && entry.directory.as_ref() != Some(path)
    {
        context.push(Part::Optional(
            Rank::View,
            format!("view {}", super::format::location(path, root)),
        ));
    }
    match row.placement {
        Some(PanePlacement::Unshown) => context.push(Part::Kept("no pane".into())),
        Some(PanePlacement::Ambiguous) => context.push(Part::Kept("multiple panes".into())),
        None => {}
    }
    if entry.relation != Relation::Myself && channel.is_some() && entry.channel == channel {
        context.push(Part::Kept("my channel".into()));
    }
    let run = |delegation: &cagents::agent_execution::directory::Delegation| {
        delegation
            .run_state
            .map(|state| format!("run {}", super::agents::state_label(state).to_lowercase()))
    };
    // Of anyone else's run, only one needing attention is worth a word.
    let owned = |who: &str, delegation: &cagents::agent_execution::directory::Delegation| {
        let agent = delegation.agent.to_string();
        let agent = row.handle(super::format::prefix(&agent, length));
        let agent = format!("{who} {agent}");
        match run(delegation) {
            Some(run) => format!("{agent}, {run}"),
            None => agent,
        }
    };
    let attention = entry
        .delegation
        .as_ref()
        .filter(|delegation| {
            matches!(
                delegation.run_state,
                Some(State::Waiting | State::Failed | State::Interrupted)
            )
        })
        .and_then(run);
    let relation = match (entry.relation, entry.delegation.as_ref()) {
        (Relation::Myself, _) => Some("me".into()),
        (Relation::Parent, _) => Some(match attention {
            Some(run) => format!("my parent, {run}"),
            None => "my parent".into(),
        }),
        (Relation::Child, Some(delegation)) if delegation.owner == Owner::User => {
            Some(owned("user agent", delegation))
        }
        (Relation::Child, Some(delegation)) => Some(owned("my agent", delegation)),
        (Relation::Child, None) => Some("my agent".into()),
        (Relation::Peer, _) => attention.map(|run| format!("agent {run}")),
    };
    context.extend(relation.map(Part::Kept));
    context
}

/// How many columns of a title, or of what a session asks, a row shows; the
/// whole of it is in `--json`.
const TITLE_WIDTH: usize = 60;

/// How many columns of an account's label a listing or an account phrase
/// shows, with the key beside it when it has one; `--json` and
/// `cagents account info` give the whole label.
const LABEL_WIDTH: usize = 24;

/// An account's label as listings and account phrases show it, uncut, as
/// [`super::format::visible`] gives it; None for a label that shows nothing.
fn shown_label(account: &SessionAccount) -> Option<String> {
    super::format::shown(account.label.as_deref()?)
}

/// Names for the accounts one listing shows, the same in a row and in the
/// account table. An account is named by its label or email when it has
/// one, and otherwise by its key alone, since a row's provider column says
/// whose it is, with an opaque key shortened as IDs are. Where two
/// providers' keys would read the same, both are named with their provider.
/// A name another provider's account shares keeps its provider beside it,
/// and one another account of the same provider shares keeps its key, so
/// every account the listing names is told apart.
struct AccountNames {
    names: Vec<(String, String)>,
}

impl AccountNames {
    fn of(accounts: &[&SessionAccount]) -> Self {
        Self::within(accounts, LABEL_WIDTH)
    }

    /// [`Self::of`], with each label cut to `width` columns, and with the
    /// key that tells it from another beside it.
    fn within(accounts: &[&SessionAccount], width: usize) -> Self {
        let length = super::format::abbreviation(
            accounts
                .iter()
                .filter_map(|account| Self::opaque(account.id.as_str())),
        );
        let keys: Vec<String> = accounts
            .iter()
            .map(|account| {
                let id = account.id.as_str();
                let short = Self::short(id, length);
                let alike = accounts.iter().any(|other| {
                    other.id.as_str() != id && Self::short(other.id.as_str(), length) == short
                });
                match id.split_once('/') {
                    Some((provider, _)) if alike => format!("{provider}/{short}"),
                    _ => short,
                }
            })
            .collect();
        let labels: Vec<Option<String>> = accounts
            .iter()
            .map(|account| shown_label(account))
            .collect();
        let shared = |names: &[String], index: usize| {
            names
                .iter()
                .enumerate()
                .any(|(other, name)| other != index && *name == names[index])
        };
        let first: Vec<String> = labels
            .iter()
            .zip(&keys)
            .map(|(label, key)| match label {
                Some(label) => super::format::clip(label, width),
                None => key.clone(),
            })
            .collect();
        let mut names: Vec<String> = (0..first.len())
            .map(|index| match &labels[index] {
                Some(label) if shared(&first, index) => {
                    // Accounts of different providers that share a name are
                    // told apart by provider; only one provider's need keys.
                    let provider = |index: usize| {
                        accounts[index]
                            .id
                            .as_str()
                            .split_once('/')
                            .map_or("", |(provider, _)| provider)
                    };
                    let same_provider = (0..first.len()).any(|other| {
                        other != index
                            && first[other] == first[index]
                            && provider(other) == provider(index)
                    });
                    let key = if same_provider {
                        keys[index].clone()
                    } else {
                        provider(index).to_owned()
                    };
                    // At least a few columns of the label, beside even a
                    // long key.
                    let width = width
                        .saturating_sub(unicode_width::UnicodeWidthStr::width(key.as_str()) + 3)
                        .max(4);
                    format!("{} ({key})", super::format::clip(label, width))
                }
                _ => first[index].clone(),
            })
            .collect();
        // Keys differ from one another, so a label that still reads as
        // another name, as only a contrived one could, gives way to its key:
        // first one shown as it is, which reads as the other's whole name.
        while let Some(index) = {
            let alike = |&index: &usize| names[index] != keys[index] && shared(&names, index);
            (0..names.len())
                .filter(alike)
                .find(|&index| names[index] == first[index])
                .or_else(|| (0..names.len()).find(alike))
        } {
            names[index] = keys[index].clone();
        }
        Self {
            names: accounts
                .iter()
                .map(|account| account.id.as_str().to_owned())
                .zip(names)
                .collect(),
        }
    }

    /// The part of an account ID after its provider, when it is a UUID.
    fn opaque(id: &str) -> Option<&str> {
        let (_, key) = id.split_once('/')?;
        uuid::Uuid::parse_str(key).is_ok().then_some(key)
    }

    fn short(id: &str, length: usize) -> String {
        match Self::opaque(id) {
            Some(key) => super::format::prefix(key, length).to_owned(),
            None => id.split_once('/').map_or(id, |(_, key)| key).to_owned(),
        }
    }

    fn name(&self, id: &cagents::account::AccountId) -> String {
        self.names
            .iter()
            .find(|(known, _)| known == id.as_str())
            .map(|(_, name)| name.clone())
            .unwrap_or_default()
    }
}

/// Peers in the caller's own checkout are the ones most likely to collide.
fn shares_checkout(directory: &Sessions, entry: &Entry) -> bool {
    directory
        .caller
        .as_ref()
        .and_then(|me| me.session.worktree.as_ref())
        .is_some_and(|worktree| entry.worktree.as_ref() == Some(worktree))
}

fn current_directory() -> Result<PathBuf, AppError> {
    std::env::current_dir().map_err(|e| AppError::new("target", e))
}

fn read(scope: Scope) -> Result<Sessions, AppError> {
    let mut client = control_daemon_client()?;
    let mut directory = read_with(&mut client, scope)?;
    let standings = standings(&mut client);
    tell_standings(&mut directory.caller, &mut directory.sessions, &standings);
    if has_pending_requests(directory.caller.as_ref(), &directory.sessions) {
        let times = request_times(&mut client);
        tell_request_times(&mut directory.caller, &mut directory.sessions, &times);
    }
    Ok(directory)
}

/// The sessions in `scope`, read over a connection the caller already has.
pub(super) fn read_with(client: &mut ControlClient, scope: Scope) -> Result<Sessions, AppError> {
    let reply = client
        .agent(
            effective_authority(),
            Operation::Context {
                scope,
                standing: true,
            },
        )
        .map_err(protocol_error)?;
    match reply {
        Reply::Context(context) => Ok(context.into_sessions()),
        _ => Err(AppError::new(
            "sessions",
            "Unexpected reply from the background service",
        )),
    }
}

/// What [`read_listing`] read.
struct Found {
    listing: DaemonListing,
    answerers_left_out: u32,
    devices: Devices,
    omitted_devices: Vec<String>,
    channel_titles: BTreeMap<ChannelId, String>,
}

/// How [`list`] handles sessions on linked computers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkedDevices {
    /// Do not query linked devices.
    Skip,
    /// Include sessions on linked devices in the listing.
    Include,
    /// Leave linked devices' sessions out, but say how many run on each.
    Count,
    /// Leave linked devices' sessions out, and read linked device names from
    /// local `device-trust.json` with zero daemon IPC so human output can note
    /// that they were omitted.
    NoteOmitted,
}

fn linked_devices_mode(arguments: &SessionsArgs, remote: bool, human: bool) -> LinkedDevices {
    // A tree and a rollup describe one computer's sessions, and a remote
    // device's own links are not this computer's.
    if remote {
        return LinkedDevices::Skip;
    }
    if (arguments.all || (arguments.attention && arguments.project.is_none()))
        && !arguments.tree
        && !arguments.rollup
    {
        LinkedDevices::Include
    } else if arguments.project.is_some() {
        LinkedDevices::Skip
    } else if arguments.tree || arguments.rollup {
        if human {
            LinkedDevices::NoteOmitted
        } else {
            LinkedDevices::Skip
        }
    } else if arguments.fields.selected() {
        // Selected fields print this computer's rows and nothing else.
        LinkedDevices::Skip
    } else {
        LinkedDevices::Count
    }
}

/// The sessions on linked devices, or why they could not be read.
type Devices = Result<Vec<cagents::device_trust::DeviceSessions>, String>;

/// The sessions `listed` names, listing those of automations that answer
/// permission prompts only with `answerers`, and how many it left out. A
/// daemon from before that count leaves them out of a channel's members, and
/// out of every scope but all projects, without saying how many. Optionally
/// reads channel titles and/or linked devices' cached sessions on the same
/// connection.
fn read_listing(
    listed: Selection,
    answerers: bool,
    want_channel_titles: bool,
    linked_devices: LinkedDevices,
) -> Result<Found, AppError> {
    let mut client = control_daemon_client()?;
    if let Some(mut reply) = client
        .session_listing(effective_authority(), listed.clone(), answerers)
        .map_err(protocol_error)?
    {
        let (caller, sessions) = match &mut reply.listing {
            DaemonListing::Sessions(listing) => {
                let read = &mut listing.context.sessions;
                (&mut read.caller, &mut read.sessions)
            }
            DaemonListing::Members(members) => (&mut members.caller, &mut members.sessions),
        };
        tell_standings(caller, sessions, &standings(&mut client));
        if has_pending_requests(caller.as_ref(), sessions) {
            tell_request_times(caller, sessions, &request_times(&mut client));
        }
        let any_channel = has_channels(caller.as_ref(), sessions);
        let channel_titles = if want_channel_titles && any_channel {
            read_channel_titles(&mut client)
        } else {
            BTreeMap::new()
        };
        let (devices, omitted_devices) = match linked_devices {
            LinkedDevices::Include => (
                devices(&mut client).map(Option::unwrap_or_default),
                Vec::new(),
            ),
            LinkedDevices::Count => match devices(&mut client) {
                // A daemon that can't count them: name the devices at least.
                Ok(None) => (Ok(Vec::new()), locally_linked_devices()),
                counted => (counted.map(Option::unwrap_or_default), Vec::new()),
            },
            LinkedDevices::NoteOmitted => (Ok(Vec::new()), locally_linked_devices()),
            LinkedDevices::Skip => (Ok(Vec::new()), Vec::new()),
        };
        return Ok(Found {
            listing: reply.listing,
            answerers_left_out: reply.answerers_left_out,
            devices,
            omitted_devices,
            channel_titles,
        });
    }
    let operation = baseline_operation(listed, answerers)?;
    let mut listing = match client
        .agent(effective_authority(), operation)
        .map_err(protocol_error)?
    {
        Reply::SessionsWithPlacement(listing) => DaemonListing::Sessions(listing),
        Reply::Members(members) => DaemonListing::Members(members),
        _ => return Err(unexpected_reply()),
    };
    let (caller, sessions) = match &mut listing {
        DaemonListing::Sessions(listing) => {
            let read = &mut listing.context.sessions;
            (&mut read.caller, &mut read.sessions)
        }
        DaemonListing::Members(members) => (&mut members.caller, &mut members.sessions),
    };
    if has_pending_requests(caller.as_ref(), sessions) {
        tell_request_times(caller, sessions, &request_times(&mut client));
    }
    let any_channel = has_channels(caller.as_ref(), sessions);
    let channel_titles = if want_channel_titles && any_channel {
        read_channel_titles(&mut client)
    } else {
        BTreeMap::new()
    };
    // A daemon from before those reads knows of no other's sessions either.
    Ok(Found {
        listing,
        answerers_left_out: 0,
        devices: Ok(Vec::new()),
        omitted_devices: Vec::new(),
        channel_titles,
    })
}

fn has_channels(caller: Option<&Member>, sessions: &[Member]) -> bool {
    caller
        .into_iter()
        .chain(sessions)
        .any(|member| member.session.channel.is_some())
}

/// Channel titles from the shared workspace model, for human rollup output.
/// A rollup stands without them when the model cannot be read.
fn read_channel_titles(client: &mut ControlClient) -> BTreeMap<ChannelId, String> {
    client
        .read_workspace_model()
        .map(|model| {
            model
                .channels
                .into_iter()
                .map(|channel| (channel.id, channel.title))
                .collect()
        })
        .unwrap_or_else(|error| {
            tracing::debug!(%error, "cannot read channel titles");
            BTreeMap::new()
        })
}

/// Reads the names of linked computers that agents here may use from this
/// computer's local `device-trust.json`, without making any daemon IPC or
/// network roundtrip. Fails open with an empty list if absent or unreadable.
pub(super) fn locally_linked_devices() -> Vec<String> {
    cagents::instance::project_dirs()
        .map(|dirs| dirs.data_dir().join("device-trust.json"))
        .map(|path| locally_linked_devices_at(&path))
        .unwrap_or_default()
}

fn locally_linked_devices_at(path: &std::path::Path) -> Vec<String> {
    use std::io::Read as _;

    #[derive(serde::Deserialize)]
    struct TrustFile {
        #[serde(default)]
        links: Vec<TrustLink>,
    }

    #[derive(serde::Deserialize)]
    struct TrustLink {
        device: String,
        #[serde(default)]
        agents_allowed: bool,
    }

    const MAX_BYTES: u64 = 1 << 20;
    let Ok((file, metadata)) = cagents::secure_file::open_owned_regular_file_readonly(path) else {
        return Vec::new();
    };
    if metadata.len() > MAX_BYTES {
        return Vec::new();
    }
    let mut raw = String::new();
    if file.take(MAX_BYTES).read_to_string(&mut raw).is_err() {
        return Vec::new();
    }
    let Ok(parsed) = serde_json::from_str::<TrustFile>(&raw) else {
        return Vec::new();
    };
    parsed
        .links
        .into_iter()
        .filter(|link| link.agents_allowed && !link.device.trim().is_empty())
        .map(|link| link.device)
        .collect()
}

/// The sessions on the devices agents here may use; `None` from a daemon that
/// knows of none. As with [`standings`], a listing stands without them, saying
/// why, and `client` has no use after this.
fn devices(
    client: &mut ControlClient,
) -> Result<Option<Vec<cagents::device_trust::DeviceSessions>>, String> {
    client
        .elsewhere(Authority::from_environment())
        .map_err(|error| error.to_string())
}

/// What the daemon says each agent is doing. A listing stands without it, in
/// the words of a daemon that can't say. `client` has no use after this but
/// for a read as easily done without: a failed read may leave its reply
/// behind.
pub(super) fn standings(client: &mut ControlClient) -> BTreeMap<TerminalId, Standing> {
    client
        .agent_standings(effective_authority())
        .unwrap_or_else(|error| {
            tracing::debug!(%error, "cannot read what each agent is doing");
            BTreeMap::new()
        })
}

pub(super) fn tell_standings(
    caller: &mut Option<Member>,
    sessions: &mut [Member],
    standings: &BTreeMap<TerminalId, Standing>,
) {
    for member in caller.iter_mut().chain(sessions) {
        member.standing = standings.get(&member.session.id).copied();
    }
}

pub(super) fn has_pending_requests(caller: Option<&Member>, sessions: &[Member]) -> bool {
    caller
        .into_iter()
        .chain(sessions)
        .any(|member| member.request.is_some())
}

fn request_times(client: &mut ControlClient) -> BTreeMap<(TerminalId, String), u64> {
    client
        .chat_request_times(effective_authority())
        .unwrap_or_else(|error| {
            tracing::debug!(%error, "cannot read when pending requests were asked");
            BTreeMap::new()
        })
}

pub(super) fn tell_request_times(
    caller: &mut Option<Member>,
    sessions: &mut [Member],
    times: &BTreeMap<(TerminalId, String), u64>,
) {
    for member in caller.iter_mut().chain(sessions) {
        let Some(request) = member.request.as_mut() else {
            continue;
        };
        let asked_at = if !request.id.is_empty() {
            times.get(&(member.session.id, request.id.clone())).copied()
        } else {
            times
                .iter()
                .filter(|((chat_id, _), _)| *chat_id == member.session.id)
                .map(|(_, &at)| at)
                .min()
        };
        request.asked_at_ms = asked_at;
    }
}

/// The read a daemon without [`Selection`] reads gives instead: it lists
/// prompt-answering sessions only for every project, so it refuses a
/// channel's.
fn baseline_operation(listed: Selection, answerers: bool) -> Result<Operation, AppError> {
    match listed {
        Selection::Scope(scope) => Ok(Operation::SessionsWithPlacement(scope)),
        Selection::Channel(_) if answerers => Err(AppError::new(
            "unsupported",
            older_service(
                "The running cagents background service predates listing a channel's permission-answering agents.",
            ),
        )),
        Selection::Channel(channel) => Ok(Operation::Members(channel)),
    }
}

fn unexpected_reply() -> AppError {
    AppError::new("sessions", "Unexpected reply from the background service")
}

#[cfg(test)]
pub(super) mod tests;
