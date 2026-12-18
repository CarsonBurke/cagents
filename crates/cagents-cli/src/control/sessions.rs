use super::fields::{self, Detail, Row as Fields};
use super::format::listing_output;
use super::*;
use cagents::agent_execution::{
    Authority, Operation, Reply,
    directory::{
        Entry, Listed as Selection, Listing as DaemonListing, Member, Members, Owner,
        PanePlacement, Relation, Scope, SessionAccount, Sessions, Surface, UsageLimit,
    },
};
use cagents::control::grammar::sessions::*;
use cagents::model::ChannelId;
use cagents::workspace_model::primary_checkout;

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
    let more = omitted_line(&omitted);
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
        None if peers.is_empty() => "Not running inside a cagents session".to_owned(),
        None => format!("Not running inside a cagents session\n\n{}", listed.text),
    };
    let mut steps = Vec::new();
    if left_out {
        steps.push((
            format!("{program} ls --limit 0"),
            "lists every session here",
        ));
    }
    steps.extend(conversing(program, peers.iter().copied()));
    if channel.is_some() {
        steps.push((
            format!("{program} ls --channel"),
            "lists your channel, including ended sessions",
        ));
    }
    with_hint(human, &steps, bounds.width)
}

/// How to read and message the listed `sessions`, where any has a
/// conversation to read; a plain shell has none.
fn conversing<'a>(
    program: &str,
    mut sessions: impl Iterator<Item = &'a Member>,
) -> Vec<(String, &'static str)> {
    if sessions.any(|member| member.session.provider.is_some()) {
        vec![
            (format!("{program} transcript SESSION"), "reads one"),
            (format!("{program} send SESSION MESSAGE"), "messages one"),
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

pub(super) fn list(arguments: SessionsArgs) -> Result<CommandOutput, AppError> {
    let limit = arguments.limit;
    let filter = cagents::agent_execution::topology::SessionFilter {
        provider: arguments.provider,
        attention: arguments.attention,
    };
    if let Some(channel) = arguments.channel {
        let channel =
            if channel.is_empty() {
                None
            } else {
                Some(channel.parse().map_err(|_| {
                    AppError::new("target", format!("{channel} is not a channel UUID"))
                })?)
            };
        return members(
            channel,
            arguments.all,
            limit,
            filter,
            &arguments.fields.fields,
        );
    }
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
    // The daemon leaves sessions only `--all` shows out of this read, and
    // says how many.
    let (DaemonListing::Sessions(listing), answerers_left_out) =
        read_listing(Selection::Scope(scope), arguments.all)?
    else {
        return Err(unexpected_reply());
    };
    let directory = filter.filter_sessions(listing.context.into_sessions());
    if arguments.tree {
        let topology = cagents::agent_execution::topology::build_topology(&directory);
        let scope_word = fields::word(&directory.scope);
        return Ok(listing_output(
            "sessions",
            &topology,
            super::human_output(),
            topology_human,
            |topology| {
                json!({
                    "scope": scope_word,
                    "topology": topology,
                })
            },
        ));
    }
    if arguments.rollup {
        let report = cagents::agent_execution::topology::build_rollup(&directory);
        let scope_word = fields::word(&directory.scope);
        return Ok(listing_output(
            "sessions",
            &report,
            super::human_output(),
            rollup_human,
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
        super::human_output(),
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
            let mut data = listing_json(
                json!({ "scope": fields::word(&directory.scope) }),
                rows,
                None,
                selected,
                now,
            );
            annotate_placement(&mut data, &placement);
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

fn format_member_line(member: &Member) -> String {
    let id = member.session.id.to_string();
    let short = &id[..id.len().min(8)];
    let provider = member
        .session
        .provider
        .map_or("shell", |provider| provider.executable());
    let state = if member.exited {
        "exited".to_owned()
    } else {
        fields::word(member.session.state)
            .as_str()
            .unwrap_or("unknown")
            .to_owned()
    };
    let title = member
        .session
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or("(untitled)");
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
    if let Some(request) = &member.request {
        extras.push(format!("needs: {}", request.summary));
    }
    if extras.is_empty() {
        format!("{short}  {provider}  {state}  {title}")
    } else {
        format!(
            "{short}  {provider}  {state}  {title}  [{}]",
            extras.join(", ")
        )
    }
}

fn push_topology_node(
    node: &cagents::agent_execution::topology::TopologyNode,
    prefix: &str,
    connector: Option<&str>,
    lines: &mut Vec<String>,
) {
    match connector {
        Some(connector) => lines.push(format!(
            "{prefix}{connector}{}",
            format_member_line(&node.member)
        )),
        None => lines.push(format_member_line(&node.member)),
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
        push_topology_node(child, &next_prefix, Some(child_connector), lines);
    }
}

fn topology_human(topology: &cagents::agent_execution::topology::Topology) -> String {
    if topology.roots.is_empty() {
        return "No sessions".to_owned();
    }
    let mut lines = vec![format!(
        "Sessions: {} total ({} working, {} waiting, {} idle, {} exited; {} delegated)",
        topology.total_sessions,
        topology.active_sessions,
        topology.waiting_sessions,
        topology.idle_sessions,
        topology.exited_sessions,
        topology.delegated_agents,
    )];
    for root in &topology.roots {
        push_topology_node(root, "", None, &mut lines);
    }
    if !topology.approvals.is_empty() {
        lines.push(format!("Pending approvals ({}):", topology.approvals.len()));
        for approval in &topology.approvals {
            let label = approval
                .title
                .as_deref()
                .filter(|title| !title.is_empty())
                .unwrap_or("untitled");
            lines.push(format!(
                "  {} ({label}): {}",
                approval.session_id, approval.summary
            ));
        }
    }
    lines.join("\n")
}

fn format_scope_summary(rollup: &cagents::agent_execution::topology::ScopeRollup) -> String {
    let mut parts = vec![format!("{} sessions", rollup.total_sessions)];
    let mut states = Vec::new();
    if rollup.active_sessions > 0 {
        states.push(format!("{} working", rollup.active_sessions));
    }
    if rollup.waiting_sessions > 0 {
        states.push(format!("{} waiting", rollup.waiting_sessions));
    }
    if rollup.idle_sessions > 0 {
        states.push(format!("{} idle", rollup.idle_sessions));
    }
    if rollup.exited_sessions > 0 {
        states.push(format!("{} exited", rollup.exited_sessions));
    }
    if !states.is_empty() {
        parts.push(format!("({})", states.join(", ")));
    }
    if rollup.delegated_agents > 0 {
        parts.push(format!("{} delegated", rollup.delegated_agents));
    }
    if rollup.pending_requests > 0 {
        parts.push(format!("{} pending", rollup.pending_requests));
    }
    if rollup.rate_limited_sessions > 0 {
        parts.push(format!("{} limited", rollup.rate_limited_sessions));
    }
    if rollup.total_context_tokens > 0 {
        let mut ctx = format!("ctx {}", format_tokens(rollup.total_context_tokens));
        if let Some(max) = rollup.max_context_fraction {
            ctx.push_str(&format!(" (max {:.0}%)", max * 100.0));
        }
        parts.push(ctx);
    }
    parts.join("  ")
}

fn rollup_human(report: &cagents::agent_execution::topology::RollupReport) -> String {
    if report.projects.is_empty() {
        return "No sessions".to_owned();
    }
    let mut lines = vec![format!("Total: {}", format_scope_summary(&report.totals))];
    for project in &report.projects {
        lines.push(format!(
            "{}  {}",
            project.project_name,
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
                "  {connector}{name}  {}",
                format_scope_summary(&worktree.rollup)
            ));
        }
    }
    if !report.channels.is_empty() {
        lines.push("Channels:".to_owned());
        for channel in &report.channels {
            lines.push(format!(
                "  {}  {}",
                channel.channel,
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
/// permission prompts that only `--all` lists.
struct Listing<'a> {
    program: &'a str,
    again: &'a str,
    widened: bool,
    answerers_left_out: u32,
}

/// How a hint names the `count` sessions of automations that answer
/// permission prompts a listing left out; `None` when it left out none. It
/// is short, since a hint breaks lines only between its steps.
fn answerers_left_out(count: u32) -> Option<String> {
    let sessions = if count == 1 { "session" } else { "sessions" };
    (count > 0).then(|| format!("{count} permission-answering {sessions}"))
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
    let listed = list_human(
        shown.iter().map(|member| Row {
            placement: placement.get(&member.session.id).copied(),
            ..Row::from(*member)
        }),
        channel,
        listing
            .widened
            .then_some("not run in an open project, so listing all of them"),
        omitted_line(&omitted),
        bounds,
        now,
    );
    let human = listed.text;
    // What `--all` adds: every project, past one project's listing, and
    // the sessions of automations that answer permission prompts. The count
    // is of those this listing left out, so name its project as theirs.
    let answerers = answerers_left_out(listing.answerers_left_out);
    let everything = match (&directory.scope, answerers) {
        (Scope::All, Some(answerers)) => Some(format!("also lists {answerers}")),
        (_, Some(answerers)) => Some(format!(
            "lists every project, and this project's {answerers}"
        )),
        (Scope::Project(_), None) => Some("lists every project".to_owned()),
        (_, None) => None,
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
    steps.extend(conversing(program, directory.sessions.iter()));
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
            "moves a specific pane when several show a session",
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
/// lowest first: the caller; its parent and agents; live sessions held up,
/// being limited, waiting on the user, failed or running an agent that
/// needs attention; working ones; peers `beside` the caller; then the rest.
/// A session that has exited is held up by nothing, however it ended.
fn urgency(member: &Member, beside: &impl Fn(&Entry) -> bool) -> u8 {
    let entry = &member.session;
    let live = !member.exited;
    let held = cagents::agent_execution::topology::member_needs_attention(member);
    match entry.relation {
        Relation::Myself => 0,
        Relation::Parent | Relation::Child => 1,
        Relation::Peer if held => 2,
        Relation::Peer if live && entry.state == cagents::agent::ActivityState::Working => 3,
        Relation::Peer if beside(entry) => 4,
        Relation::Peer => 5,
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
fn omitted_line(omitted: &[&Member]) -> Option<String> {
    let mut states: BTreeMap<String, usize> = BTreeMap::new();
    for member in omitted {
        let state = member
            .state_label()
            .unwrap_or(if member.session.provider.is_none() {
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
    super::budget::more(omitted.len(), ["session", "sessions"], &detail)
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

/// A session's prompt cache as `--json` reports it: whether it is `cold` at
/// `now`, when it likely expires in Unix seconds, the context in tokens a
/// message would read again were it cold, and whether its lifetime was
/// `reported` by the provider, `observed`, or `assumed` from the provider's
/// documentation.
pub(super) fn cache_json(member: &Member, now: u64, detail: Detail) -> Value {
    use cagents::agent_execution::directory::{TtlBasis, Warmth};
    let Some(cache) = &member.cache else {
        return Value::Null;
    };
    Fields::new(detail)
        .put("cold", member.warmth(now) == Warmth::Cold)
        .put("expires_at", fields::seconds(cache.expires_at()))
        .put("context_tokens", cache.context_tokens)
        .put(
            "basis",
            match cache.basis {
                TtlBasis::Assumed => "assumed",
                TtlBasis::Observed => "observed",
                TtlBasis::Reported => "reported",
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
    mut data: Value,
    members: impl IntoIterator<Item = &'a Member>,
    channel: Option<ChannelId>,
    selected: &[String],
    now: u64,
) -> Value {
    let members: Vec<&Member> = members.into_iter().collect();
    let detail = Detail::of(selected);
    let rows = members
        .iter()
        .map(|member| session_row(member, channel, detail, now))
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
/// `exited` or `limited` outrank the provider's last activity, and a live
/// terminal with no observed agent has none. `project`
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
        .put("state", member.state_label())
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
            member.limit.as_ref().map(|limit| {
                Fields::new(detail)
                    .put("summary", &limit.summary)
                    .put("reset", &limit.reset)
                    .put("resets_at", limit.resets_at)
                    .into_value()
            }),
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
                    .put("left_percent", fields::percent(window.remaining_fraction))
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

/// A usage limit in a phrase: "Claude weekly limit reached, resets in 9 hr".
/// A reset the account's usage reading dates is given relative to `now`, in
/// Unix milliseconds; otherwise as the provider worded it.
pub(super) fn limit_phrase(limit: &UsageLimit, now: u64) -> String {
    let mut phrase = limit.summary.clone();
    match (limit.resets_at.filter(|at| *at >= 0), &limit.reset) {
        (Some(at), _) => {
            phrase.push_str(", resets ");
            phrase.push_str(&super::format::relative_time(
                (at as u64).saturating_mul(1000),
                now,
            ));
        }
        (None, Some(reset)) => {
            phrase.push_str(", resets ");
            phrase.push_str(reset);
        }
        (None, None) => {}
    }
    phrase
}

/// A limited row's word on its limit, with when it resets first, so that a
/// row cut short still says when it can work again: "stopped, resets in 2 hr:
/// Claude weekly limit reached".
fn stopped_phrase(limit: &UsageLimit, now: u64) -> String {
    let reset = match (limit.resets_at.filter(|at| *at >= 0), &limit.reset) {
        (Some(at), _) => Some(format!(
            "resets {}",
            super::format::relative_time((at as u64).saturating_mul(1000), now)
        )),
        (None, Some(reset)) => Some(format!("resets {reset}")),
        (None, None) => None,
    };
    match reset {
        Some(reset) => format!("stopped, {reset}: {}", limit.summary),
        None => format!("stopped: {}", limit.summary),
    }
}

/// An account and what is left of it, in a phrase:
/// "claude me@example.com: 17% of Weekly left, resets in 3 days". The
/// account is named by its provider and its label or email, which
/// `--account` takes, and by its whole ID only when nothing names it.
pub(super) fn account_phrase(account: &SessionAccount, now: u64) -> String {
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
    format!("{name}: {}", allowance_phrase(account, now))
}

/// What is left of an account: "17% of Weekly left, resets in 3 days".
fn allowance_phrase(account: &SessionAccount, now: u64) -> String {
    match (
        account.tightest(),
        allowance(&account.remaining, account.status, now),
    ) {
        (None, (unknown, _)) => unknown,
        (Some(_), (left, resets)) => {
            let mut phrase = format!("{left} left");
            if let Some(resets) = resets {
                phrase.push_str(&format!(", resets {resets}"));
            }
            if account.stale {
                phrase.push_str(" (as last read; may be out of date)");
            }
            phrase
        }
    }
}

/// What is left of the tightest of an account's `remaining` windows, as a
/// whole percentage rounded down, such as "17% of Weekly", or why that is
/// not known; and when the window resets, such as "in 3 days". A listing
/// marks a stale reading after the percentage. `status` is how the account
/// stands, where known.
pub(super) fn allowance(
    remaining: &[cagents::account::info::RemainingWindow],
    status: Option<cagents::account::UsageStatus>,
    now: u64,
) -> (String, Option<String>) {
    use cagents::account::UsageStatus;
    let Some(window) = cagents::account::info::RemainingWindow::tightest(remaining) else {
        return (
            match status {
                Some(UsageStatus::NeedsLogin) => "needs sign-in",
                // Every window it read has reset since, so what is left now
                // is not known until it is read again.
                _ if !remaining.is_empty() => "reset since last read",
                Some(UsageStatus::Limited) => "limited",
                _ => "allowance unknown",
            }
            .into(),
            None,
        );
    };
    let left = format!(
        "{}% of {}",
        fields::percent(window.remaining_fraction),
        window.window.label
    );
    let resets = window
        .window
        .resets_at
        .filter(|at| *at >= 0)
        .map(|at| super::format::relative_time((at as u64).saturating_mul(1000), now));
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
    let (DaemonListing::Members(members), answerers_left_out) =
        read_listing(Selection::Channel(channel), answerers)?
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
        let none = format!("No sessions in channel {channel}");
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
        omitted_line(&omitted),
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
        }
    }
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

/// Session rows, each on one line of at most `bounds.width` columns, then
/// each account they run on that needs attention and what is left of it,
/// once however many rows share it. Session and agent IDs are the shortest
/// prefixes that tell them apart; a plain shell's is whole, since only
/// `terminal` commands take it and they need all of it. A project every
/// row shares is named once, with where it is, rather than on each row, and
/// directories are shown relative to it. `channel` is the caller's, so a
/// session sharing it is marked. `scope` names what else every row shares,
/// beside the project. Callers choose and order the rows.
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
        return Listed {
            text: "No live sessions".into(),
            accounts_left_out: false,
        };
    };
    let ids: Vec<String> = rows
        .iter()
        .flat_map(|row| {
            row.entry
                .provider
                .map(|_| row.entry.id.to_string())
                .into_iter()
                .chain(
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
    let mut cells: Vec<[String; 5]> = rows
        .iter()
        .map(|row| {
            let id = row.entry.id.to_string();
            [
                match row.entry.provider {
                    Some(_) => super::format::prefix(&id, length).to_owned(),
                    None => id,
                },
                row.entry
                    .provider
                    .map_or("shell", |p| p.executable())
                    .into(),
                row.state.unwrap_or("-").into(),
                row.account
                    .map(|account| names.name(&account.id))
                    .unwrap_or_default(),
                String::new(),
            ]
        })
        .collect();
    // Each row keeps to one line: its context gets what the columns before
    // it leave.
    const HEADERS: [&str; 5] = ["SESSION", "PROVIDER", "STATE", "ACCOUNT", "CONTEXT"];
    let parts: Vec<Vec<Part>> = rows
        .iter()
        .map(|row| context_parts(row, length, shared.is_none(), channel, now))
        .collect();
    for (cells, parts) in cells.iter_mut().zip(&parts) {
        cells[4] = joined(parts, TITLE_WIDTH);
    }
    let kept = super::format::columns_in_use(&cells);
    let width_before = |cells: &[[String; 5]]| -> usize {
        (0..4)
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
    let short = (before + MIN_CONTEXT_WIDTH).saturating_sub(bounds.width);
    if kept[3] && short > 0 {
        names = AccountNames::within(
            &accounts,
            LABEL_WIDTH.saturating_sub(short).max(MIN_ACCOUNT_WIDTH),
        );
        for (cells, row) in cells.iter_mut().zip(&rows) {
            if let Some(account) = row.account {
                cells[3] = names.name(&account.id);
            }
        }
        before = width_before(&cells);
    }
    let room = bounds.width.saturating_sub(before).max(MIN_CONTEXT_WIDTH);
    for (cells, parts) in cells.iter_mut().zip(parts) {
        cells[4] = fitted(parts, room);
    }
    let mut human = super::format::table_of(HEADERS, cells, kept, "No live sessions");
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
    let shares: Vec<String> = project
        .into_iter()
        .chain(scope.map(str::to_owned))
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
                    let (mut left, resets) = allowance(&account.remaining, account.status, now);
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
/// is limited, or its reading says it is limited or running low, or that it
/// needs sign-in. A stale reading is no basis for saying it runs low. What
/// is left of every account is in `cagents account list`.
fn pressing(account: &SessionAccount, rows: &[Row<'_>]) -> bool {
    use cagents::account::UsageStatus;
    rows.iter()
        .any(|row| row.limit.is_some() && row.account.is_some_and(|other| other.id == account.id))
        || match account.status {
            Some(UsageStatus::NeedsLogin) => true,
            Some(UsageStatus::Limited | UsageStatus::Warning) => !account.stale,
            _ => false,
        }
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

/// A token count in a few characters, such as `120k` or `1.2M`.
pub(super) fn token_count(tokens: u64) -> String {
    match tokens {
        0..1_000 => tokens.to_string(),
        1_000..1_000_000 => format!("{}k", tokens / 1_000),
        _ => format!("{}.{}M", tokens / 1_000_000, tokens / 100_000 % 10),
    }
}

/// That a message woke a session whose prompt cache had likely expired, with
/// the `tokens` of context its provider reads again. `whose` names the
/// session, such as `Its` after a line that names it.
pub(super) fn cold_wake(whose: &str, tokens: u64) -> String {
    format!(
        "{whose} prompt cache had likely expired, so its provider reads all {} tokens of its context again.",
        token_count(tokens)
    )
}

/// One fact in a row's context, and how readily it gives way when the row
/// has no room for all of them.
enum Part {
    /// Shown whatever room there is, though the context may still be cut.
    Kept(String),
    /// The row's title, which is cut before anything gives way.
    Title(String),
    /// Left out where there is no room for it, the lowest rank first. Each
    /// of these is in `--json`.
    Optional(Rank, String),
}

/// The order in which a row's optional facts give way, first to last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Directory,
    View,
    // The listing is ordered by activity, so when a row last worked says
    // less than that waking it would read its whole context again.
    Active,
    Cache,
    Project,
}

/// `parts` in one phrase, with the title cut to `title_width` columns.
fn joined(parts: &[Part], title_width: usize) -> String {
    parts
        .iter()
        .map(|part| match part {
            Part::Kept(text) | Part::Optional(_, text) => text.clone(),
            Part::Title(title) => format!("\"{}\"", super::format::clip(title, title_width)),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// `parts` in at most `room` columns: the title cut first, down to
/// [`READABLE_TITLE_WIDTH`], then optional facts left out by rank, then the
/// title cut down to [`MIN_TITLE_WIDTH`], then the project left out, and what
/// still does not fit cut.
fn fitted(mut parts: Vec<Part>, room: usize) -> String {
    let width = |text: &str| unicode_width::UnicodeWidthStr::width(text);
    let over =
        |parts: &[Part], title_width| width(&joined(parts, title_width)).saturating_sub(room);
    let title = parts
        .iter()
        .find_map(|part| match part {
            Part::Title(title) => Some(width(title).min(TITLE_WIDTH)),
            _ => None,
        })
        .unwrap_or(0);
    // The widest the title can be with `parts` in the room, but no narrower
    // than it may be cut to. A title cut at a space loses that space too,
    // so a first guess can be a column too wide.
    let title_width = |parts: &[Part]| {
        let mut width = title
            .saturating_sub(over(parts, title))
            .max(MIN_TITLE_WIDTH);
        while width > MIN_TITLE_WIDTH && over(parts, width) > 0 {
            width -= 1;
        }
        width
    };
    // Facts give way before a title is cut below a readable width.
    let readable = title.min(READABLE_TITLE_WIDTH);
    // A row's project gives way last, and only once its title is as short
    // as it may be: across projects it says where the row is.
    let give_way = |parts: &mut Vec<Part>, rank: Rank, title_width: usize| {
        if over(parts, title_width) > 0 {
            parts.retain(|part| !matches!(part, Part::Optional(given, _) if *given == rank));
        }
    };
    for rank in [Rank::Directory, Rank::View, Rank::Active, Rank::Cache] {
        give_way(&mut parts, rank, readable);
    }
    give_way(&mut parts, Rank::Project, MIN_TITLE_WIDTH);
    super::format::clip(&joined(&parts, title_width(&parts)), room)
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
    if let Some(limit) = row.limit {
        context.push(Part::Kept(stopped_phrase(limit, now)));
    }
    if let Some(tokens) = row.member.cold_context(now) {
        context.push(Part::Optional(
            Rank::Cache,
            format!("cache cold ({} tokens)", token_count(tokens)),
        ));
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
    if let Some(title) = entry.title.as_deref().filter(|title| !title.is_empty()) {
        context.push(Part::Title(super::format::plain(title)));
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
    // Only an agent the caller owns can be controlled by its ID; of
    // anyone else's run, only one needing attention is worth a word.
    let owned = |who: &str, delegation: &cagents::agent_execution::directory::Delegation| {
        let agent = delegation.agent.to_string();
        let agent = format!("{who} {}", super::format::prefix(&agent, length));
        match run(delegation) {
            Some(run) => format!("{agent}, {run}"),
            None => agent,
        }
    };
    let attention = entry
        .delegation
        .as_ref()
        .filter(|delegation| matches!(delegation.run_state, Some(State::Waiting | State::Failed)))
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
    if let Some(at) = row.active_at {
        context.push(Part::Optional(
            Rank::Active,
            format!("active {}", super::format::relative_time(at, now)),
        ));
    }
    // A limit already says what failed.
    if let Some(failure) = row.failure.filter(|_| row.limit.is_none()) {
        context.push(Part::Kept(format!(
            "failed: {}",
            super::format::plain(failure)
        )));
    }
    context
}

/// How many columns of a title a row shows; the whole title is in `--json`.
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
    read_with(&mut control_daemon_client()?, scope)
}

/// The sessions in `scope`, read over a connection the caller already has.
pub(super) fn read_with(client: &mut ControlClient, scope: Scope) -> Result<Sessions, AppError> {
    let reply = client
        .agent(
            Authority::from_environment(),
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
            "Unexpected reply from the daemon",
        )),
    }
}

/// The sessions `listed` names, listing those of automations that answer
/// permission prompts only with `answerers`, and how many it left out. A
/// daemon from before that count leaves them out of a channel's members, and
/// out of every scope but all projects, without saying how many.
fn read_listing(listed: Selection, answerers: bool) -> Result<(DaemonListing, u32), AppError> {
    let mut client = control_daemon_client()?;
    if let Some(reply) = client
        .session_listing(Authority::from_environment(), listed.clone(), answerers)
        .map_err(protocol_error)?
    {
        return Ok((reply.listing, reply.answerers_left_out));
    }
    let operation = baseline_operation(listed, answerers)?;
    let listing = match client
        .agent(Authority::from_environment(), operation)
        .map_err(protocol_error)?
    {
        Reply::SessionsWithPlacement(listing) => DaemonListing::Sessions(listing),
        Reply::Members(members) => DaemonListing::Members(members),
        _ => return Err(unexpected_reply()),
    };
    Ok((listing, 0))
}

/// The read a daemon without [`Selection`] reads gives instead: it lists
/// prompt-answering sessions only for every project, so it refuses a
/// channel's.
fn baseline_operation(listed: Selection, answerers: bool) -> Result<Operation, AppError> {
    match listed {
        Selection::Scope(scope) => Ok(Operation::SessionsWithPlacement(scope)),
        Selection::Channel(_) if answerers => Err(AppError::new(
            "unsupported",
            "The running cagents daemon predates listing a channel's permission-answering sessions. Restart cagents to update it.",
        )),
        Selection::Channel(channel) => Ok(Operation::Members(channel)),
    }
}

fn unexpected_reply() -> AppError {
    AppError::new("sessions", "Unexpected reply from the daemon")
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use cagents::agent::ActivityState;
    use cagents::agent_execution::{
        Lineage, Placement, State,
        directory::{Delegation, Owner, Surface},
    };

    /// What a row adds beyond its ID, provider, state and account, most
    /// pressing first, with its title cut to [`TITLE_WIDTH`].
    fn context(
        row: &Row<'_>,
        length: usize,
        projects: bool,
        channel: Option<cagents::model::ChannelId>,
        now: u64,
    ) -> String {
        joined(
            &context_parts(row, length, projects, channel, now),
            TITLE_WIDTH,
        )
    }

    /// Bounds that cut nothing, for tests of what a row says.
    const WIDE: Bounds = Bounds {
        rows: usize::MAX,
        width: usize::MAX,
    };

    /// [`list_human`]'s text for `rows`, uncut.
    fn list_wide<'a>(rows: impl IntoIterator<Item = Row<'a>>, now: u64) -> String {
        list_human(rows, None, None, None, WIDE, now).text
    }

    /// [`sessions_human`], uncut, as `program ls` prints it.
    fn sessions_wide(
        directory: &Sessions,
        placement: &BTreeMap<TerminalId, PanePlacement>,
        program: &str,
        now: u64,
    ) -> String {
        let listing = Listing {
            program,
            again: &format!("{program} ls"),
            widened: false,
            answerers_left_out: 0,
        };
        sessions_human(directory, placement, &listing, WIDE, now)
    }

    pub(in crate::control) fn entry() -> Entry {
        let id = "00000000-0000-4000-8000-000000000001".parse().unwrap();
        Entry {
            id,
            surface: Surface::Chat,
            provider: Some(cagents::agent::Provider::Claude),
            title: Some("review\n\u{1b}title".into()),
            channel: None,
            view_scope: Some(Placement::Worktree {
                repository: "/fixture/.git".into(),
                path: "/fixture/linked".into(),
            }),
            channel_repository: None,
            lineage_channel: None,
            state: ActivityState::Waiting,
            directory: Some("/fixture/linked".into()),
            worktree: Some("/fixture/linked".into()),
            project: Some("/fixture/.git".into()),
            project_name: Some("Fixture".into()),
            delegation: Some(Delegation {
                agent: "00000000-0000-4000-8000-000000000002".parse().unwrap(),
                owner: Owner::User,
                run: Some("00000000-0000-4000-8000-000000000004".parse().unwrap()),
                run_state: Some(State::Interrupted),
            }),
            relation: Relation::Child,
            lineage: Lineage("00000000-0000-4000-8000-000000000003".parse().unwrap()),
        }
    }

    /// What a busy machine's daemon reports outside every open project: 150
    /// sessions across six projects, most of them idle chats whose prompt
    /// caches went cold, each titled by a long first prompt; a few working,
    /// waiting, limited, failed or exited; on eight accounts whose readings
    /// are mostly stale, one of them limited. The caller is a plain shell.
    /// `now` is an hour past the newest activity.
    pub(in crate::control) fn large_directory(now: u64) -> Sessions {
        use cagents::agent_execution::directory::{PromptCache, TtlBasis};
        const HOUR: u64 = 3600 * 1000;
        let projects = [
            "repositories",
            "trading_bot_0",
            "bitlearn",
            "redact",
            "dotfiles",
            "notes",
        ];
        let accounts: Vec<SessionAccount> = (0..8)
            .map(|index| {
                let mut account = SessionAccount {
                    id: format!("claude/a84362d7-c93d-4130-af49-34e6fd23b5{index:02}")
                        .parse()
                        .unwrap(),
                    label: Some(format!("person{index}@example.com")),
                    status: Some(if index == 0 {
                        cagents::account::UsageStatus::Limited
                    } else {
                        cagents::account::UsageStatus::Warning
                    }),
                    ..account(if index == 0 { 0.0 } else { 0.5 }, index != 0)
                };
                account.remaining[0].window.resets_at = Some((now / 1000 + 3 * 86_400) as i64);
                account
            })
            .collect();
        let caller = live(Entry {
            directory: Some("/home/person".into()),
            ..shell("ffffffff-0000-4000-8000-000000000000", Relation::Myself)
        });
        let sessions = (0..150u64)
            .map(|index| {
                let project = projects[index as usize % projects.len()];
                let mut session = entry();
                session.id = format!("{index:08x}-0000-4000-8000-000000000001")
                    .parse()
                    .unwrap();
                session.lineage = Lineage(session.id);
                session.relation = Relation::Peer;
                session.delegation = None;
                session.view_scope = None;
                session.provider = Some(if index % 3 == 0 {
                    cagents::agent::Provider::Antigravity
                } else {
                    cagents::agent::Provider::Claude
                });
                session.project = Some(format!("/home/person/{project}/.git").into());
                session.project_name = Some(project.into());
                session.directory =
                    Some(format!("/home/person/{project}/.worktrees/task-{index}").into());
                session.worktree = session.directory.clone();
                session.title = Some(format!(
                    "first prompt {index}: please look into why the nightly job keeps                      failing on the integration lane and fix whatever is wrong with it"
                ));
                session.state = match index {
                    0..4 => ActivityState::Working,
                    4..6 => ActivityState::Question,
                    _ => ActivityState::Idle,
                };
                let mut member = live(session);
                member.active_at = Some(now - HOUR - index * 7 * 60 * 1000);
                member.account = Some(accounts[index as usize % accounts.len()].clone());
                member.cache = Some(PromptCache {
                    requested_at: now - 2 * HOUR - index * 60 * 1000,
                    ttl_ms: HOUR,
                    basis: TtlBasis::Assumed,
                    context_tokens: 553_000,
                });
                match index {
                    6 => {
                        member.limit = Some(UsageLimit {
                            summary: "Claude weekly limit reached".into(),
                            reset: None,
                            resets_at: Some((now / 1000 + 5 * 3600) as i64),
                        });
                        member.account = Some(accounts[0].clone());
                    }
                    7 => member.failure = Some("provider exited with status 1".into()),
                    8 | 9 => member.exited = true,
                    // Long gone, however it ended, it needs no attention.
                    149 => {
                        member.exited = true;
                        member.failure = Some("provider exited with status 1".into());
                    }
                    _ => {}
                }
                member
            })
            .collect();
        Sessions {
            caller: Some(caller),
            scope: Scope::All,
            sessions,
        }
    }

    /// The size of `text`: its lines and bytes.
    pub(in crate::control) fn size(text: &str) -> (usize, usize) {
        (text.lines().count(), text.len())
    }

    /// The default listing of a busy machine fits a page: the sessions
    /// that need attention, then the most recently active, each on one line,
    /// and a line saying what it left out and how to list it.
    #[test]
    fn a_large_state_lists_in_a_bounded_page() {
        let now = 1_800_000_000_000;
        let directory = large_directory(now);
        let bounds = Bounds {
            rows: super::super::budget::DEFAULT_ROWS,
            width: super::super::budget::LINE_WIDTH,
        };
        let listing = Listing {
            program: "cagents",
            again: "cagents ls",
            widened: true,
            answerers_left_out: 0,
        };
        let human = sessions_human(&directory, &BTreeMap::new(), &listing, bounds, now);
        let (lines, bytes) = size(&human);
        assert!(
            lines <= 30 && bytes <= 3_200,
            "{lines} lines, {bytes} bytes:\n{human}"
        );
        // Every line keeps to the width, the hint's too.
        for line in human.lines() {
            assert!(
                unicode_width::UnicodeWidthStr::width(line) <= bounds.width,
                "{line}"
            );
        }
        let rows: Vec<&str> = human.lines().skip(1).take(bounds.rows).collect();
        assert!(rows[0].ends_with("; me"), "{human}");
        // Working, waiting, limited and failed sessions come first.
        for (row, state) in rows[1..].iter().zip([
            "waiting", "waiting", "limited", "idle", "working", "working", "working", "working",
        ]) {
            assert!(row.contains(&format!(" {state} ")), "{row}\n{human}");
        }
        // Each says what it is about, but for one whose limit takes its room.
        assert!(
            rows[1..]
                .iter()
                .all(|row| row.contains("\"first prompt") || row.contains("stopped, ")),
            "{human}"
        );
        // A limited row cut short still says when it can work again.
        assert!(
            rows.iter()
                .any(|row| row.contains(" limited ") && row.contains("stopped, resets in 5 hr")),
            "{human}"
        );
        assert!(!human.contains("00000095"), "{human}");
        assert!(
            human.contains(
                "\n+131 more sessions (idle 130, exited 1; bitlearn 22, dotfiles 22, notes 22, \
                 redact 22 and 2 more projects)\n\
                 (not run in an open project, so listing all of them)\n\n\
                 ACCOUNT              LEFT          RESETS\n\
                 person0@example.com  0% of Weekly  in 3 days\n"
            ),
            "{human}"
        );
        assert!(!human.contains("(stale)"), "{human}");
        assert!(
            human.ends_with(
                "\nhint: `cagents ls --limit 0` lists them all; \
                 `cagents ls --project NAME` lists one project's;\n      \
                 `cagents transcript SESSION` reads one; \
                 `cagents send SESSION MESSAGE` messages one;\n      \
                 `cagents account list` shows what is left of every account"
            ),
            "{human}"
        );

        // Asked for all of them, every row is listed, each still on one line.
        let all = sessions_human(
            &directory,
            &BTreeMap::new(),
            &listing,
            Bounds {
                rows: usize::MAX,
                ..bounds
            },
            now,
        );
        let listed = all
            .lines()
            .skip(1)
            .take_while(|line| !line.starts_with('('))
            .count();
        assert_eq!(listed, 151, "{all}");
        assert!(!all.contains(" more session"), "{all}");
        assert!(
            all.lines()
                .all(|line| unicode_width::UnicodeWidthStr::width(line) <= bounds.width),
            "{all}"
        );
    }

    /// #7395: a plain shell's whole ID and long account labels leave a row's
    /// context too little room, so the labels are cut and the row still fits.
    #[test]
    fn long_account_labels_give_way_beside_a_shells_whole_id() {
        let now = 1_800_000_000_000;
        let mut directory = large_directory(now);
        for member in directory.caller.iter_mut().chain(&mut directory.sessions) {
            if let Some(account) = &mut member.account {
                account.label = Some(format!(
                    "{}-on-a-long-label",
                    account.label.as_deref().unwrap_or("someone")
                ));
            }
        }
        let bounds = Bounds {
            rows: usize::MAX,
            width: super::super::budget::LINE_WIDTH,
        };
        let listing = Listing {
            program: "cagents",
            again: "cagents ls",
            widened: true,
            answerers_left_out: 0,
        };
        let human = sessions_human(&directory, &BTreeMap::new(), &listing, bounds, now);
        assert!(
            human.contains("ffffffff-0000-4000-8000-000000000000"),
            "{human}"
        );
        for line in human.lines() {
            assert!(
                unicode_width::UnicodeWidthStr::width(line) <= bounds.width,
                "{line}\n{human}"
            );
        }
        // The rows and the account table name the account alike.
        assert!(
            human.contains("  person0@example.com-…  stopped, resets in 5 hr"),
            "{human}"
        );
        assert!(
            human.contains("\nperson0@example.com-…  0% of Weekly"),
            "{human}"
        );
        // Accounts whose cut labels would read alike keep their keys, which
        // differ early, as random ones do.
        for member in directory.caller.iter_mut().chain(&mut directory.sessions) {
            if let Some(account) = &mut member.account {
                let id = account.id.as_str().to_owned();
                account.id = format!(
                    "claude/{}0fba49-c93d-4130-af49-34e6fd23b500",
                    &id[id.len() - 2..]
                )
                .parse()
                .unwrap();
                account.label = Some("someone-with-a-long-label@example.com".into());
            }
        }
        let alike = sessions_human(&directory, &BTreeMap::new(), &listing, bounds, now);
        // Past the caller, the first sixteen rows use all eight accounts.
        let rows: Vec<&str> = alike.lines().skip(2).take(16).collect();
        let accounts: std::collections::BTreeSet<&str> = rows
            .iter()
            .map(|row| {
                row.split("  ")
                    .map(str::trim)
                    .filter(|cell| !cell.is_empty())
                    .nth(3)
                    .unwrap()
            })
            .collect();
        assert_eq!(accounts.len(), 8, "{alike}");
        for line in alike.lines() {
            assert!(
                unicode_width::UnicodeWidthStr::width(line) <= bounds.width,
                "{line}\n{alike}"
            );
        }
    }

    /// `whoami` outside cagents and a channel's members are cut to the same
    /// page.
    #[test]
    fn whoami_and_a_channel_list_in_a_bounded_page() {
        let now = 1_800_000_000_000;
        let mut directory = large_directory(now);
        let bounds = Bounds {
            rows: super::super::budget::DEFAULT_ROWS,
            width: super::super::budget::LINE_WIDTH,
        };
        directory.caller = None;
        let peers = related(&directory);
        let who = whoami_human(&directory, &peers, "cagents", bounds, now);
        let (lines, bytes) = size(&who);
        assert!(
            lines <= 30 && bytes <= 3_200,
            "{lines} lines, {bytes} bytes:\n{who}"
        );
        assert!(
            who.contains("\n+130 more sessions (idle 129, exited 1; "),
            "{who}"
        );
        assert!(
            who.contains("hint: `cagents ls --limit 0` lists every session here; "),
            "{who}"
        );

        let channel = "00000000-0000-4000-8000-0000000000c1".parse().unwrap();
        let members = Members {
            channel,
            caller: None,
            sessions: directory.sessions,
        };
        let human = members_human(&members, 0, "cagents", "cagents ls --channel", bounds, now);
        let (lines, bytes) = size(&human);
        assert!(
            lines <= 30 && bytes <= 3_200,
            "{lines} lines, {bytes} bytes:\n{human}"
        );
        assert!(
            human.contains("hint: `cagents ls --channel --limit 0` lists them all; "),
            "{human}"
        );
    }

    /// A row with more to say than its line has room for keeps what matters
    /// most: its title is cut while it still reads, then its directory,
    /// activity and cache give way, in that order, then the title is cut
    /// further, and only then its project.
    #[test]
    fn a_crowded_row_gives_way_by_what_matters_least() {
        let parts = || {
            vec![
                Part::Kept("stopped: limit".into()),
                Part::Optional(Rank::Cache, "cache cold (553k tokens)".into()),
                Part::Optional(Rank::Project, "[notes]".into()),
                Part::Optional(Rank::Directory, "/a/long/directory".into()),
                Part::Title("a title that goes on and on and on".into()),
                Part::Optional(Rank::Active, "active 1 hr ago".into()),
            ]
        };
        let full = joined(&parts(), TITLE_WIDTH);
        assert_eq!(fitted(parts(), 200), full);
        assert_eq!(
            fitted(parts(), full.len() - 1),
            "stopped: limit; cache cold (553k tokens); [notes]; /a/long/directory; \
             \"a title that goes on and on and…\"; active 1 hr ago"
        );
        assert_eq!(
            fitted(parts(), full.len() - 4),
            "stopped: limit; cache cold (553k tokens); [notes]; \
             \"a title that goes on and on and on\"; active 1 hr ago"
        );
        let crowded = fitted(parts(), 86);
        assert!(
            crowded.contains("cache cold") && !crowded.contains("active"),
            "{crowded}"
        );
        assert_eq!(
            fitted(parts(), 46),
            "stopped: limit; [notes]; \"a title that goes…\""
        );
        assert_eq!(
            fitted(parts(), 70),
            "stopped: limit; [notes]; \"a title that goes on and on and on\""
        );
        assert_eq!(
            fitted(parts(), 40),
            "stopped: limit; \"a title that goes on…\""
        );
        assert!(unicode_width::UnicodeWidthStr::width(fitted(parts(), 10).as_str()) <= 10);
    }

    /// A session that has exited waits on nothing, however it ended; a peer
    /// in the caller's checkout comes before others idle elsewhere.
    #[test]
    fn only_live_sessions_are_held_up_and_neighbours_come_first() {
        let mut peer = live(Entry {
            relation: Relation::Peer,
            delegation: None,
            state: ActivityState::Idle,
            ..entry()
        });
        assert_eq!(urgency(&peer, &|_| false), 5);
        assert_eq!(urgency(&peer, &|_| true), 4);
        peer.failure = Some("provider exited with status 1".into());
        assert_eq!(urgency(&peer, &|_| false), 2);
        peer.exited = true;
        assert_eq!(urgency(&peer, &|_| false), 5);
    }

    /// #2073: a conversation no pane shows says so in both listings.
    #[test]
    fn a_session_no_pane_shows_says_so_and_how_to_show_it() {
        let mut entry = entry();
        entry.delegation = None;
        entry.view_scope = None;
        entry.relation = Relation::Peer;
        let id = entry.id;
        let directory = Sessions {
            caller: None,
            scope: Scope::All,
            sessions: vec![live(entry)],
        };
        let unshown = BTreeMap::from([(id, PanePlacement::Unshown)]);
        let listed = sessions_wide(&directory, &unshown, "cagents", 0);
        assert!(listed.contains("no pane"), "{listed}");
        assert!(
            listed.contains(
                "`cagents channel move SESSION --to CHANNEL` shows one with no pane in a channel"
            ),
            "{listed}"
        );
        assert!(!sessions_wide(&directory, &BTreeMap::new(), "cagents", 0).contains("no pane"));

        let mut data = listing_json(json!({}), &directory.sessions, None, &[], 0);
        annotate_placement(&mut data, &unshown);
        assert_eq!(data["sessions"][0]["no_pane"], json!(true));
        let mut data = listing_json(json!({}), &directory.sessions, None, &[], 0);
        annotate_placement(&mut data, &BTreeMap::new());
        assert!(data["sessions"][0].get("no_pane").is_none());

        let ambiguous = BTreeMap::from([(id, PanePlacement::Ambiguous)]);
        let listed = sessions_wide(&directory, &ambiguous, "cagents", 0);
        assert!(listed.contains("multiple panes"), "{listed}");
        assert!(!listed.contains("no pane"), "{listed}");
        assert!(
            listed.contains("channel move PANE --to CHANNEL"),
            "{listed}"
        );
        annotate_placement(&mut data, &ambiguous);
        assert_eq!(data["sessions"][0]["pane_ambiguous"], json!(true));
        assert!(data["sessions"][0].get("no_pane").is_none());
    }

    #[test]
    fn a_session_with_a_cold_cache_says_so_only_where_it_matters() {
        use cagents::agent_execution::directory::{PromptCache, TtlBasis};
        const HOUR: u64 = 3600 * 1000;
        let mut member = live(entry());
        member.cache = Some(PromptCache {
            requested_at: 0,
            ttl_ms: HOUR,
            basis: TtlBasis::Assumed,
            context_tokens: 120_000,
        });
        let row = |member: &Member, now| context(&Row::from(member), 8, false, None, now);
        assert!(row(&member, 2 * HOUR).starts_with("cache cold (120k tokens); "));
        assert_eq!(
            session_row(&member, None, Detail::Sparse, 2 * HOUR)["cache"],
            json!({
                "cold": true,
                "expires_at": 3600,
                "context_tokens": 120_000,
                "basis": "assumed",
            })
        );
        assert_eq!(session_json(&member, 2 * HOUR)["cache"]["cold"], true);

        // Still warm, too little context to matter, the caller itself, or
        // working: nothing to say.
        let quiet = |member: &Member, now| {
            assert!(!row(member, now).contains("cache"), "{}", row(member, now));
            assert!(
                session_row(member, None, Detail::Sparse, now)
                    .get("cache")
                    .is_none()
            );
            assert!(session_json(member, now).get("cache").is_none());
        };
        quiet(&member, HOUR / 2);
        let mut small = member.clone();
        small.cache.as_mut().unwrap().context_tokens = 4_000;
        quiet(&small, 2 * HOUR);
        let mut me = member.clone();
        me.session.relation = Relation::Myself;
        quiet(&me, 2 * HOUR);
        let mut working = member.clone();
        working.session.state = ActivityState::Working;
        quiet(&working, 2 * HOUR);
        // Selected, it is reported whatever it says.
        assert_eq!(
            session_row(&member, None, Detail::Complete, HOUR / 2)["cache"]["cold"],
            false
        );
    }

    pub(in crate::control) fn live(session: Entry) -> Member {
        Member {
            session,
            exited: false,
            failure: None,
            active_at: None,
            limit: None,
            account: None,
            cache: None,
            context: None,
            request: None,
        }
    }

    #[test]
    fn a_prompt_cache_is_warm_until_it_likely_expires() {
        use cagents::agent_execution::directory::{PromptCache, TtlBasis, Warmth};
        let mut member = live(entry());
        assert_eq!(member.warmth(0), Warmth::Unknown);
        member.cache = Some(PromptCache {
            requested_at: 1_000,
            ttl_ms: 60_000,
            basis: TtlBasis::Reported,
            context_tokens: 50_000,
        });
        assert_eq!(member.warmth(60_999), Warmth::Warm);
        assert_eq!(member.warmth(61_000), Warmth::Cold);
        // Working keeps it warm; an exited session is reopened cold.
        member.session.state = ActivityState::Working;
        assert_eq!(member.warmth(120_000), Warmth::Warm);
        member.exited = true;
        assert_eq!(member.warmth(2_000), Warmth::Cold);
    }

    #[test]
    fn lineage_context_keeps_the_frozen_entry_wire_layout_and_reports_cli_json() {
        use cagents::agent_execution::directory::{ChannelHome, Context};
        let mut caller = entry();
        let frozen = postcard::to_allocvec(&caller).unwrap();
        let home = ChannelHome {
            id: ChannelId::new(),
            repository: "/fixture/.git".into(),
        };
        caller.lineage_channel = Some(home.clone());
        assert_eq!(postcard::to_allocvec(&caller).unwrap(), frozen);
        let context = Context {
            sessions: Sessions {
                caller: Some(live(caller)),
                scope: Scope::All,
                sessions: vec![],
            },
            lineage_channel: Some(home.clone()),
        };
        let bytes = postcard::to_allocvec(&context).unwrap();
        let decoded: Context = postcard::from_bytes(&bytes).unwrap();
        assert!(
            decoded
                .sessions
                .caller
                .as_ref()
                .unwrap()
                .session
                .lineage_channel
                .is_none()
        );
        let sessions = decoded.into_sessions();
        // Its repository is the session's project, so it is not repeated.
        assert_eq!(
            session_row(sessions.caller.as_ref().unwrap(), None, Detail::Sparse, 0)["lineage_channel"],
            json!({ "id": home.id })
        );
    }

    #[test]
    fn listing_json_states_each_fact_once() {
        let mut first = live(entry());
        first.account = Some(account(0.74, false));
        first.limit = Some(UsageLimit {
            summary: "Claude weekly limit reached".into(),
            reset: None,
            resets_at: Some(3 * 3600),
        });
        let mut second = live(Entry {
            id: "00000000-0000-4000-8000-000000000005".parse().unwrap(),
            lineage: Lineage("00000000-0000-4000-8000-000000000005".parse().unwrap()),
            relation: Relation::Peer,
            directory: Some("/fixture/linked/src".into()),
            view_scope: None,
            channel: Some(ChannelId::new()),
            channel_repository: Some("/fixture/.git".into()),
            title: None,
            ..entry()
        });
        second.account = first.account.clone();
        second.exited = true;
        second.active_at = Some(60_000);
        let data = listing_json(json!({ "scope": "All" }), [&first, &second], None, &[], 0);
        assert_eq!(
            data,
            json!({
                "scope": "All",
                "sessions": [
                    {
                        "id": "00000000-0000-4000-8000-000000000001",
                        "relation": "child",
                        "provider": "claude",
                        "state": "limited",
                        "title": "review\n\u{1b}title",
                        "project": "Fixture",
                        "directory": "/fixture/linked",
                        "worktree_view": "/fixture/linked",
                        "lineage": "00000000-0000-4000-8000-000000000003",
                        "agent": "00000000-0000-4000-8000-000000000002",
                        "run": "00000000-0000-4000-8000-000000000004",
                        "run_state": "interrupted",
                        "account": "claude/system",
                        "limit": {"summary": "Claude weekly limit reached", "resets_at": 3 * 3600},
                    },
                    {
                        "id": "00000000-0000-4000-8000-000000000005",
                        "provider": "claude",
                        "state": "exited",
                        "project": "Fixture",
                        "directory": "/fixture/linked/src",
                        "worktree": "/fixture/linked",
                        "channel": second.session.channel,
                        "agent": "00000000-0000-4000-8000-000000000002",
                        "owner": "user",
                        "run": "00000000-0000-4000-8000-000000000004",
                        "run_state": "interrupted",
                        "account": "claude/system",
                        "active_at": 60,
                    },
                ],
                // The account both run on, once, as whole percentages.
                "accounts": {"claude/system": {
                    "label": "work",
                    "status": "warning",
                    "windows": [{
                        "window": "Weekly",
                        "left_percent": 74,
                        "resets_at": 3 * 3600,
                        "binding": true,
                    }],
                }},
            })
        );
        // Selected fields alone, from every row, each stated in full: a
        // listing of a channel still names it, and a peer and a chat say so.
        let channel = second.session.channel;
        assert_eq!(
            listing_json(
                json!({}),
                [&first, &second],
                channel,
                &[
                    "state".into(),
                    "channel".into(),
                    "relation".into(),
                    "surface".into(),
                    "failure".into(),
                ],
                0,
            ),
            json!({"sessions": [
                {
                    "state": "limited",
                    "channel": first.session.channel,
                    "relation": "child",
                    "surface": "chat",
                    "failure": null,
                },
                {
                    "state": "exited",
                    "channel": channel,
                    "relation": "peer",
                    "surface": "chat",
                    "failure": null,
                },
            ]})
        );
    }

    fn account(remaining: f32, stale: bool) -> SessionAccount {
        use cagents::account::{UsageStatus, UsageWindow, WindowKind, info::RemainingWindow};
        SessionAccount {
            id: "claude/system".parse().unwrap(),
            label: Some("work".into()),
            status: Some(UsageStatus::Warning),
            remaining: vec![RemainingWindow {
                window: UsageWindow {
                    key: "weekly".into(),
                    kind: WindowKind::Weekly,
                    label: "Weekly".into(),
                    used: 1.0 - remaining,
                    resets_at: Some(3 * 3600),
                    span_secs: None,
                    binding: true,
                },
                remaining_fraction: remaining,
                reset_elapsed: false,
            }],
            stale,
            observed_at: None,
            ordinary_usage_allowed: None,
        }
    }

    #[test]
    fn a_limited_session_reads_limited_with_its_reset_and_account() {
        let mut member = live(entry());
        member.failure = Some("Claude weekly limit reached · resets 3pm".into());
        member.limit = Some(UsageLimit {
            summary: "Claude weekly limit reached".into(),
            reset: Some("3pm".into()),
            resets_at: Some(3 * 3600),
        });
        member.account = Some(account(0.0, false));
        let human = list_wide(std::iter::once(Row::from(&member)), 3600 * 1000);
        let lines: Vec<&str> = human.lines().collect();
        assert_eq!(
            lines[0].split_whitespace().collect::<Vec<_>>(),
            ["SESSION", "PROVIDER", "STATE", "ACCOUNT", "CONTEXT"]
        );
        let row = lines[1];
        assert!(row.contains(" limited  work "), "{row}");
        assert!(
            row.contains("stopped, resets in 2 hr: Claude weekly limit reached"),
            "{row}"
        );
        assert!(
            !row.contains("failed:"),
            "the limit already says what failed: {row}"
        );
        assert_eq!(
            lines[2..],
            [
                "(project Fixture at /fixture)",
                "",
                "ACCOUNT  LEFT          RESETS",
                "work     0% of Weekly  in 2 hr",
            ]
        );

        let value = session_json(&member, 0);
        assert_eq!(value["state"], "Limited");
        assert_eq!(value["limit"]["summary"], "Claude weekly limit reached");
        assert_eq!(value["limit"]["resets_at"], 3 * 3600);
        assert_eq!(value["account"]["id"], "claude/system");
        assert_eq!(value["account"]["remaining"][0]["remaining_fraction"], 0.0);
        assert_eq!(value["id"], json!(member.session.id));

        // Without a dated reading, the provider's own words date the reset.
        member.limit.as_mut().unwrap().resets_at = None;
        assert_eq!(
            limit_phrase(member.limit.as_ref().unwrap(), 0),
            "Claude weekly limit reached, resets 3pm"
        );
        member.limit = None;
        let value = session_json(&member, 0);
        assert_eq!(value["state"], "Waiting");
        assert!(value["limit"].is_null());
    }

    #[test]
    fn an_account_phrase_says_when_its_reading_is_stale_or_missing() {
        assert_eq!(
            account_phrase(&account(0.42, true), 3600 * 1000),
            "claude work: 42% of Weekly left, resets in 2 hr (as last read; may be out of date)"
        );
        let mut unknown = account(0.42, false);
        unknown.remaining.clear();
        unknown.label = None;
        assert_eq!(
            account_phrase(&unknown, 0),
            "claude/system: allowance unknown"
        );
        unknown.status = Some(cagents::account::UsageStatus::NeedsLogin);
        assert_eq!(account_phrase(&unknown, 0), "claude/system: needs sign-in");
    }

    /// A phrase shows a label as a listing does, after its provider: a
    /// newline or direction override in it neither ends the line nor turns
    /// what follows around, and a long one is cut.
    #[test]
    fn an_account_phrase_shows_its_label_as_a_listing_does() {
        let mut labelled = account(0.42, false);
        labelled.remaining.clear();
        labelled.label = Some("team\n\u{202E}plan\u{200B}".into());
        assert_eq!(
            account_phrase(&labelled, 0),
            "claude team plan: allowance unknown"
        );
        labelled.label = Some("Team plan shared with the design group".into());
        assert_eq!(
            account_phrase(&labelled, 0),
            "claude Team plan shared with t…: allowance unknown"
        );
        labelled.label = Some("\u{200B} \t".into());
        assert_eq!(
            account_phrase(&labelled, 0),
            "claude/system: allowance unknown"
        );
    }

    /// The account table names only accounts that need attention, and
    /// none on a stale reading alone; `cagents account list` has the rest.
    #[test]
    fn only_accounts_that_need_attention_are_tabled() {
        use cagents::account::UsageStatus;
        let listed = |account: SessionAccount, limited: bool| {
            let mut member = live(entry());
            member.account = Some(account);
            if limited {
                member.limit = Some(UsageLimit {
                    summary: "Claude usage limit reached".into(),
                    reset: None,
                    resets_at: None,
                });
            }
            let listed = list_human(
                std::iter::once(Row::from(&member)),
                None,
                None,
                None,
                WIDE,
                0,
            );
            (listed.text.contains("\nACCOUNT "), listed.accounts_left_out)
        };
        let with = |status, stale| SessionAccount {
            status: Some(status),
            ..account(0.5, stale)
        };
        assert_eq!(
            listed(with(UsageStatus::Warning, false), false),
            (true, false)
        );
        assert_eq!(
            listed(with(UsageStatus::Warning, true), false),
            (false, true)
        );
        assert_eq!(listed(with(UsageStatus::Ok, false), false), (false, true));
        assert_eq!(
            listed(with(UsageStatus::NeedsLogin, true), false),
            (true, false)
        );
        assert_eq!(listed(with(UsageStatus::Ok, true), true), (true, false));
    }

    #[test]
    fn each_account_is_listed_once_after_the_rows_that_run_on_it() {
        let opaque = "claude/a84362d7-c93d-4130-af49-34e6fd23b531";
        let mut shared = account(0.06, false);
        shared.id = opaque.parse().unwrap();
        shared.label = None;
        let rows: Vec<Member> = (1..=3)
            .map(|index| {
                let mut session = entry();
                session.id = format!("{index}0000000-0000-4000-8000-000000000001")
                    .parse()
                    .unwrap();
                session.delegation = None;
                session.title = None;
                let mut member = live(session);
                member.account = Some(if index == 2 {
                    account(0.73, false)
                } else {
                    shared.clone()
                });
                member
            })
            .collect();
        let human = list_wide(rows.iter().map(Row::from), 3600 * 1000);
        let lines: Vec<&str> = human.lines().collect();
        assert!(
            lines[1].starts_with("10000000  claude    waiting  a84362d7  "),
            "{human}"
        );
        assert!(
            lines[2].starts_with("20000000  claude    waiting  work      "),
            "{human}"
        );
        // The table names each account as its rows do.
        assert_eq!(
            lines[4..],
            [
                "(project Fixture at /fixture)",
                "",
                "ACCOUNT   LEFT           RESETS",
                "a84362d7  6% of Weekly   in 2 hr",
                "work      73% of Weekly  in 2 hr",
            ],
            "{human}"
        );
    }

    /// Two providers' accounts with the same key are told apart by provider
    /// wherever either is named.
    #[test]
    fn accounts_that_would_read_alike_are_named_with_their_provider() {
        let mut claude = account(0.5, false);
        claude.label = None;
        let mut codex = claude.clone();
        codex.id = "codex/system".parse().unwrap();
        let mut other = claude.clone();
        other.id = "codex/a84362d7-c93d-4130-af49-34e6fd23b531"
            .parse()
            .unwrap();
        let names = AccountNames::of(&[&claude, &codex, &other]);
        assert_eq!(names.name(&claude.id), "claude/system");
        assert_eq!(names.name(&codex.id), "codex/system");
        assert_eq!(names.name(&other.id), "a84362d7");
    }

    /// A label names its account, cut to a few columns; labels that would
    /// read alike keep their keys beside them, and a blank one is no label.
    #[test]
    fn a_label_names_its_account_unless_it_would_read_as_another() {
        let with = |id: &str, label: Option<&str>| {
            let mut account = account(0.5, false);
            account.id = id.parse().unwrap();
            account.label = label.map(str::to_owned);
            account
        };
        let work = with("claude/a84362d7-c93d-4130-af49-34e6fd23b531", Some("work"));
        let also = with("claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11", Some("work"));
        let long = with(
            "claude/c9d2a4f1-1b2c-4d3e-8f4a-5b6c7d8e9f00",
            Some("Personal Max plan, shared with the team"),
        );
        let longer = with(
            "claude/d0e1f2a3-1b2c-4d3e-8f4a-5b6c7d8e9f00",
            Some("Personal Max plan, shared with family"),
        );
        let blank = with("claude/e1f2a3b4-1b2c-4d3e-8f4a-5b6c7d8e9f00", Some(" \t"));
        let key = with(
            "claude/f2a3b4c5-1b2c-4d3e-8f4a-5b6c7d8e9f00",
            Some("e1f2a3b4"),
        );
        let system = with("claude/system", Some("work (a84362d7)"));
        let names = AccountNames::of(&[&work, &also, &long, &longer, &blank, &key, &system]);
        assert_eq!(names.name(&work.id), "work (a84362d7)");
        assert_eq!(names.name(&also.id), "work (b31315e3)");
        // Cut to fit beside the key in as many columns as a label alone.
        assert_eq!(names.name(&long.id), "Personal Max… (c9d2a4f1)");
        assert_eq!(names.name(&longer.id), "Personal Max… (d0e1f2a3)");
        assert_eq!(names.name(&blank.id), "e1f2a3b4");
        assert_eq!(names.name(&key.id), "e1f2a3b4 (f2a3b4c5)");
        // A label that reads as another account's whole name gives way to
        // its key.
        assert_eq!(names.name(&system.id), "system");

        let names = AccountNames::of(&[&work, &long]);
        assert_eq!(names.name(&work.id), "work");
        assert_eq!(names.name(&long.id), "Personal Max plan, shar…");

        // Wide characters are cut by the columns they take.
        let wide = with(
            "claude/a84362d7-c93d-4130-af49-34e6fd23b531",
            Some("研究チーム共有プランの長い名前"),
        );
        let names = AccountNames::of(&[&wide]);
        assert_eq!(names.name(&wide.id), "研究チーム共有プランの…");
    }

    /// Another provider's account of the same name is told apart by its
    /// provider, not a key: `--account PROVIDER/NAME` names it.
    #[test]
    fn a_name_two_providers_share_is_told_apart_by_provider() {
        let with = |id: &str| {
            let mut account = account(0.5, false);
            account.id = id.parse().unwrap();
            account.label = Some("me@example.org".into());
            account
        };
        let codex = with("codex/system");
        let claude = with("claude/d67d88ca-dded-45f9-882c-fd5d96064159");
        let names = AccountNames::of(&[&codex, &claude]);
        assert_eq!(names.name(&codex.id), "me@example.org (codex)");
        assert_eq!(names.name(&claude.id), "me@example.org (claude)");
        let names = AccountNames::of(&[&claude]);
        assert_eq!(names.name(&claude.id), "me@example.org");
    }

    /// Characters that show nothing are left out, so two labels that look
    /// alike are told apart, and whitespace reads as one space, not a gap
    /// between columns.
    #[test]
    fn a_label_is_shown_as_it_reads() {
        let with = |id: &str, label: &str| {
            let mut account = account(0.5, false);
            account.id = id.parse().unwrap();
            account.label = Some(label.to_owned());
            account
        };
        let plain = with("claude/a84362d7-c93d-4130-af49-34e6fd23b531", "work");
        let hidden = with(
            "claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11",
            "work\u{200B}",
        );
        let names = AccountNames::of(&[&plain, &hidden]);
        assert_eq!(names.name(&plain.id), "work (a84362d7)");
        assert_eq!(names.name(&hidden.id), "work (b31315e3)");
        let blank = with("claude/c9d2a4f1-1b2c-4d3e-8f4a-5b6c7d8e9f00", "\u{200B}");
        assert_eq!(AccountNames::of(&[&blank]).name(&blank.id), "c9d2a4f1");
    }

    #[test]
    fn a_channel_lists_how_each_member_ended_and_when_it_last_worked() {
        let mut session = entry();
        session.relation = Relation::Peer;
        session.delegation = None;
        session.view_scope = None;
        session.title = None;
        let channel = "00000000-0000-4000-8000-0000000000c1".parse().unwrap();
        let exited = Member {
            session,
            exited: true,
            failure: Some("Claude usage limit reached · resets 3pm".into()),
            active_at: Some(0),
            limit: None,
            account: None,
            cache: None,
            context: None,
            request: None,
        };
        let mut members = Members {
            channel,
            caller: None,
            sessions: vec![exited],
        };
        let human = members_human(
            &members,
            0,
            "cagents",
            "cagents ls --channel",
            WIDE,
            12 * 60_000,
        );
        let row = human.lines().nth(1).unwrap();
        assert!(row.contains(" exited "), "{row}");
        assert!(row.contains("; active 12 min ago"), "{row}");
        assert!(
            row.ends_with("; failed: Claude usage limit reached · resets 3pm"),
            "{row}"
        );
        assert!(!row.contains("my channel"), "{row}");
        assert!(
            human.ends_with(&format!(
                "\n(project Fixture at /fixture; channel {channel})\n\
                 hint: `cagents transcript SESSION` reads one"
            )),
            "{human}"
        );

        let mut me = members.sessions[0].clone();
        me.session.relation = Relation::Myself;
        members.caller = Some(me);
        assert!(
            members_human(&members, 0, "cagents", "cagents ls --channel", WIDE, 0)
                .contains(&format!("; your channel {channel})\n"))
        );

        members.caller = None;
        members.sessions.clear();
        assert_eq!(
            members_human(&members, 0, "cagents", "cagents ls --channel", WIDE, 0),
            format!("No sessions in channel {channel}")
        );
    }

    /// A listing that left out sessions of automations that answer permission
    /// prompts says how many, and that `--all` lists them.
    #[test]
    fn a_listing_says_how_many_prompt_answering_sessions_it_left_out() {
        let channel: ChannelId = "00000000-0000-4000-8000-0000000000c1".parse().unwrap();
        let members = Members {
            channel,
            caller: None,
            sessions: Vec::new(),
        };
        assert_eq!(
            members_human(&members, 2, "cagents", "cagents ls --channel", WIDE, 0),
            format!(
                "No sessions in channel {channel}\n\
                 hint: `cagents ls --channel --all` also lists 2 permission-answering sessions"
            )
        );
        let directory = |scope| Sessions {
            caller: None,
            scope,
            sessions: vec![live(entry())],
        };
        let human = |program: &str, scope, left_out, bounds| {
            let listing = Listing {
                program,
                again: &format!("{program} ls"),
                widened: false,
                answerers_left_out: left_out,
            };
            sessions_human(&directory(scope), &BTreeMap::new(), &listing, bounds, 0)
        };
        let hint = |human: String| human[human.find("hint:").unwrap()..].to_owned();
        assert_eq!(
            hint(human("cagents", Scope::All, 1, WIDE)),
            "hint: `cagents transcript SESSION` reads one; `cagents send SESSION MESSAGE` \
             messages one; `cagents ls --all` also lists 1 permission-answering session"
        );
        // The daemon serves a directory's listing as its project's, and the
        // count is that project's, not every project's.
        assert!(
            hint(human("cagents", Scope::Project("/fixture".into()), 3, WIDE)).contains(
                "`cagents ls --all` lists every project, and this project's 3 \
                 permission-answering sessions"
            )
        );
        assert!(
            !hint(human("cagents", Scope::Project("/fixture".into()), 0, WIDE))
                .contains("permission-answering")
        );

        // At the default width every line fits, also with a device named.
        // A hint breaks only between its steps, so a step can't: a channel's
        // fits named in full, but not also behind a device's name.
        let narrow = Bounds {
            rows: usize::MAX,
            width: 120,
        };
        let mut lines = vec![members_human(
            &members,
            12,
            "cagents",
            &format!("cagents ls --channel {channel}"),
            narrow,
            0,
        )];
        for program in ["cagents", "cagents --device fw16"] {
            lines.push(human(
                program,
                Scope::Project("/fixture".into()),
                12,
                narrow,
            ));
            lines.push(human(program, Scope::All, 12, narrow));
        }
        for text in lines {
            assert!(text.contains("12 permission-answering"), "{text}");
            for line in text.lines() {
                assert!(
                    unicode_width::UnicodeWidthStr::width(line) <= 120,
                    "{line:?} in\n{text}"
                );
            }
        }
    }

    /// A daemon from before the count is read without it, and refuses only
    /// what it can't do: list a channel's prompt-answering sessions.
    #[test]
    fn an_older_daemon_is_read_without_the_count() {
        let Err(refusal) = baseline_operation(Selection::Channel(None), true) else {
            panic!("an older daemon can't list a channel's prompt-answering sessions");
        };
        assert_eq!(refusal.kind, "unsupported");
        assert!(
            refusal.message.ends_with("Restart cagents to update it."),
            "{}",
            refusal.message
        );
        assert!(matches!(
            baseline_operation(Selection::Channel(None), false),
            Ok(Operation::Members(None))
        ));
        assert!(matches!(
            baseline_operation(Selection::Scope(Scope::All), true),
            Ok(Operation::SessionsWithPlacement(Scope::All))
        ));
    }

    #[test]
    fn readable_session_rows_keep_identity_and_delegation_context_without_repeating_scope() {
        let entry = entry();
        let before = serde_json::to_value(&entry).unwrap();
        let member = live(entry.clone());
        let human = list_wide(std::iter::once(Row::from(&member)), 0);
        let lines: Vec<&str> = human.lines().collect();
        assert_eq!(
            lines[0].split_whitespace().collect::<Vec<_>>(),
            ["SESSION", "PROVIDER", "STATE", "CONTEXT"]
        );
        // The session and its agent share eight digits, so both are shown
        // until they differ.
        assert_eq!(
            lines[1],
            "00000000-0000-4000-8000-000000000001  claude    waiting  \
             linked; \"review  title\"; \
             user agent 00000000-0000-4000-8000-000000000002, run outcome uncertain"
        );
        // The project is named once, with the checkout its directories are
        // relative to; the view is the session's own directory.
        assert_eq!(lines[2..], ["(project Fixture at /fixture)"]);
        for debug in ["Some(", "None", "Interrupted", "{ ", "_ms", "lineage"] {
            assert!(!human.contains(debug), "{human}");
        }
        assert!(!human.contains('\u{1b}'));
        assert_eq!(serde_json::to_value(&entry).unwrap(), before);
    }

    #[test]
    fn rows_across_projects_name_their_own_and_place_directories_in_them() {
        let mut primary = entry();
        primary.directory = Some("/fixture".into());
        primary.view_scope = None;
        primary.delegation = None;
        primary.relation = Relation::Peer;
        primary.title = Some("x".repeat(80));
        let mut other = primary.clone();
        other.id = "10000000-0000-4000-8000-000000000001".parse().unwrap();
        other.project = Some("/other/.git".into());
        other.project_name = Some("Other".into());
        other.directory = Some("/other/.worktrees/fix".into());
        other.title = None;
        other.view_scope = Some(Placement::Worktree {
            repository: "/other/.git".into(),
            path: "/other/.worktrees/view".into(),
        });
        let rows = [live(primary), live(other)];
        let human = list_wide(rows.iter().map(Row::from), 0);
        let lines: Vec<&str> = human.lines().collect();
        assert_eq!(
            lines[1],
            format!(
                "00000000  claude    waiting  [Fixture]; \"{}…\"",
                "x".repeat(TITLE_WIDTH - 1)
            )
        );
        // With no one root to be relative to, directories are whole.
        assert_eq!(
            lines[2],
            "10000000  claude    waiting  [Other]; /other/.worktrees/fix; view /other/.worktrees/view"
        );
        assert_eq!(lines.len(), 3, "rows span projects, so none is named after");
    }

    #[test]
    fn listings_end_with_the_commands_that_follow_from_them() {
        let mut me = live(entry());
        me.session.relation = Relation::Myself;
        me.session.channel = Some("00000000-0000-4000-8000-0000000000c1".parse().unwrap());
        me.session.delegation = None;
        let mut peer = live(entry());
        peer.session.id = "10000000-0000-4000-8000-000000000001".parse().unwrap();
        peer.session.relation = Relation::Peer;
        let directory = Sessions {
            caller: Some(me),
            scope: Scope::Project("/fixture/.git".into()),
            sessions: vec![peer],
        };
        let listed = sessions_wide(&directory, &BTreeMap::new(), "cagents", 0);
        assert!(
            listed.ends_with(
                "\nhint: `cagents transcript SESSION` reads one; \
                 `cagents send SESSION MESSAGE` messages one; \
                 `cagents ls --all` lists every project"
            ),
            "{listed}"
        );

        let peers: Vec<&Member> = directory.sessions.iter().collect();
        let who = whoami_human(&directory, &peers, "cagents --device fw16", WIDE, 0);
        let rows: Vec<&str> = who.lines().skip(1).take(2).collect();
        assert!(rows[0].contains("; me"), "{who}");
        assert!(rows[1].starts_with("10000000"), "{who}");
        assert!(
            who.ends_with(
                "\nhint: `cagents --device fw16 transcript SESSION` reads one; \
                 `cagents --device fw16 send SESSION MESSAGE` messages one; \
                 `cagents --device fw16 ls --channel` lists your channel, including ended sessions"
            ),
            "{who}"
        );

        // A plain shell has no conversation to read or message.
        let mut shell = directory.sessions[0].clone();
        shell.session.provider = None;
        let shells = Sessions {
            sessions: vec![shell],
            caller: None,
            scope: Scope::All,
        };
        assert!(!sessions_wide(&shells, &BTreeMap::new(), "cagents", 0).contains("hint:"));

        let outside = Sessions {
            caller: None,
            scope: Scope::All,
            sessions: Vec::new(),
        };
        // With no one else listed, nothing follows but a wider listing.
        assert_eq!(
            whoami_human(&outside, &[], "cagents", WIDE, 0),
            "Not running inside a cagents session"
        );
        assert_eq!(
            sessions_wide(&outside, &BTreeMap::new(), "cagents", 0),
            "No live sessions"
        );
        let alone = Sessions {
            scope: Scope::Project("/fixture/.git".into()),
            ..outside
        };
        assert_eq!(
            sessions_wide(&alone, &BTreeMap::new(), "cagents", 0),
            "No live sessions\nhint: `cagents ls --all` lists every project"
        );
    }

    /// A plain shell, as the caller or the owner of an agent. Every field
    /// but its ID, relation and surface is cleared.
    fn shell(id: &str, relation: Relation) -> Entry {
        let id = id.parse().unwrap();
        Entry {
            id,
            provider: None,
            surface: Surface::Terminal,
            state: ActivityState::Unknown,
            relation,
            delegation: None,
            title: None,
            directory: None,
            worktree: None,
            project: None,
            project_name: None,
            view_scope: None,
            lineage: Lineage(id),
            ..entry()
        }
    }

    #[test]
    fn readable_sessions_empty_and_plain_shell_rows_are_explicit() {
        assert_eq!(list_wide(std::iter::empty(), 0), "No live sessions");
        // #5706: a terminal with no observed agent has no state, so a
        // listing of only the calling shell has no STATE column.
        let caller = live(shell(
            "00000000-0000-4000-8000-000000000001",
            Relation::Myself,
        ));
        assert_eq!(
            list_wide(std::iter::once(Row::from(&caller)), 0),
            "SESSION                               PROVIDER  CONTEXT\n\
             00000000-0000-4000-8000-000000000001  shell     me"
        );
    }

    /// The calling shell, the shell that owns an agent, and an agent of
    /// that shell whose provider has not said what it is doing.
    fn shell_and_agent() -> [Member; 3] {
        let caller = live(shell(
            "00000000-0000-4000-8000-000000000011",
            Relation::Myself,
        ));
        let parent = live(shell(
            "00000000-0000-4000-8000-000000000012",
            Relation::Parent,
        ));
        let agent = live(Entry {
            id: "7c0fba49-0000-4000-8000-000000000001".parse().unwrap(),
            state: ActivityState::Unknown,
            relation: Relation::Peer,
            delegation: None,
            title: None,
            view_scope: None,
            directory: None,
            project: None,
            project_name: None,
            ..entry()
        });
        [caller, parent, agent]
    }

    /// #5706: beside agents, a live shell's STATE is `-` rather than
    /// "unknown", which is kept for an agent whose provider has not said
    /// what it is doing. An exited shell still says so.
    #[test]
    fn a_shells_state_is_blank_beside_agents() {
        let [caller, mut parent, agent] = shell_and_agent();
        let rows =
            |parent: &Member| list_wide([&caller, parent, &agent].into_iter().map(Row::from), 0);
        assert_eq!(
            rows(&parent),
            "SESSION                               PROVIDER  STATE    CONTEXT\n\
             00000000-0000-4000-8000-000000000011  shell     -        me\n\
             00000000-0000-4000-8000-000000000012  shell     -        my parent\n\
             7c0fba49                              claude    unknown"
        );
        parent.exited = true;
        assert_eq!(
            rows(&parent).lines().nth(2).unwrap(),
            "00000000-0000-4000-8000-000000000012  shell     exited   my parent"
        );
    }

    /// #5706: `--json` leaves out a state a shell does not have, and
    /// `--fields` states it as null, as with any other field a row lacks.
    #[test]
    fn a_shells_json_row_has_no_state() {
        let [caller, mut parent, agent] = shell_and_agent();
        parent.exited = true;
        assert_eq!(
            session_row(&caller, None, Detail::Sparse, 0),
            json!({
                "id": "00000000-0000-4000-8000-000000000011",
                "relation": "me",
                "surface": "terminal",
            })
        );
        assert_eq!(
            listing_json(
                json!({}),
                [&caller, &parent, &agent],
                None,
                &["state".into()],
                0
            ),
            json!({"sessions": [
                {"state": null},
                {"state": "exited"},
                {"state": "unknown"},
            ]})
        );
    }

    /// The caller's row says `me` whether or not an agent was observed in
    /// it: a terminal with none may still run one.
    #[test]
    fn the_callers_row_is_me() {
        let [caller, ..] = shell_and_agent();
        let agent = live(Entry {
            relation: Relation::Myself,
            delegation: None,
            title: None,
            view_scope: None,
            directory: None,
            ..entry()
        });
        for me in [&caller, &agent] {
            assert_eq!(context(&Row::from(me), 8, false, None, 0), "me");
        }
    }

    /// Of a run that is not the caller's, only one that needs attention is
    /// worth a word; the caller's own agents say which run state is whose.
    #[test]
    fn rows_say_whose_agent_runs_need_attention() {
        let row = |relation, state| {
            let mut entry = entry();
            entry.relation = relation;
            entry.title = None;
            entry.view_scope = None;
            entry.directory = None;
            entry.delegation.as_mut().unwrap().owner = Owner::Session(entry.lineage);
            entry.delegation.as_mut().unwrap().run_state = Some(state);
            let member = live(entry);
            context(&Row::from(&member), 8, false, None, 0)
        };
        assert_eq!(row(Relation::Peer, State::Succeeded), "");
        assert_eq!(row(Relation::Peer, State::Failed), "agent run failed");
        assert_eq!(
            row(Relation::Parent, State::Waiting),
            "my parent, run waiting for input"
        );
        assert_eq!(row(Relation::Parent, State::Running), "my parent");
        assert_eq!(
            row(Relation::Child, State::Succeeded),
            "my agent 00000000, run succeeded"
        );
    }

    #[test]
    fn topology_and_rollup_human_format_nested_sessions_and_usage() {
        let mut lead = entry();
        lead.title = Some("Lead".into());
        lead.delegation = None;
        lead.state = ActivityState::Working;
        lead.project = Some(PathBuf::from("/repos/cagents"));
        lead.project_name = Some("cagents".into());
        lead.worktree = Some(PathBuf::from("/repos/cagents"));
        let mut lead_member = live(lead.clone());
        lead_member.context = Some(cagents::agent_execution::directory::ContextUsage {
            tokens: 40_000,
            budget: Some(200_000),
        });

        let mut worker = entry();
        worker.id = TerminalId::new();
        worker.title = Some("Worker".into());
        worker.state = ActivityState::Approval;
        worker.project = Some(PathBuf::from("/repos/cagents"));
        worker.project_name = Some("cagents".into());
        worker.worktree = Some(PathBuf::from("/repos/cagents/.worktrees/feat"));
        worker.delegation.as_mut().unwrap().owner = Owner::Session(lead.lineage);
        let mut worker_member = live(worker);
        worker_member.context = Some(cagents::agent_execution::directory::ContextUsage {
            tokens: 50_000,
            budget: Some(100_000),
        });

        let sessions = Sessions {
            caller: Some(lead_member),
            scope: Scope::All,
            sessions: vec![worker_member],
        };
        let tree = topology_human(&cagents::agent_execution::topology::build_topology(
            &sessions,
        ));
        assert!(
            tree.contains(
                "Sessions: 2 total (1 working, 1 waiting, 0 idle, 0 exited; 1 delegated)"
            )
        );
        assert!(tree.contains("Lead"));
        assert!(
            tree.contains("└─ ") && tree.contains("Worker") && tree.contains("ctx 50.0k (50%)")
        );

        let rollup = rollup_human(&cagents::agent_execution::topology::build_rollup(&sessions));
        assert!(rollup.contains("Total: 2 sessions"));
        assert!(rollup.contains("ctx 90.0k (max 50%)"));
        assert!(rollup.contains("cagents"));
        assert!(rollup.contains("feat"));
    }

    #[test]
    fn ls_grammar_accepts_provider_and_attention_filters_across_views() {
        use clap::Parser;
        let cli = cagents::control::grammar::Cli::try_parse_from([
            "cagents",
            "ls",
            "--provider",
            "claude",
            "--attention",
            "--tree",
        ])
        .expect("parse ls --provider claude --attention --tree");
        let cagents::control::grammar::TopCommand::Sessions(args) = cli.command else {
            panic!("expected Sessions command");
        };
        assert_eq!(args.provider, Some(cagents::agent::Provider::Claude));
        assert!(args.attention);
        assert!(args.tree);

        let cli = cagents::control::grammar::Cli::try_parse_from([
            "cagents",
            "ls",
            "--provider",
            "codex",
            "--rollup",
        ])
        .expect("parse ls --provider codex --rollup");
        let cagents::control::grammar::TopCommand::Sessions(args) = cli.command else {
            panic!("expected Sessions command");
        };
        assert_eq!(args.provider, Some(cagents::agent::Provider::Codex));
        assert!(!args.attention);
        assert!(args.rollup);
    }
}
