//! Multi-agent lineage topology and per-project / per-worktree session &
//! context-usage rollups derived from [`super::directory::Sessions`].
//!
//! Shared between CLI views (`cagents ls --tree`, `cagents ls --rollup`) and
//! desktop UI orchestration surfaces with no additional wire protocol surface.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

use crate::{
    agent::{ActivityState, Provider, standing::Standing},
    model::TerminalId,
};

use super::{
    Lineage,
    directory::{Member, Members, Owner, Relation, Sessions, Shown},
};

/// Filter predicate for narrowing session listings, lineage trees, and rollups.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionFilter {
    pub provider: Option<Provider>,
    pub attention: bool,
}

/// Whether `member` is a live session currently needing attention: rate-limited,
/// failed, waiting on user approval/question, or running a delegated agent that
/// is waiting, failed, or interrupted. Exited sessions need no attention.
pub fn member_needs_attention(member: &Member) -> bool {
    !member.exited
        && (member.shown() == Some(Shown::Limited)
            || failed(member)
            || member.waits_on_user()
            || member
                .session
                .delegation
                .as_ref()
                .is_some_and(|delegation| {
                    matches!(
                        delegation.run_state,
                        Some(
                            super::State::Waiting
                                | super::State::Failed
                                | super::State::Interrupted
                        )
                    )
                }))
}

/// Whether what went wrong with `member` still wants a look. What its
/// provider said of it stays after the user settled it or it went on.
fn failed(member: &Member) -> bool {
    match member.standing {
        Some(Standing::Failed(_)) => true,
        Some(Standing::Idle | Standing::Background) => false,
        _ => member.failure.is_some(),
    }
}

impl SessionFilter {
    pub fn is_active(&self) -> bool {
        self.provider.is_some() || self.attention
    }

    pub fn matches(&self, member: &Member) -> bool {
        if let Some(provider) = self.provider
            && member.session.provider != Some(provider)
        {
            return false;
        }
        if self.attention && !member_needs_attention(member) {
            return false;
        }
        true
    }

    pub fn filter_sessions(&self, mut directory: Sessions) -> Sessions {
        if !self.is_active() {
            return directory;
        }
        directory.caller = directory.caller.filter(|member| self.matches(member));
        directory.sessions.retain(|member| self.matches(member));
        directory
    }

    pub fn filter_members(&self, mut members: Members) -> Members {
        if !self.is_active() {
            return members;
        }
        members.caller = members.caller.filter(|member| self.matches(member));
        members.sessions.retain(|member| self.matches(member));
        members
    }
}

/// One session in a parent → child orchestration tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TopologyNode {
    /// What the listing says it is doing, which `member` reports less of.
    /// None for a live terminal with no agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    pub member: Member,
    pub children: Vec<TopologyNode>,
}

/// One pending approval or question surfaced across the orchestration fleet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApproval {
    pub session_id: TerminalId,
    pub title: Option<String>,
    pub provider: Option<String>,
    pub project_name: Option<String>,
    pub summary: String,
    /// Unix milliseconds when this pending request was first observed, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_at_ms: Option<u64>,
}

/// Parent → child session forest with summary activity counters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Topology {
    pub roots: Vec<TopologyNode>,
    pub total_sessions: usize,
    pub active_sessions: usize,
    pub waiting_sessions: usize,
    pub idle_sessions: usize,
    /// Those that wait for something they started, and do nothing themselves.
    #[serde(default)]
    pub background_sessions: usize,
    /// Those that finished and left something running.
    #[serde(default)]
    pub left_running_sessions: usize,
    /// Those that do nothing until a turn they scheduled is due.
    #[serde(default)]
    pub scheduled_sessions: usize,
    #[serde(default)]
    pub starting_sessions: usize,
    #[serde(default)]
    pub stopping_sessions: usize,
    #[serde(default)]
    pub failed_sessions: usize,
    /// Agents nobody can say anything of for now.
    #[serde(default)]
    pub unknown_sessions: usize,
    /// Live terminals with no agent, which do nothing a listing could name.
    #[serde(default)]
    pub shell_sessions: usize,
    pub exited_sessions: usize,
    pub delegated_agents: usize,
    #[serde(default)]
    pub pending_requests: usize,
    #[serde(default)]
    pub rate_limited_sessions: usize,
    #[serde(default)]
    pub approvals: Vec<PendingApproval>,
}

