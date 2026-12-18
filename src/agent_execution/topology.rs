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

use crate::{agent::ActivityState, model::TerminalId};

use super::{
    Lineage,
    directory::{Member, Owner, Relation, Sessions},
};

/// One session in a parent → child orchestration tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TopologyNode {
    pub member: Member,
    pub children: Vec<TopologyNode>,
}

/// Parent → child session forest with summary activity counters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Topology {
    pub roots: Vec<TopologyNode>,
    pub total_sessions: usize,
    pub active_sessions: usize,
    pub waiting_sessions: usize,
    pub idle_sessions: usize,
    pub exited_sessions: usize,
    pub delegated_agents: usize,
}

/// Session activity and context-usage totals for one scope (overall, project,
/// or worktree).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScopeRollup {
    pub total_sessions: usize,
    pub active_sessions: usize,
    pub waiting_sessions: usize,
    pub idle_sessions: usize,
    pub exited_sessions: usize,
    pub delegated_agents: usize,
    pub total_context_tokens: u64,
    pub max_context_fraction: Option<f64>,
    pub providers: BTreeMap<String, usize>,
}

impl ScopeRollup {
    fn observe(&mut self, member: &Member) {
        self.total_sessions += 1;
        if member.session.delegation.is_some() {
            self.delegated_agents += 1;
        }
        if member.exited {
            self.exited_sessions += 1;
        } else if is_waiting(member) {
            self.waiting_sessions += 1;
        } else if member.session.state == ActivityState::Working {
            self.active_sessions += 1;
        } else {
            self.idle_sessions += 1;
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
        if let Some(provider) = member.session.provider {
            *self
                .providers
                .entry(provider.executable().to_owned())
                .or_default() += 1;
        }
    }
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

/// Complete session & context-usage rollup across all listed projects and
/// worktrees.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RollupReport {
    pub totals: ScopeRollup,
    pub projects: Vec<ProjectRollup>,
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
        TopologyNode {
            member: members[index].clone(),
            children,
        }
    }

    let mut totals = ScopeRollup::default();
    for member in &members {
        totals.observe(member);
    }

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
        exited_sessions: totals.exited_sessions,
        delegated_agents: totals.delegated_agents,
    }
}

/// Computes per-project and per-worktree session activity and context-usage
/// rollups from a directory listing.
pub fn build_rollup(sessions: &Sessions) -> RollupReport {
    let members = unique_members(sessions);
    let mut totals = ScopeRollup::default();

    struct ProjectBucket {
        project: Option<PathBuf>,
        project_name: String,
        rollup: ScopeRollup,
        worktrees: BTreeMap<PathBuf, ScopeRollup>,
    }

    let mut buckets: BTreeMap<Option<PathBuf>, ProjectBucket> = BTreeMap::new();
    for member in &members {
        totals.observe(member);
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
        bucket.rollup.observe(member);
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
                .observe(member);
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

    RollupReport { totals, projects }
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
    member.session.state.waits_on_user() || member.request.is_some()
}

fn member_rank(member: &Member) -> (u8, u8, &str, TerminalId) {
    let caller_tier = if member.session.relation == Relation::Myself {
        0
    } else {
        1
    };
    let activity_tier = if member.exited {
        3
    } else if is_waiting(member) {
        0
    } else if member.session.state == ActivityState::Working {
        1
    } else {
        2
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
}