/// Session activity and context-usage totals for one scope (overall, project,
/// worktree, or channel).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScopeRollup {
    pub total_sessions: usize,
    pub active_sessions: usize,
    pub waiting_sessions: usize,
    pub idle_sessions: usize,
    /// See [`Topology::background_sessions`].
    #[serde(default)]
    pub background_sessions: usize,
    #[serde(default)]
    pub left_running_sessions: usize,
    #[serde(default)]
    pub scheduled_sessions: usize,
    #[serde(default)]
    pub starting_sessions: usize,
    #[serde(default)]
    pub stopping_sessions: usize,
    #[serde(default)]
    pub failed_sessions: usize,
    /// See [`Topology::unknown_sessions`].
    #[serde(default)]
    pub unknown_sessions: usize,
    /// See [`Topology::shell_sessions`].
    #[serde(default)]
    pub shell_sessions: usize,
    pub exited_sessions: usize,
    pub delegated_agents: usize,
    #[serde(default)]
    pub pending_requests: usize,
    #[serde(default)]
    pub rate_limited_sessions: usize,
    pub total_context_tokens: u64,
    pub max_context_fraction: Option<f64>,
    #[serde(default)]
    pub cold_cache_sessions: usize,
    #[serde(default)]
    pub cold_cache_tokens: u64,
    pub providers: BTreeMap<String, usize>,
    #[serde(default)]
    pub accounts: BTreeMap<String, usize>,
}

impl ScopeRollup {
    fn observe(&mut self, member: &Member) {
        self.observe_at(member, None);
    }

    fn observe_at(&mut self, member: &Member, now_ms: Option<u64>) {
        self.total_sessions += 1;
        if member.session.delegation.is_some() {
            self.delegated_agents += 1;
        }
        if !member.exited && member.request.is_some() {
            self.pending_requests += 1;
        }
        let shown = member.shown();
        // As the listing names each, except that one waiting on the user is
        // counted so even while a limit stops it.
        if is_waiting(member) && !member.exited {
            self.waiting_sessions += 1;
        } else {
            match shown {
                Some(Shown::Exited) => self.exited_sessions += 1,
                Some(Shown::Limited) => self.rate_limited_sessions += 1,
                Some(Shown::Failed(_)) => self.failed_sessions += 1,
                Some(Shown::Starting) => self.starting_sessions += 1,
                Some(Shown::Stopping) => self.stopping_sessions += 1,
                Some(Shown::Reported(activity)) => match activity {
                    ActivityState::Working => self.active_sessions += 1,
                    ActivityState::Background => self.background_sessions += 1,
                    ActivityState::LeftRunning => self.left_running_sessions += 1,
                    ActivityState::Scheduled => self.scheduled_sessions += 1,
                    ActivityState::Idle => self.idle_sessions += 1,
                    ActivityState::Unknown => self.unknown_sessions += 1,
                    ActivityState::Waiting
                    | ActivityState::Approval
                    | ActivityState::Question
                    | ActivityState::Plan => self.waiting_sessions += 1,
                },
                None => self.shell_sessions += 1,
            }
        }
        if let Some(context) = &member.context {
            self.total_context_tokens = self.total_context_tokens.saturating_add(context.tokens);
            if let Some(fraction) = context.used_fraction() {
                self.max_context_fraction = Some(match self.max_context_fraction {
                    Some(previous) => previous.max(fraction),
                    None => fraction,
                });
            }
        }
        if let Some(now) = now_ms
            && let Some(cold_tokens) = member.cold_context(now)
        {
            self.cold_cache_sessions += 1;
            self.cold_cache_tokens = self.cold_cache_tokens.saturating_add(cold_tokens);
        }
        if let Some(provider) = member.session.provider {
            *self
                .providers
                .entry(provider.executable().to_owned())
                .or_default() += 1;
        }
        if let Some(account) = &member.account {
            let label = account
                .label
                .as_deref()
                .filter(|label| !label.trim().is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| account.id.to_string());
            *self.accounts.entry(label).or_default() += 1;
        }
    }
}

/// Activity and context-usage rollup for one daemon-owned channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelRollup {
    pub channel: crate::model::ChannelId,
    pub repository: Option<PathBuf>,
    pub rollup: ScopeRollup,
}

/// Activity and context-usage rollup for one worktree or directory within a
/// project.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorktreeRollup {
    pub path: PathBuf,
    pub rollup: ScopeRollup,
}

/// Activity and context-usage rollup for one project, broken down by worktree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectRollup {
    pub project: Option<PathBuf>,
    pub project_name: String,
    pub rollup: ScopeRollup,
    pub worktrees: Vec<WorktreeRollup>,
}

/// Complete session & context-usage rollup across all listed projects,
/// worktrees, and channels.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RollupReport {
    pub totals: ScopeRollup,
    pub projects: Vec<ProjectRollup>,
    #[serde(default)]
    pub channels: Vec<ChannelRollup>,
}

/// Builds a cycle-safe, deterministically ordered parent → child forest from a
/// directory listing.
pub fn build_topology(sessions: &Sessions) -> Topology {
    let members = unique_members(sessions);

    // Map each lineage to its representative parent node index, preferring a
    // live session over an exited one when both share a lineage.
    let mut lineage_owner: HashMap<Lineage, usize> = HashMap::new();
    for (index, member) in members.iter().enumerate() {
        lineage_owner
            .entry(member.session.lineage)
            .and_modify(|existing| {
                if members[*existing].exited && !member.exited {
                    *existing = index;
                }
            })
            .or_insert(index);
    }

    // Resolve each node's parent index (when its delegating parent lineage is
    // present in the listing and is not itself).
    let mut parent_of: Vec<Option<usize>> = vec![None; members.len()];
    for (index, member) in members.iter().enumerate() {
        if let Some(delegation) = &member.session.delegation
            && let Owner::Session(parent_lineage) = delegation.owner
            && let Some(&parent_index) = lineage_owner.get(&parent_lineage)
            && parent_index != index
        {
            parent_of[index] = Some(parent_index);
        }
    }

    // Break any cycle by detaching the back-edge node to a root.
    for start in 0..members.len() {
        let mut seen = HashSet::new();
        let mut cursor = Some(start);
        while let Some(node) = cursor {
            if !seen.insert(node) {
                parent_of[start] = None;
                break;
            }
            cursor = parent_of[node];
        }
    }

    let mut children_by_parent: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut root_indices = Vec::new();
    for (index, parent) in parent_of.iter().enumerate() {
        match parent {
            Some(parent) => children_by_parent.entry(*parent).or_default().push(index),
            None => root_indices.push(index),
        }
    }

    let sort_indices = |indices: &mut Vec<usize>| {
        indices.sort_by(|&a, &b| member_rank(&members[a]).cmp(&member_rank(&members[b])));
    };
    sort_indices(&mut root_indices);
    for children in children_by_parent.values_mut() {
        sort_indices(children);
    }

    fn build_node(
        index: usize,
        members: &[Member],
        children_by_parent: &HashMap<usize, Vec<usize>>,
    ) -> TopologyNode {
        let children = children_by_parent
            .get(&index)
            .map(|indices| {
                indices
                    .iter()
                    .map(|&child| build_node(child, members, children_by_parent))
                    .collect()
            })
            .unwrap_or_default();
        let member = &members[index];
        TopologyNode {
            state: member.state_label().map(|state| state.replace(' ', "_")),
            member: member.clone(),
            children,
        }
    }

    let mut totals = ScopeRollup::default();
    let mut approvals = Vec::new();
    for member in &members {
        totals.observe(member);
        if !member.exited
            && let Some(request) = &member.request
        {
            approvals.push(PendingApproval {
                session_id: member.session.id,
                title: member.session.title.clone(),
                provider: member
                    .session
                    .provider
                    .map(|provider| provider.executable().to_owned()),
                project_name: member.session.project_name.clone(),
                summary: request.summary.clone(),
                asked_at_ms: request.asked_at_ms,
            });
        }
    }
    approvals.sort_by(|a, b| a.session_id.cmp(&b.session_id));

    let roots = root_indices
        .into_iter()
        .map(|root| build_node(root, &members, &children_by_parent))
        .collect();

    Topology {
        roots,
        total_sessions: totals.total_sessions,
        active_sessions: totals.active_sessions,
        waiting_sessions: totals.waiting_sessions,
        idle_sessions: totals.idle_sessions,
        background_sessions: totals.background_sessions,
        left_running_sessions: totals.left_running_sessions,
        scheduled_sessions: totals.scheduled_sessions,
        starting_sessions: totals.starting_sessions,
        stopping_sessions: totals.stopping_sessions,
        failed_sessions: totals.failed_sessions,
        unknown_sessions: totals.unknown_sessions,
        shell_sessions: totals.shell_sessions,
        exited_sessions: totals.exited_sessions,
        delegated_agents: totals.delegated_agents,
        pending_requests: totals.pending_requests,
        rate_limited_sessions: totals.rate_limited_sessions,
        approvals,
    }
}

/// Computes per-project and per-worktree session activity and context-usage
/// rollups from a directory listing without evaluating time-dependent prompt
/// cache expiry.
pub fn build_rollup(sessions: &Sessions) -> RollupReport {
    build_rollup_inner(sessions, None)
}

/// Computes per-project, per-worktree, and per-channel rollups at `now_ms`
/// (Unix milliseconds), including cold prompt-cache counts and tokens.
pub fn build_rollup_at(sessions: &Sessions, now_ms: u64) -> RollupReport {
    build_rollup_inner(sessions, Some(now_ms))
}

fn build_rollup_inner(sessions: &Sessions, now_ms: Option<u64>) -> RollupReport {
    let members = unique_members(sessions);
    let mut totals = ScopeRollup::default();

    struct ProjectBucket {
        project: Option<PathBuf>,
        project_name: String,
        rollup: ScopeRollup,
        worktrees: BTreeMap<PathBuf, ScopeRollup>,
    }

    let mut buckets: BTreeMap<Option<PathBuf>, ProjectBucket> = BTreeMap::new();
    let mut channel_buckets: BTreeMap<crate::model::ChannelId, (Option<PathBuf>, ScopeRollup)> =
        BTreeMap::new();
    for member in &members {
        totals.observe_at(member, now_ms);
        if let Some(channel) = member.session.channel {
            let entry = channel_buckets.entry(channel).or_insert_with(|| {
                (
                    member.session.channel_repository.clone(),
                    ScopeRollup::default(),
                )
            });
            if entry.0.is_none() {
                entry.0 = member.session.channel_repository.clone();
            }
            entry.1.observe_at(member, now_ms);
        }
        let project_key = member
            .session
            .project
            .clone()
            .or_else(|| member.session.channel_repository.clone());
        let bucket = buckets.entry(project_key.clone()).or_insert_with(|| {
            let project_name = member
                .session
                .project_name
                .clone()
                .or_else(|| {
                    project_key
                        .as_deref()
                        .and_then(|path| path.file_name())
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .unwrap_or_else(|| "Unscoped".to_owned());
            ProjectBucket {
                project: project_key,
                project_name,
                rollup: ScopeRollup::default(),
                worktrees: BTreeMap::new(),
            }
        });
        bucket.rollup.observe_at(member, now_ms);
        if let Some(worktree) = member
            .session
            .worktree
            .clone()
            .or_else(|| member.session.directory.clone())
        {
            bucket
                .worktrees
                .entry(worktree)
                .or_default()
                .observe_at(member, now_ms);
        }
    }

    let mut projects: Vec<ProjectRollup> = buckets
        .into_values()
        .map(|bucket| {
            let mut worktrees: Vec<WorktreeRollup> = bucket
                .worktrees
                .into_iter()
                .map(|(path, rollup)| WorktreeRollup { path, rollup })
                .collect();
            worktrees.sort_by(|a, b| {
                let a_busy = a.rollup.waiting_sessions + a.rollup.active_sessions;
                let b_busy = b.rollup.waiting_sessions + b.rollup.active_sessions;
                b_busy
                    .cmp(&a_busy)
                    .then_with(|| b.rollup.total_sessions.cmp(&a.rollup.total_sessions))
                    .then_with(|| a.path.cmp(&b.path))
            });
            ProjectRollup {
                project: bucket.project,
                project_name: bucket.project_name,
                rollup: bucket.rollup,
                worktrees,
            }
        })
        .collect();

    projects.sort_by(|a, b| {
        let a_busy = a.rollup.waiting_sessions + a.rollup.active_sessions;
        let b_busy = b.rollup.waiting_sessions + b.rollup.active_sessions;
        b_busy
            .cmp(&a_busy)
            .then_with(|| b.rollup.total_sessions.cmp(&a.rollup.total_sessions))
            .then_with(|| a.project_name.cmp(&b.project_name))
    });

    let mut channels: Vec<ChannelRollup> = channel_buckets
        .into_iter()
        .map(|(channel, (repository, rollup))| ChannelRollup {
            channel,
            repository,
            rollup,
        })
        .collect();
    channels.sort_by(|a, b| {
        let a_busy = a.rollup.waiting_sessions + a.rollup.active_sessions;
        let b_busy = b.rollup.waiting_sessions + b.rollup.active_sessions;
        b_busy
            .cmp(&a_busy)
            .then_with(|| b.rollup.total_sessions.cmp(&a.rollup.total_sessions))
            .then_with(|| a.channel.cmp(&b.channel))
    });

    RollupReport {
        totals,
        projects,
        channels,
    }
}

fn unique_members(sessions: &Sessions) -> Vec<Member> {
    let mut seen: HashSet<TerminalId> = HashSet::new();
    sessions
        .caller
        .iter()
        .chain(&sessions.sessions)
        .filter(|member| seen.insert(member.session.id))
        .cloned()
        .collect()
}

fn is_waiting(member: &Member) -> bool {
    member.waits_on_user() || member.request.is_some()
}

fn member_rank(member: &Member) -> (u8, u8, &str, TerminalId) {
    let caller_tier = if member.session.relation == Relation::Myself {
        0
    } else {
        1
    };
    let activity_tier = match member.shown() {
        // However it ended.
        _ if member.exited => 5,
        _ if is_waiting(member) => 0,
        Some(Shown::Limited | Shown::Failed(_)) => 1,
        _ if member_needs_attention(member) => 1,
        Some(Shown::Starting | Shown::Stopping | Shown::Reported(ActivityState::Working)) => 2,
        Some(Shown::Reported(activity))
            if activity.runs_in_background() || activity == ActivityState::Scheduled =>
        {
            3
        }
        _ => 4,
    };
    let title = member.session.title.as_deref().unwrap_or("");
    (caller_tier, activity_tier, title, member.session.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::Provider,
        agent_execution::{
            State,
            directory::{ContextUsage, Delegation, Entry, Scope, Surface},
        },
        model::AgentId,
    };

    fn member(
        title: &str,
        provider: Provider,
        state: ActivityState,
        lineage: Lineage,
        parent: Option<Lineage>,
        project: Option<&str>,
        worktree: Option<&str>,
        tokens: Option<(u64, Option<u64>)>,
    ) -> Member {
        Member {
            session: Entry {
                id: TerminalId::new(),
                surface: Surface::Chat,
                provider: Some(provider),
                title: Some(title.into()),
                channel: None,
                view_scope: None,
                channel_repository: None,
                lineage_channel: None,
                state,
                directory: worktree.map(PathBuf::from),
                worktree: worktree.map(PathBuf::from),
                project: project.map(PathBuf::from),
                project_name: project.map(|p| {
                    PathBuf::from(p)
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                }),
                delegation: parent.map(|parent| Delegation {
                    agent: AgentId::new(),
                    owner: Owner::Session(parent),
                    run: None,
                    run_state: Some(State::Running),
                }),
                relation: Relation::Peer,
                lineage,
            },
            exited: false,
            failure: None,
            active_at: None,
            limit: None,
            account: None,
            cache: None,
            context: tokens.map(|(tokens, budget)| ContextUsage { tokens, budget }),
            request: None,
            background: None,
            standing: None,
        }
    }

    #[test]
    fn builds_nested_parent_child_grandchild_forest_and_handles_orphans() {
        let root_lineage = Lineage(TerminalId::new());
        let child_lineage = Lineage(TerminalId::new());
        let grandchild_lineage = Lineage(TerminalId::new());
        let missing_parent = Lineage(TerminalId::new());
        let orphan_lineage = Lineage(TerminalId::new());

        let root = member(
            "lead",
            Provider::Claude,
            ActivityState::Working,
            root_lineage,
            None,
            Some("/repos/cagents"),
            Some("/repos/cagents"),
            Some((40_000, Some(200_000))),
        );
        let child = member(
            "worker",
            Provider::Codex,
            ActivityState::Approval,
            child_lineage,
            Some(root_lineage),
            Some("/repos/cagents"),
            Some("/repos/cagents/.worktrees/a"),
            Some((25_000, Some(100_000))),
        );
        let grandchild = member(
            "reviewer",
            Provider::Claude,
            ActivityState::Idle,
            grandchild_lineage,
            Some(child_lineage),
            Some("/repos/cagents"),
            Some("/repos/cagents/.worktrees/a"),
            Some((10_000, Some(200_000))),
        );
        let orphan = member(
            "orphan",
            Provider::Codex,
            ActivityState::Idle,
            orphan_lineage,
            Some(missing_parent),
            Some("/repos/other"),
            Some("/repos/other"),
            None,
        );

        let sessions = Sessions {
            caller: Some(root),
            scope: Scope::All,
            sessions: vec![grandchild, orphan, child],
        };
        let topology = build_topology(&sessions);
        assert_eq!(topology.total_sessions, 4);
        assert_eq!(topology.active_sessions, 1);
        assert_eq!(topology.waiting_sessions, 1);
        assert_eq!(topology.idle_sessions, 2);
        assert_eq!(topology.delegated_agents, 3);
        assert_eq!(topology.roots.len(), 2);
        assert_eq!(
            topology.roots[0].member.session.title.as_deref(),
            Some("lead")
        );
        assert_eq!(topology.roots[0].children.len(), 1);
        assert_eq!(
            topology.roots[0].children[0]
                .member
                .session
                .title
                .as_deref(),
            Some("worker")
        );
        assert_eq!(topology.roots[0].children[0].children.len(), 1);
        assert_eq!(
            topology.roots[0].children[0].children[0]
                .member
                .session
                .title
                .as_deref(),
            Some("reviewer")
        );
        assert_eq!(
            topology.roots[1].member.session.title.as_deref(),
            Some("orphan")
        );
    }

    #[test]
    fn rolls_up_activity_and_context_usage_by_project_and_worktree() {
        let a = member(
            "a",
            Provider::Claude,
            ActivityState::Working,
            Lineage(TerminalId::new()),
            None,
            Some("/repos/alpha"),
            Some("/repos/alpha"),
            Some((50_000, Some(200_000))),
        );
        let b = member(
            "b",
            Provider::Codex,
            ActivityState::Approval,
            Lineage(TerminalId::new()),
            Some(a.session.lineage),
            Some("/repos/alpha"),
            Some("/repos/alpha/.worktrees/feat"),
            Some((75_000, Some(100_000))),
        );
        let mut c = member(
            "c",
            Provider::Claude,
            ActivityState::Idle,
            Lineage(TerminalId::new()),
            None,
            Some("/repos/beta"),
            Some("/repos/beta"),
            Some((10_000, Some(100_000))),
        );
        c.exited = true;

        let sessions = Sessions {
            caller: None,
            scope: Scope::All,
            sessions: vec![a, b, c],
        };
        let report = build_rollup(&sessions);
        assert_eq!(report.totals.total_sessions, 3);
        assert_eq!(report.totals.active_sessions, 1);
        assert_eq!(report.totals.waiting_sessions, 1);
        assert_eq!(report.totals.exited_sessions, 1);
        assert_eq!(report.totals.delegated_agents, 1);
        assert_eq!(report.totals.total_context_tokens, 135_000);
        assert_eq!(report.totals.max_context_fraction, Some(0.75));
        assert_eq!(report.projects.len(), 2);
        assert_eq!(report.projects[0].project_name, "alpha");
        assert_eq!(report.projects[0].rollup.total_context_tokens, 125_000);
        assert_eq!(report.projects[0].worktrees.len(), 2);
        assert_eq!(report.projects[1].project_name, "beta");
        assert_eq!(report.projects[1].rollup.exited_sessions, 1);
    }

    /// An agent that has something running or a turn scheduled is not counted
    /// idle, and those with a schedule are told apart.
    #[test]
    fn counts_background_and_scheduled_agents_apart_from_idle_ones() {
        let sessions = [
            ActivityState::Idle,
            ActivityState::Background,
            ActivityState::LeftRunning,
            ActivityState::Scheduled,
        ]
        .map(|state| {
            let lineage = Lineage(TerminalId::new());
            member(
                "a",
                Provider::Claude,
                state,
                lineage,
                None,
                None,
                None,
                None,
            )
        });
        let totals = build_rollup(&Sessions {
            caller: None,
            scope: Scope::All,
            sessions: sessions.into(),
        })
        .totals;
        assert_eq!(
            (
                totals.active_sessions,
                totals.background_sessions,
                totals.left_running_sessions,
                totals.scheduled_sessions,
                totals.idle_sessions
            ),
            (0, 1, 1, 1, 1)
        );
    }

    /// Only an agent that says it is idle counts as idle.
    #[test]
    fn counts_each_session_as_the_listing_names_it() {
        use crate::agent::standing::{Failure, Standing};
        let agent = |state, standing| Member {
            standing,
            ..member(
                "agent",
                Provider::Claude,
                state,
                Lineage(TerminalId::new()),
                None,
                None,
                None,
                None,
            )
        };
        let mut limited = agent(ActivityState::Idle, None);
        limited.limit = Some(crate::agent_execution::directory::UsageLimit {
            summary: "Claude limit reached".into(),
            reset: None,
            resets_at: None,
        });
        let mut shell = agent(ActivityState::Unknown, None);
        shell.session.provider = None;
        let settled = Member {
            failure: Some("The provider refused the request".into()),
            ..agent(ActivityState::Idle, Some(Standing::Idle))
        };
        assert!(!member_needs_attention(&settled));
        let went_on = Member {
            failure: Some("The provider refused the request".into()),
            ..agent(ActivityState::Background, Some(Standing::Background))
        };
        assert!(!member_needs_attention(&went_on));
        // The limit can be known before the listing has its words for it.
        let refused = agent(ActivityState::Idle, Some(Standing::Limited));
        assert!(member_needs_attention(&refused));
        assert!(
            member_rank(&refused).1 < member_rank(&agent(ActivityState::Working, None)).1,
            "one held up comes before those at work"
        );
        let crashed = agent(
            ActivityState::Unknown,
            Some(Standing::Failed(Failure::Crashed)),
        );
        assert!(member_needs_attention(&crashed));
        let listed = Sessions {
            caller: None,
            scope: Scope::All,
            sessions: vec![
                limited.clone(),
                shell,
                settled,
                crashed,
                agent(ActivityState::Idle, Some(Standing::Starting)),
                agent(ActivityState::Working, Some(Standing::Stopping)),
                agent(ActivityState::Unknown, None),
            ],
        };
        // Each is counted once: one that asks something waits on the user first.
        let mut asks = limited.clone();
        asks.session.state = ActivityState::Approval;
        let asking = Sessions {
            caller: None,
            scope: Scope::All,
            sessions: vec![asks],
        };
        let totals = build_rollup(&asking).totals;
        assert_eq!(
            (totals.waiting_sessions, totals.rate_limited_sessions),
            (1, 0)
        );
        // So is one whose provider knows nothing of what it asked to save,
        // until its session ends.
        for state in [ActivityState::Idle, ActivityState::Working] {
            let mut saved = agent(state, Some(Standing::Approval));
            assert!(member_needs_attention(&saved));
            let mut totals = ScopeRollup::default();
            totals.observe(&saved);
            assert_eq!(
                (
                    totals.waiting_sessions,
                    totals.idle_sessions + totals.active_sessions
                ),
                (1, 0)
            );
            saved.exited = true;
            assert!(!member_needs_attention(&saved));
        }

        let totals = build_rollup(&listed).totals;
        assert_eq!(
            (
                totals.rate_limited_sessions,
                totals.shell_sessions,
                totals.failed_sessions,
                totals.starting_sessions,
                totals.stopping_sessions,
                totals.unknown_sessions,
                totals.idle_sessions,
                totals.active_sessions,
            ),
            (1, 1, 1, 1, 1, 1, 1, 0)
        );
        let mut states: Vec<_> = build_topology(&listed)
            .roots
            .into_iter()
            .map(|node| node.state.unwrap_or_default())
            .collect();
        states.sort_unstable();
        assert_eq!(
            states,
            [
                "", "crashed", "idle", "limited", "starting", "stopping", "unknown"
            ]
        );
    }

    #[test]
    fn rolls_up_channels_pending_approvals_rate_limits_and_accounts() {
        let channel = crate::model::ChannelId::new();
        let mut a = member(
            "lead",
            Provider::Claude,
            ActivityState::Approval,
            Lineage(TerminalId::new()),
            None,
            Some("/repos/alpha"),
            Some("/repos/alpha"),
            Some((40_000, Some(200_000))),
        );
        a.session.channel = Some(channel);
        a.session.channel_repository = Some(PathBuf::from("/repos/alpha"));
        a.request = Some(crate::chat::RequestSummary {
            kind: crate::chat::RequestKind::Approval,
            summary: "Run cargo test".into(),
            id: "req-1".into(),
            token: "tok-1".into(),
            quick: Vec::new(),
            asked_at_ms: Some(1_700_000_000_000),
        });
        a.account = Some(crate::agent_execution::directory::SessionAccount {
            id: "claude/system".parse().unwrap(),
            label: Some("work@example.com".into()),
            status: None,
            remaining: Vec::new(),
            stale: false,
            observed_at: None,
            ordinary_usage_allowed: None,
        });

        let mut b = member(
            "worker",
            Provider::Codex,
            ActivityState::Idle,
            Lineage(TerminalId::new()),
            Some(a.session.lineage),
            Some("/repos/alpha"),
            Some("/repos/alpha/.worktrees/w1"),
            None,
        );
        b.session.channel = Some(channel);
        b.limit = Some(crate::agent_execution::directory::UsageLimit {
            summary: "Codex limit reached".into(),
            reset: None,
            resets_at: None,
        });

        let sessions = Sessions {
            caller: None,
            scope: Scope::All,
            sessions: vec![a.clone(), b],
        };

        let topology = build_topology(&sessions);
        assert_eq!(topology.pending_requests, 1);
        assert_eq!(topology.rate_limited_sessions, 1);
        assert_eq!(topology.approvals.len(), 1);
        assert_eq!(topology.approvals[0].session_id, a.session.id);
        assert_eq!(topology.approvals[0].summary, "Run cargo test");
        assert_eq!(topology.approvals[0].asked_at_ms, Some(1_700_000_000_000));

        let report = build_rollup(&sessions);
        assert_eq!(report.totals.pending_requests, 1);
        assert_eq!(report.totals.rate_limited_sessions, 1);
        assert_eq!(report.totals.accounts.get("work@example.com"), Some(&1));
        assert_eq!(report.channels.len(), 1);
        assert_eq!(report.channels[0].channel, channel);
        assert_eq!(report.channels[0].rollup.total_sessions, 2);
        assert_eq!(report.channels[0].rollup.pending_requests, 1);
        assert_eq!(report.channels[0].rollup.rate_limited_sessions, 1);
    }

    #[test]
    fn session_filter_narrows_by_provider_and_attention_state() {
        let working_claude = member(
            "working-claude",
            Provider::Claude,
            ActivityState::Working,
            Lineage(TerminalId::new()),
            None,
            Some("/repos/cagents"),
            Some("/repos/cagents"),
            None,
        );
        let waiting_claude = member(
            "waiting-claude",
            Provider::Claude,
            ActivityState::Approval,
            Lineage(TerminalId::new()),
            None,
            Some("/repos/cagents"),
            Some("/repos/cagents"),
            None,
        );
        let mut exited_waiting_claude = member(
            "exited-claude",
            Provider::Claude,
            ActivityState::Approval,
            Lineage(TerminalId::new()),
            None,
            Some("/repos/cagents"),
            Some("/repos/cagents"),
            None,
        );
        exited_waiting_claude.exited = true;

        let mut limited_codex = member(
            "limited-codex",
            Provider::Codex,
            ActivityState::Idle,
            Lineage(TerminalId::new()),
            None,
            Some("/repos/cagents"),
            Some("/repos/cagents"),
            None,
        );
        limited_codex.limit = Some(crate::agent_execution::directory::UsageLimit {
            summary: "5h window reached".into(),
            reset: None,
            resets_at: None,
        });

        let directory = Sessions {
            caller: Some(working_claude),
            scope: Scope::All,
            sessions: vec![waiting_claude, exited_waiting_claude, limited_codex],
        };

        let attention = SessionFilter {
            provider: None,
            attention: true,
        }
        .filter_sessions(directory.clone());
        assert!(attention.caller.is_none());
        let titles: Vec<_> = attention
            .sessions
            .iter()
            .filter_map(|m| m.session.title.as_deref())
            .collect();
        assert_eq!(titles, vec!["waiting-claude", "limited-codex"]);

        let claude_attention = SessionFilter {
            provider: Some(Provider::Claude),
            attention: true,
        }
        .filter_sessions(directory.clone());
        let titles: Vec<_> = claude_attention
            .sessions
            .iter()
            .filter_map(|m| m.session.title.as_deref())
            .collect();
        assert_eq!(titles, vec!["waiting-claude"]);

        let codex_only = SessionFilter {
            provider: Some(Provider::Codex),
            attention: false,
        }
        .filter_sessions(directory);
        let titles: Vec<_> = codex_only
            .sessions
            .iter()
            .filter_map(|m| m.session.title.as_deref())
            .collect();
        assert_eq!(titles, vec!["limited-codex"]);
    }

    #[test]
    fn build_rollup_at_aggregates_cold_prompt_caches_per_scope() {
        const HOUR_MS: u64 = 3_600_000;
        let now = 20 * HOUR_MS;
        let mut cold_idle = member(
            "cold-idle",
            Provider::Claude,
            ActivityState::Idle,
            Lineage(TerminalId::new()),
            None,
            Some("/repos/cagents"),
            Some("/repos/cagents/wt-a"),
            Some((150_000, None)),
        );
        cold_idle.cache = Some(crate::agent_execution::directory::PromptCache {
            requested_at: now - 2 * HOUR_MS,
            ttl_ms: HOUR_MS,
            basis: crate::agent_execution::directory::TtlBasis::Assumed,
            context_tokens: 150_000,
        });

        let mut warm_idle = member(
            "warm-idle",
            Provider::Codex,
            ActivityState::Idle,
            Lineage(TerminalId::new()),
            None,
            Some("/repos/cagents"),
            Some("/repos/cagents/wt-b"),
            Some((120_000, None)),
        );
        warm_idle.cache = Some(crate::agent_execution::directory::PromptCache {
            requested_at: now - 1_000,
            ttl_ms: HOUR_MS,
            basis: crate::agent_execution::directory::TtlBasis::Assumed,
            context_tokens: 120_000,
        });

        let mut exited_cold = member(
            "exited-cold",
            Provider::Claude,
            ActivityState::Idle,
            Lineage(TerminalId::new()),
            None,
            Some("/repos/cagents"),
            Some("/repos/cagents/wt-a"),
            Some((200_000, None)),
        );
        exited_cold.exited = true;
        exited_cold.cache = Some(crate::agent_execution::directory::PromptCache {
            requested_at: now - 2 * HOUR_MS,
            ttl_ms: HOUR_MS,
            basis: crate::agent_execution::directory::TtlBasis::Assumed,
            context_tokens: 200_000,
        });

        let directory = Sessions {
            caller: None,
            scope: Scope::All,
            sessions: vec![cold_idle, warm_idle, exited_cold],
        };

        let timeless = build_rollup(&directory);
        assert_eq!(timeless.totals.cold_cache_sessions, 0);
        assert_eq!(timeless.totals.cold_cache_tokens, 0);

        let report = build_rollup_at(&directory, now);
        assert_eq!(report.totals.cold_cache_sessions, 1);
        assert_eq!(report.totals.cold_cache_tokens, 150_000);
        assert_eq!(report.projects.len(), 1);
        assert_eq!(report.projects[0].rollup.cold_cache_sessions, 1);
        assert_eq!(report.projects[0].rollup.cold_cache_tokens, 150_000);
        let wt_a = report.projects[0]
            .worktrees
            .iter()
            .find(|wt| wt.path == std::path::Path::new("/repos/cagents/wt-a"))
            .expect("wt-a rollup");
        assert_eq!(wt_a.rollup.cold_cache_sessions, 1);
        assert_eq!(wt_a.rollup.cold_cache_tokens, 150_000);
    }

    #[test]
    fn interrupted_delegated_agent_needs_attention_until_exited() {
        let parent = Lineage(TerminalId::new());
        let with_state = |title: &str, run_state: State| {
            let mut m = member(
                title,
                Provider::Claude,
                ActivityState::Idle,
                Lineage(TerminalId::new()),
                Some(parent),
                Some("/repos/cagents"),
                Some("/repos/cagents"),
                None,
            );
            m.session.delegation.as_mut().unwrap().run_state = Some(run_state);
            m
        };

        let mut interrupted = with_state("interrupted-worker", State::Interrupted);
        assert!(member_needs_attention(&interrupted));
        assert!(
            SessionFilter {
                provider: None,
                attention: true,
            }
            .matches(&interrupted)
        );
        let working = member(
            "working-worker",
            Provider::Claude,
            ActivityState::Working,
            Lineage(TerminalId::new()),
            Some(parent),
            Some("/repos/cagents"),
            Some("/repos/cagents"),
            None,
        );
        assert!(
            member_rank(&interrupted).1 < member_rank(&working).1,
            "an interrupted delegated agent ranks ahead of working ones"
        );

        for settled in [
            State::Accepted,
            State::Running,
            State::Succeeded,
            State::Cancelled,
        ] {
            assert!(
                !member_needs_attention(&with_state("other", settled)),
                "{settled:?} should not mark an idle agent as needing attention"
            );
        }

        interrupted.exited = true;
        assert!(!member_needs_attention(&interrupted));
        assert!(
            !SessionFilter {
                provider: None,
                attention: true,
            }
            .matches(&interrupted)
        );
    }
}
