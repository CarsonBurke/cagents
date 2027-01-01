//! Turns local scans, forge listings, pins and live sessions into cards. Pure,
//! so a board costs no process and is assembled fresh for every request.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
};

use super::{forge, scan, sizes::Sizes, store::Ticket};
use crate::{
    agent::{ActivityState, Provider, background::Background, standing::Standing},
    model::TerminalId,
    work::{
        Activity, ActivitySource, Board, Column, Forge, Head, Item, ItemKey, LinearTicket, Project,
        PullRequest, PullRequestState, Session, TicketSource, Worktree,
    },
};

/// A live session and the directory it runs in, canonicalized by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LiveSession {
    pub id: TerminalId,
    pub provider: Option<Provider>,
    pub title: Option<String>,
    pub state: ActivityState,
    pub background: Option<Background>,
    /// What it is doing by everything known of it, so that a change of only
    /// that sends the board again.
    pub standing: Option<Standing>,
    pub directory: PathBuf,
}

pub(super) struct ProjectView<'a> {
    pub repository: &'a Path,
    pub name: &'a str,
    pub local: Option<&'a scan::Local>,
    pub scan_error: Option<&'a str>,
    pub forge: &'a Forge,
    pub snapshot: Option<&'a forge::Snapshot>,
}

pub(super) struct Context<'a> {
    pub now_unix_ms: u64,
    pub stale_after_days: u16,
    pub pins: &'a BTreeMap<(PathBuf, String), Column>,
    pub session_activity: &'a HashMap<PathBuf, u64>,
    /// How much the branches measured so far would land.
    pub sizes: &'a Sizes,
    pub sessions: &'a [LiveSession],
    pub tickets: &'a BTreeMap<String, Ticket>,
    pub linear_unavailable: Option<&'a str>,
}

pub(super) fn assemble(projects: &[ProjectView<'_>], context: &Context<'_>) -> Board {
    let worktrees = projects
        .iter()
        .filter_map(|project| project.local)
        .flat_map(|local| {
            local
                .worktrees
                .iter()
                .map(|worktree| worktree.path.as_path())
        })
        .collect::<HashSet<_>>();
    let sessions = sessions_by_worktree(context.sessions, &worktrees);
    let mut items = projects
        .iter()
        .flat_map(|project| project_items(project, &sessions, context))
        .collect::<Vec<_>>();
    crate::work::sort(&mut items);
    Board {
        generated_at_unix_ms: context.now_unix_ms,
        stale_after_days: context.stale_after_days,
        projects: projects
            .iter()
            .map(|project| Project {
                repository: project.repository.to_owned(),
                name: project.name.to_owned(),
                root: project.local.and_then(|local| local.root.clone()),
                base: project
                    .local
                    .and_then(|local| local.base.as_ref())
                    .map(|base| short_ref(&base.refname).to_owned()),
                scanned_at_unix_ms: project.local.map(|local| local.scanned_at_unix_ms),
                scan_error: project.scan_error.map(str::to_owned),
                forge: project.forge.clone(),
            })
            .collect(),
        items,
        linear_unavailable: context.linear_unavailable.map(str::to_owned),
    }
}

/// Each session belongs to the innermost worktree that contains its
/// directory, so a linked worktree nested in its primary checkout keeps its
/// own sessions.
fn sessions_by_worktree<'a>(
    sessions: &'a [LiveSession],
    worktrees: &HashSet<&'a Path>,
) -> HashMap<&'a Path, Vec<&'a LiveSession>> {
    let mut placed: HashMap<&Path, Vec<&LiveSession>> = HashMap::new();
    for session in sessions {
        // The nearest folder above it that is one, rather than each of them
        // in turn: a project can have a thousand.
        if let Some(worktree) = session
            .directory
            .ancestors()
            .find_map(|folder| worktrees.get(folder).copied())
        {
            placed.entry(worktree).or_default().push(session);
        }
    }
    placed
}

fn project_items(
    project: &ProjectView<'_>,
    sessions: &HashMap<&Path, Vec<&LiveSession>>,
    context: &Context<'_>,
) -> Vec<Item> {
    let mut items = Vec::new();
    let mut carded = BTreeSet::new();
    let branch_index = project.snapshot.map(forge::Snapshot::branch_index);
    // Slice this project's pins once instead of allocating `(PathBuf, String)`
    // per worktree and branch during board assembly.
    let project_pins: HashMap<&str, Column> = if context.pins.is_empty() {
        HashMap::new()
    } else {
        context
            .pins
            .range((
                std::ops::Bound::Included((project.repository.to_owned(), String::new())),
                std::ops::Bound::Unbounded,
            ))
            .take_while(|((repository, _), _)| repository == project.repository)
            .map(|((_, item), &column)| (item.as_str(), column))
            .collect()
    };
    let pin = |key: &ItemKey| -> Option<Column> {
        if project_pins.is_empty() {
            return None;
        }
        project_pins.get(key.storage_key().as_str()).copied()
    };
    let new_item = |key: ItemKey, branch: Option<String>| Item {
        project: project.repository.to_owned(),
        project_name: project.name.to_owned(),
        key,
        branch,
        worktree: None,
        head: None,
        comparison: None,
        dirty: None,
        pull_request: None,
        linear: None,
        sessions: Vec::new(),
        last_activity: None,
        error: None,
        column: Column::InProgress,
        derived: Column::InProgress,
        pinned: false,
        head_comparison: None,
        subject: None,
        summary: None,
        size: None,
    };

    if let Some(local) = project.local {
        for worktree in &local.worktrees {
            let attached = sessions
                .get(worktree.path.as_path())
                .map(Vec::as_slice)
                .unwrap_or_default();
            let ahead = worktree
                .comparison
                .as_ref()
                .is_some_and(|comparison| comparison.ahead > 0);
            let dirty = worktree.dirty.as_ref().is_some_and(|dirty| dirty.paths > 0);
            // The primary checkout usually sits on the default branch; it is
            // work only while something happens there. An idle shell open in
            // it is not something happening.
            let agent = attached.iter().any(|session| session.provider.is_some());
            if worktree.primary && !ahead && !dirty && !agent {
                continue;
            }
            // `git worktree add --force` can check one branch out twice.
            let key = match &worktree.branch {
                Some(branch) if !carded.contains(branch) => ItemKey::Branch(branch.clone()),
                Some(branch) if crate::work::branch_name(branch).to_str().is_none() => {
                    ItemKey::Branch(format!("{branch}:{}", worktree.id))
                }
                _ => ItemKey::Worktree(worktree.path.clone()),
            };
            if let Some(branch) = &worktree.branch {
                carded.insert(branch.clone());
            }
            let mut item = new_item(
                key,
                worktree
                    .branch
                    .as_deref()
                    .map(|name| crate::work::branch_display(&crate::work::branch_name(name))),
            );
            item.worktree = Some(Worktree {
                path: worktree.path.clone(),
                primary: worktree.primary,
                locked: worktree.locked,
                created_at_unix_ms: worktree.created_at_unix_ms,
            });
            item.head = worktree.head.clone();
            item.comparison = worktree.comparison.clone();
            item.dirty = worktree.dirty.clone();
            item.error = worktree.error.clone();
            let (pull_request, summary) = worktree
                .branch
                .as_deref()
                .and_then(|branch| {
                    pull_request_for(
                        project,
                        branch_index.as_ref(),
                        local,
                        branch,
                        worktree.head.as_ref(),
                    )
                })
                .unzip();
            item.pull_request = pull_request;
            describe(&mut item, local, summary.flatten(), context.sizes);
            item.head_comparison =
                head_comparison(local, item.head.as_ref(), item.pull_request.as_ref());
            item.linear = match &worktree.link {
                Some(link) => Some(linked_ticket(&link.issue_id, context.tickets)),
                None => worktree
                    .branch
                    .as_deref()
                    .and_then(|branch| branch_ticket(branch, context.tickets)),
            };
            item.sessions = attached
                .iter()
                .map(|session| Session {
                    id: session.id,
                    provider: session.provider,
                    title: session.title.clone(),
                    state: session.state,
                    background: session.background.clone(),
                    standing: session.standing,
                })
                .collect();
            item.last_activity = crate::work::last_activity(
                item.head.as_ref(),
                item.comparison.as_ref(),
                item.dirty.as_ref(),
                context.session_activity.get(&worktree.path).copied(),
                worktree.created_at_unix_ms,
            )
            .or_else(|| pull_request_activity(item.pull_request.as_ref()));
            let pinned = pin(&item.key);
            crate::work::place(
                &mut item,
                pinned,
                context.now_unix_ms,
                context.stale_after_days,
            );
            items.push(item);
        }

        // Branches without a worktree: open pull requests and closed drafts
        // of the user's. A branch whose pull request merged or closed is
        // history, and one without a pull request is not work in progress:
        // agents leave hundreds behind.
        for (name, branch) in &local.branches {
            if carded.contains(name) {
                continue;
            }
            let head = Head {
                oid: branch.oid.clone(),
                committed_at_unix_ms: branch.committed_at_unix_ms,
            };
            let (pull_request, summary) =
                pull_request_for(project, branch_index.as_ref(), local, name, Some(&head)).unzip();
            let keep = pull_request.as_ref().is_some_and(|pull_request| {
                pull_request.state == PullRequestState::Open
                    || (pull_request.state == PullRequestState::Closed && pull_request.draft)
            });
            if !keep {
                continue;
            }
            carded.insert(name.clone());
            let mut item = new_item(
                ItemKey::Branch(name.clone()),
                Some(crate::work::branch_display(&crate::work::branch_name(name))),
            );
            item.comparison = branch.comparison.clone();
            item.head = Some(head);
            item.pull_request = pull_request;
            describe(&mut item, local, summary.flatten(), context.sizes);
            item.head_comparison =
                head_comparison(local, item.head.as_ref(), item.pull_request.as_ref());
            item.linear = branch_ticket(name, context.tickets);
            item.last_activity = crate::work::last_activity(
                item.head.as_ref(),
                item.comparison.as_ref(),
                None,
                None,
                None,
            )
            .or_else(|| pull_request_activity(item.pull_request.as_ref()));
            let pinned = pin(&item.key);
            crate::work::place(
                &mut item,
                pinned,
                context.now_unix_ms,
                context.stale_after_days,
            );
            items.push(item);
        }
    }

    // The user's open pull requests no card shows yet: their branch exists
    // only on the forge, or the local one of that name belongs to another.
    if let Some(snapshot) = project.snapshot {
        let shown = items
            .iter()
            .filter_map(|item| Some(item.pull_request.as_ref()?.number))
            .collect::<BTreeSet<_>>();
        let mut unshown = snapshot
            .pull_requests
            .iter()
            .filter(|listed| listed.state.0 == "OPEN" && !shown.contains(&listed.number))
            .collect::<Vec<_>>();
        // The listing's order moves with every change; which of two goes by
        // the branch's name alone doesn't.
        unshown.sort_by_key(|listed| listed.number);
        for pull_request in unshown {
            let name = &pull_request.head_ref_name;
            // One from a fork isn't the local branch's, which may yet have a
            // card of its own.
            let taken = carded.contains(name)
                || project
                    .local
                    .is_some_and(|local| local.branch_names.contains(name))
                    && !branch_index.as_ref().is_some_and(|index| {
                        index
                            .of_branch(name)
                            .iter()
                            .any(|own| own.number == pull_request.number)
                    });
            let key = if taken {
                format!("{name}:{}", pull_request.number)
            } else {
                carded.insert(name.clone());
                name.clone()
            };
            let mut item = new_item(
                ItemKey::Branch(key),
                Some(crate::work::branch_display(&crate::work::branch_name(name))),
            );
            item.pull_request = Some(board_pull_request(project, snapshot, pull_request, false));
            item.summary = pull_request.summary.clone();
            item.linear = branch_ticket(name, context.tickets);
            item.last_activity = pull_request_activity(item.pull_request.as_ref());
            let pinned = pin(&item.key);
            crate::work::place(
                &mut item,
                pinned,
                context.now_unix_ms,
                context.stale_after_days,
            );
            items.push(item);
        }
    }
    items
}

/// Says what `item` does and how much it would land, from the commits it adds
/// to the default branch. `summary` is what its pull request says of it.
fn describe(item: &mut Item, local: &scan::Local, summary: Option<String>, sizes: &Sizes) {
    let own = item.head.as_ref().and_then(|head| local.own.of(&head.oid));
    item.subject = own.and_then(|own| own.subject.clone());
    item.summary = summary.or_else(|| own?.summary.clone());
    item.size = own.and_then(|own| sizes.get(&own.span)?.size());
}

/// The pull request of `branch`, with the first sentence of its description.
fn pull_request_for(
    project: &ProjectView<'_>,
    branch_index: Option<&forge::BranchIndex<'_>>,
    local: &scan::Local,
    branch: &str,
    head: Option<&Head>,
) -> Option<(PullRequest, Option<String>)> {
    let name = crate::work::branch_name(branch);
    let branch = name.to_str()?;
    let oid = head.map(|head| head.oid.as_str());
    let snapshot = project.snapshot?;
    let pull_request = branch_index?.for_branch(branch, oid)?;
    let contains = oid.is_some_and(|oid| {
        oid == pull_request.head_ref_oid
            || local
                .ancestry
                .get(&(oid.to_owned(), pull_request.head_ref_oid.clone()))
                .copied()
                .unwrap_or(false)
    });
    Some((
        board_pull_request(project, snapshot, pull_request, contains),
        pull_request.summary.clone(),
    ))
}

/// Converts a snapshot pull request for the Work board. A project sync's
/// `Forge::Synced` confirms the viewer's own listing (including `304 Not
/// Modified` probes), whereas a cached branch lookup (`others`) keeps only
/// its own lookup timestamp. Neither says that the checks were read again.
fn board_pull_request(
    project: &ProjectView<'_>,
    snapshot: &forge::Snapshot,
    pull_request: &crate::github::PullRequest,
    contains_local_head: bool,
) -> PullRequest {
    let mut work = snapshot.to_work(pull_request, contains_local_head);
    if !snapshot.is_other(pull_request)
        && let Forge::Synced { at_unix_ms, .. } = project.forge
        && let Some(read) = &mut work.read
    {
        read.at_unix_ms = read.at_unix_ms.max(*at_unix_ms);
    }
    work
}

/// How the card's commit at `head` compares with its open pull request's
/// head, as the scan read it.
fn head_comparison(
    local: &scan::Local,
    head: Option<&Head>,
    pull_request: Option<&PullRequest>,
) -> Option<crate::work::HeadComparison> {
    let pull_request =
        pull_request.filter(|pull_request| pull_request.state == PullRequestState::Open)?;
    let head = head?.oid.as_str();
    if head == pull_request.head_oid {
        return Some(crate::work::HeadComparison {
            unpushed: Some(false),
            unpulled: Some(false),
        });
    }
    let pair = (head.to_owned(), pull_request.head_oid.clone());
    Some(crate::work::HeadComparison {
        unpushed: local.ancestry.get(&pair).map(|held| !held),
        unpulled: local.behind.get(&pair).copied(),
    })
}

/// A card with no local activity at all is dated by its pull request.
fn pull_request_activity(pull_request: Option<&PullRequest>) -> Option<Activity> {
    Some(Activity {
        at_unix_ms: pull_request?.updated_at_unix_ms()?,
        source: ActivitySource::PullRequest,
    })
}

fn linked_ticket(issue_id: &str, tickets: &BTreeMap<String, Ticket>) -> LinearTicket {
    let ticket = tickets.get(issue_id);
    LinearTicket {
        identifier: ticket.map(|ticket| ticket.identifier.clone()),
        title: ticket.map(|ticket| ticket.title.clone()),
        url: ticket.map(|ticket| ticket.url.clone()),
        source: TicketSource::Link,
    }
}

/// The ticket a Linear-style branch name names, once Linear confirmed it:
/// `fix/discard-1117-x` looks like one and is not. Linear also answers a
/// former team key with the issue's current identifier, so `fix/issue-1403`
/// about GitHub issue 1403 could come back as `TEAM-1403`; only an answer
/// under the same identifier confirms a guess.
fn branch_ticket(branch: &str, tickets: &BTreeMap<String, Ticket>) -> Option<LinearTicket> {
    let branch = crate::work::branch_name(branch);
    let identifier = crate::work::ticket_from_branch(&branch.to_string_lossy())?;
    let ticket = tickets
        .get(&identifier)
        .filter(|ticket| ticket.identifier.eq_ignore_ascii_case(&identifier))?;
    Some(LinearTicket {
        identifier: Some(ticket.identifier.clone()),
        title: Some(ticket.title.clone()),
        url: Some(ticket.url.clone()),
        source: TicketSource::BranchName,
    })
}

fn short_ref(refname: &str) -> &str {
    refname
        .strip_prefix("refs/remotes/")
        .or_else(|| refname.strip_prefix("refs/heads/"))
        .unwrap_or(refname)
}

#[cfg(test)]
mod tests {
    use super::super::{
        own::{Commit, OwnCommits},
        sizes::Measured,
    };
    use super::*;
    use crate::work::{Checks, Review, Size};
    use crate::{github::GitHubRepoKey, work::Comparison};

    #[test]
    fn branch_tickets_need_linear_to_answer_under_the_same_identifier() {
        let ticket = |identifier: &str| Ticket {
            identifier: identifier.into(),
            title: "Title".into(),
            url: format!("https://linear.app/team/issue/{identifier}"),
        };
        let tickets = BTreeMap::from([
            ("TEAM-123".to_owned(), ticket("TEAM-123")),
            ("ISSUE-1403".to_owned(), ticket("TEAM-1403")),
        ]);
        let confirmed = branch_ticket("fix/team-123-display", &tickets).unwrap();
        assert_eq!(confirmed.identifier.as_deref(), Some("TEAM-123"));
        assert_eq!(confirmed.source, TicketSource::BranchName);
        assert_eq!(branch_ticket("fix/issue-1403-compact", &tickets), None);
        assert_eq!(branch_ticket("fix/main-1-unasked", &tickets), None);
    }

    const NOW: u64 = 1_800_000_000_000;
    const HOUR: u64 = 60 * 60 * 1000;

    fn worktree(path: &str, branch: Option<&str>, primary: bool) -> scan::Worktree {
        scan::Worktree {
            id: crate::repository::stable_worktree_id(Path::new(path)),
            path: path.into(),
            primary,
            locked: false,
            created_at_unix_ms: Some(NOW - 100 * HOUR),
            branch: branch.map(str::to_owned),
            head: Some(Head {
                oid: format!("{}-oid", branch.unwrap_or("detached")),
                committed_at_unix_ms: Some(NOW - 30 * HOUR),
            }),
            comparison: Some(Comparison {
                base: "origin/main".into(),
                ahead: u32::from(!primary),
                behind: 0,
            }),
            dirty: Some(crate::work::Dirty::default()),
            link: None,
            error: None,
            status_read_at: None,
            status_asked_at: std::time::Duration::ZERO,
        }
    }

    fn pull_request(
        branch: &str,
        oid: &str,
        state: &str,
        draft: bool,
    ) -> crate::github::PullRequest {
        serde_json::from_value(serde_json::json!({
            "number": 7,
            "title": "Seven",
            "state": state,
            "isDraft": draft,
            "headRefName": branch,
            "headRefOid": oid,
            "headRepository": {"name": "repo"},
            "headRepositoryOwner": {"login": "me"},
            "baseRefName": "main",
            "updatedAt": "2026-10-01T00:00:00Z",
            "url": "https://github.com/me/repo/pull/7",
        }))
        .unwrap()
    }

    fn snapshot(pull_requests: Vec<crate::github::PullRequest>) -> forge::Snapshot {
        let key = GitHubRepoKey::new("github.com", None, "me", "repo").unwrap();
        forge::Snapshot {
            repository: key.clone(),
            remotes: vec![key],
            pull_requests,
            others: BTreeMap::new(),
            read: None,
            others_read: BTreeMap::new(),
            validator: None,
        }
    }

    struct Fixture {
        local: scan::Local,
        snapshot: forge::Snapshot,
        pins: BTreeMap<(PathBuf, String), Column>,
        activity: HashMap<PathBuf, u64>,
        sizes: Sizes,
        sessions: Vec<LiveSession>,
    }

    impl Fixture {
        fn board(&self) -> Board {
            let forge = Forge::Synced {
                at_unix_ms: NOW,
                error: None,
            };
            assemble(
                &[ProjectView {
                    repository: Path::new("/repo/.git"),
                    name: "repo",
                    local: Some(&self.local),
                    scan_error: None,
                    forge: &forge,
                    snapshot: Some(&self.snapshot),
                }],
                &Context {
                    now_unix_ms: NOW,
                    stale_after_days: 7,
                    pins: &self.pins,
                    session_activity: &self.activity,
                    sizes: &self.sizes,
                    sessions: &self.sessions,
                    tickets: &BTreeMap::new(),
                    linear_unavailable: None,
                },
            )
        }
    }

    fn fixture() -> Fixture {
        let mut local = scan::Local::default();
        local.worktrees = vec![
            worktree("/repo", Some("main"), true),
            worktree("/repo/.worktrees/feature", Some("feature"), false),
            worktree("/repo/.worktrees/landed", Some("landed"), false),
        ];
        local.branches.insert(
            "draft".into(),
            scan::Branch {
                oid: "draft-oid".into(),
                committed_at_unix_ms: Some(NOW - 50 * HOUR),
                comparison: Some(Comparison {
                    base: "origin/main".into(),
                    ahead: 2,
                    behind: 0,
                }),
            },
        );
        local.branches.insert(
            "merged-plain".into(),
            scan::Branch {
                oid: "merged-plain-oid".into(),
                committed_at_unix_ms: Some(NOW - 50 * HOUR),
                comparison: Some(Comparison {
                    base: "origin/main".into(),
                    ahead: 1,
                    behind: 0,
                }),
            },
        );
        local.branches.insert(
            "unshared".into(),
            scan::Branch {
                oid: "unshared-oid".into(),
                committed_at_unix_ms: Some(NOW - HOUR),
                comparison: Some(Comparison {
                    base: "origin/main".into(),
                    ahead: 3,
                    behind: 0,
                }),
            },
        );
        local.branch_names = [
            "main",
            "feature",
            "landed",
            "draft",
            "merged-plain",
            "unshared",
        ]
        .map(str::to_owned)
        .into();
        let mut merged = pull_request("landed", "landed-oid", "MERGED", false);
        merged.number = 8;
        let mut merged_plain = pull_request("merged-plain", "merged-plain-oid", "MERGED", false);
        merged_plain.number = 9;
        let mut remote = pull_request("remote-only", "r", "OPEN", false);
        remote.number = 10;
        Fixture {
            local,
            snapshot: snapshot(vec![
                pull_request("feature", "feature-oid", "OPEN", false),
                merged,
                pull_request("draft", "old", "CLOSED", true),
                merged_plain,
                remote,
            ]),
            pins: BTreeMap::new(),
            activity: HashMap::new(),
            sizes: Sizes::new(),
            sessions: Vec::new(),
        }
    }

    fn column(board: &Board, label: &str) -> Option<Column> {
        board
            .items
            .iter()
            .find(|item| item.branch.as_deref() == Some(label))
            .map(|item| item.column)
    }

    #[test]
    fn cards_cover_worktrees_drafts_and_remote_branches_but_not_history() {
        let board = fixture().board();
        assert_eq!(column(&board, "feature"), Some(Column::InReview));
        assert_eq!(column(&board, "landed"), Some(Column::Landed));
        assert_eq!(column(&board, "draft"), Some(Column::InProgress));
        assert_eq!(column(&board, "remote-only"), Some(Column::Stale));
        assert_eq!(column(&board, "main"), None, "an idle primary checkout");
        assert_eq!(
            column(&board, "merged-plain"),
            None,
            "a merged plain branch"
        );
        assert_eq!(
            column(&board, "unshared"),
            None,
            "no worktree and no pull request"
        );
        assert_eq!(board.projects[0].name, "repo");
    }

    /// The cards of open pull requests: number, key and whether it has a
    /// worktree.
    fn open(board: &Board) -> BTreeSet<(u64, String, bool)> {
        board
            .items
            .iter()
            .filter_map(|item| {
                let shown = item.pull_request.as_ref()?;
                (shown.state == PullRequestState::Open).then(|| {
                    (
                        shown.number,
                        item.key.storage_key(),
                        item.worktree.is_some(),
                    )
                })
            })
            .collect()
    }

    #[test]
    fn an_open_pull_request_has_a_card_though_its_branch_name_has_another() {
        let mut fixture = fixture();
        let numbered = |number, branch: &str, oid: &str| {
            let mut opened = pull_request(branch, oid, "OPEN", false);
            opened.number = number;
            opened
        };
        let from_fork = |number, branch: &str| {
            let mut opened = serde_json::to_value(numbered(number, branch, "fork")).unwrap();
            opened["headRepositoryOwner"]["login"] = "fork".into();
            serde_json::from_value::<crate::github::PullRequest>(opened).unwrap()
        };
        fixture.snapshot.pull_requests.extend([
            // The next one of a branch whose last merged at the local commit:
            // one without a worktree and one with.
            numbered(20, "merged-plain", "newer"),
            numbered(21, "landed", "newer"),
            // One of a fork that no remote here names.
            from_fork(22, "main"),
            // Two of one branch that is only on GitHub.
            numbered(24, "into-two", "t"),
            numbered(23, "into-two", "t"),
        ]);
        let board = fixture.board();
        let card = |number, key: &str, worktree| (number, format!("branch:{key}"), worktree);
        assert_eq!(
            open(&board),
            BTreeSet::from([
                card(7, "feature", true),
                card(10, "remote-only", false),
                card(20, "merged-plain", false),
                card(21, "landed:21", false),
                card(22, "main:22", false),
                card(23, "into-two", false),
                card(24, "into-two:24", false),
            ])
        );
        assert_eq!(column(&board, "landed"), Some(Column::Landed));
        let named = board
            .items
            .iter()
            .find(|item| item.label() == "landed:21")
            .unwrap();
        assert_eq!(named.branch.as_deref(), Some("landed"));
        assert!(named.head.is_none() && named.comparison.is_none());
    }

    #[test]
    fn a_card_says_what_it_does_in_the_best_words_there_are() {
        let mut fixture = fixture();
        fixture
            .local
            .worktrees
            .push(worktree("/repo/.worktrees/unsent", Some("unsent"), false));
        let heads = ["feature-oid", "landed-oid", "unsent-oid"];
        fixture.local.own = OwnCommits::read(
            None,
            "main-oid",
            heads.map(|head| (head, true)).into(),
            |heads| {
                Ok::<_, String>(
                    heads
                        .iter()
                        .map(|head| {
                            let commit = Commit {
                                parents: vec!["main-oid".into()],
                                subject: format!("Commit {head}"),
                                summary: Some(format!("Why {head}.")),
                            };
                            ((*head).to_owned(), commit)
                        })
                        .collect(),
                )
            },
        );
        let said = |fixture: &Fixture, branch: &str| {
            let board = fixture.board();
            let item = board
                .items
                .iter()
                .find(|item| item.branch.as_deref() == Some(branch))
                .unwrap();
            (
                item.title().into_owned(),
                item.summary.clone(),
                item.size().map(|size| size.additions),
            )
        };
        let words = |title: &str, summary: Option<&str>, additions| {
            (title.to_owned(), summary.map(str::to_owned), additions)
        };

        // A branch nobody opened a pull request for goes by its first commit,
        // and shows its size once that has been measured.
        let unsent = words("Commit unsent-oid", Some("Why unsent-oid."), None);
        assert_eq!(said(&fixture, "unsent"), unsent);
        let span = |fixture: &Fixture, head| fixture.local.own.of(head).unwrap().span.clone();
        for (head, additions) in [("unsent-oid", 12), ("feature-oid", 34)] {
            let size = Size {
                additions,
                ..Size::default()
            };
            let span = span(&fixture, head);
            fixture.sizes.insert(span, Measured::Size(size));
        }
        assert_eq!(said(&fixture, "unsent").2, Some(12));
        // One Git could not measure goes without.
        let span = span(&fixture, "landed-oid");
        fixture.sizes.insert(span, Measured::Impossible);
        assert_eq!(said(&fixture, "landed").2, None);

        // A pull request speaks for its branch, and what it leaves out its
        // commits still say.
        let commits_say = words("Seven", Some("Why feature-oid."), Some(34));
        assert_eq!(said(&fixture, "feature"), commits_say);
        let listed = &mut fixture.snapshot.pull_requests[0];
        listed.summary = Some("What seven does.".into());
        (listed.additions, listed.deletions, listed.changed_files) = (Some(5), Some(6), Some(7));
        let it_says = words("Seven", Some("What seven does."), Some(5));
        assert_eq!(said(&fixture, "feature"), it_says);

        // One whose branch is only on GitHub has nothing else to say.
        assert_eq!(said(&fixture, "remote-only"), words("Seven", None, None));
        fixture.snapshot.pull_requests[4].summary = Some("What ten does.".into());
        let remote = words("Seven", Some("What ten does."), None);
        assert_eq!(said(&fixture, "remote-only"), remote);
    }

    #[test]
    fn an_open_pull_request_ahead_of_its_worktree_holds_the_local_head() {
        let contains = |fixture: &Fixture| {
            fixture
                .board()
                .items
                .iter()
                .find(|item| item.branch.as_deref() == Some("feature"))
                .and_then(|item| item.pull_request.as_ref())
                .unwrap()
                .contains_local_head
        };
        let mut fixture = fixture();
        assert!(
            contains(&fixture),
            "the worktree is at the pull request's head"
        );
        fixture.snapshot.pull_requests[0].head_ref_oid = "suggestion-oid".into();
        assert!(
            !contains(&fixture),
            "a head the scan did not find containing the worktree's"
        );
        let key = ("feature-oid".to_owned(), "suggestion-oid".to_owned());
        fixture.local.ancestry.insert(key.clone(), true);
        assert!(
            contains(&fixture),
            "the worktree is behind its pull request"
        );
        fixture.local.ancestry.insert(key, false);
        assert!(
            !contains(&fixture),
            "the worktree is ahead of its pull request"
        );
    }

    #[test]
    fn a_card_compares_its_commit_with_its_open_pull_request_s_head() {
        let compared = |fixture: &Fixture| {
            fixture
                .board()
                .items
                .iter()
                .find(|item| item.branch.as_deref() == Some("feature"))
                .unwrap()
                .head_comparison
        };
        let comparison =
            |unpushed, unpulled| Some(crate::work::HeadComparison { unpushed, unpulled });
        let mut fixture = fixture();
        assert_eq!(compared(&fixture), comparison(Some(false), Some(false)));
        // Its author pushed again: what the scan did not read is not known.
        fixture.snapshot.pull_requests[0].head_ref_oid = "suggestion-oid".into();
        assert_eq!(compared(&fixture), comparison(None, None));
        let key = ("feature-oid".to_owned(), "suggestion-oid".to_owned());
        fixture.local.ancestry.insert(key.clone(), true);
        fixture.local.behind.insert(key.clone(), true);
        assert_eq!(compared(&fixture), comparison(Some(false), Some(true)));
        fixture.local.ancestry.insert(key.clone(), false);
        assert_eq!(compared(&fixture), comparison(Some(true), Some(true)));
        // A merged pull request is not compared.
        fixture.snapshot.pull_requests[0].state.0 = "MERGED".into();
        assert_eq!(compared(&fixture), None);
    }

    #[test]
    fn sessions_attach_to_their_innermost_worktree_and_make_it_active() {
        let mut fixture = fixture();
        fixture.sessions.push(LiveSession {
            id: TerminalId::new(),
            provider: Some(Provider::Claude),
            title: Some("fix".into()),
            state: ActivityState::Working,
            background: None,
            standing: None,
            directory: "/repo/.worktrees/landed/src".into(),
        });
        fixture.sessions.push(LiveSession {
            id: TerminalId::new(),
            provider: None,
            title: None,
            state: ActivityState::Unknown,
            background: None,
            standing: None,
            directory: "/repo/docs".into(),
        });
        let board = fixture.board();
        let landed = board
            .items
            .iter()
            .find(|item| item.branch.as_deref() == Some("landed"))
            .unwrap();
        assert_eq!(landed.sessions.len(), 1);
        assert_eq!(landed.column, Column::Active);
        assert_eq!(
            column(&board, "main"),
            None,
            "a plain shell in the primary checkout is not work"
        );

        fixture.sessions.push(LiveSession {
            id: TerminalId::new(),
            provider: Some(Provider::Codex),
            title: None,
            state: ActivityState::Idle,
            background: None,
            standing: None,
            directory: "/repo".into(),
        });
        assert_eq!(
            column(&fixture.board(), "main"),
            Some(Column::InProgress),
            "an agent in the primary checkout gives it a card"
        );
    }

    /// A failure that is only recorded changes nothing the provider reports,
    /// and moves no card, but whoever shows the board has to hear of it.
    #[test]
    fn a_board_differs_once_its_agents_standing_does() {
        use crate::agent::standing::Failure;
        let mut fixture = fixture();
        fixture.sessions.push(LiveSession {
            id: TerminalId::new(),
            provider: Some(Provider::Claude),
            title: None,
            state: ActivityState::Idle,
            background: None,
            standing: Some(Standing::Idle),
            directory: "/repo/.worktrees/landed".into(),
        });
        let idle = fixture.board();
        fixture.sessions[0].standing = Some(Standing::Failed(Failure::Failed));
        let failed = fixture.board();
        assert_ne!(idle.without_read_times(), failed.without_read_times());
        assert_eq!(column(&idle, "landed"), column(&failed, "landed"));
    }

    #[test]
    fn a_branch_checked_out_twice_gets_a_card_per_worktree() {
        let mut fixture = fixture();
        fixture
            .local
            .worktrees
            .push(worktree("/repo/.worktrees/again", Some("feature"), false));
        let board = fixture.board();
        let keys = board
            .items
            .iter()
            .filter(|item| item.branch.as_deref() == Some("feature"))
            .map(|item| item.key.clone())
            .collect::<Vec<_>>();
        assert_eq!(keys.len(), 2);
        assert!(keys.contains(&ItemKey::Branch("feature".into())));
        assert!(keys.contains(&ItemKey::Worktree("/repo/.worktrees/again".into())));
    }

    #[test]
    fn pins_override_the_derived_column_and_activity_orders_cards() {
        let mut fixture = fixture();
        fixture.pins.insert(
            (PathBuf::from("/repo/.git"), "branch:landed".into()),
            Column::InProgress,
        );
        fixture
            .activity
            .insert("/repo/.worktrees/feature".into(), NOW - HOUR);
        let board = fixture.board();
        let landed = board
            .items
            .iter()
            .find(|item| item.branch.as_deref() == Some("landed"))
            .unwrap();
        assert_eq!(
            (landed.column, landed.derived, landed.pinned),
            (Column::InProgress, Column::Landed, true)
        );
        assert_eq!(board.items[0].branch.as_deref(), Some("feature"));
        assert_eq!(board.items[0].column, Column::Active);
        assert_eq!(
            board.items[0].last_activity.unwrap().source,
            ActivitySource::Session
        );
    }

    #[test]
    fn rollup_counts_actual_states_including_cancellation_and_skips() {
        let states = [
            ("SUCCESS", "COMPLETED"),
            ("NEUTRAL", "COMPLETED"),
            ("SKIPPED", "COMPLETED"),
            ("CANCELLED", "COMPLETED"),
            ("FAILURE", "COMPLETED"),
            ("TIMED_OUT", "COMPLETED"),
            ("ACTION_REQUIRED", "COMPLETED"),
            ("STARTUP_FAILURE", "COMPLETED"),
            ("STALE", "COMPLETED"),
            ("SUCCESS", "IN_PROGRESS"),
            ("", "QUEUED"),
            ("", "UNKNOWN"),
        ];
        let mut pr = pull_request("feature", "oid", "OPEN", false);
        pr.status_check_rollup = Some(
            states
                .into_iter()
                .map(|(conclusion, status)| {
                    serde_json::from_value(serde_json::json!({
                        "__typename": "CheckRun", "name": conclusion,
                        "status": status, "conclusion": conclusion,
                    }))
                    .unwrap()
                })
                .chain([serde_json::from_value(serde_json::json!({
                    "__typename": "StatusContext", "context": "legacy", "state": "ERROR",
                }))
                .unwrap()])
                .collect(),
        );
        assert_eq!(
            pr.to_work(true).checks,
            Some(Checks {
                passed: 2,
                failed: 6,
                // One of them in a state GitHub has yet to explain.
                pending: 3,
                cancelled: 1,
                skipped: 1,
            })
        );
        for (conclusion, expected) in [
            (
                "CANCELLED",
                Checks {
                    cancelled: 1,
                    ..Default::default()
                },
            ),
            (
                "SKIPPED",
                Checks {
                    skipped: 1,
                    ..Default::default()
                },
            ),
        ] {
            pr.status_check_rollup = Some(vec![
                serde_json::from_value(serde_json::json!({
                    "__typename": "CheckRun", "name": "ci", "status": "COMPLETED",
                    "conclusion": conclusion,
                }))
                .unwrap(),
            ]);
            assert_eq!(pr.to_work(true).checks, Some(expected));
        }
    }

    #[test]
    fn a_failure_beyond_the_listed_checks_still_fails_the_card() {
        use crate::work::CheckOutcome;
        let mut pr = pull_request("feature", "oid", "OPEN", false);
        let passed = serde_json::json!({
            "__typename": "CheckRun", "name": "matrix", "status": "COMPLETED",
            "conclusion": "SUCCESS",
        });
        pr.status_check_rollup = Some(vec![serde_json::from_value(passed).unwrap(); 100]);
        pr.status_check_count = Some(1_030);
        for (state, expected) in [
            ("FAILURE", CheckOutcome::Failing),
            ("ERROR", CheckOutcome::Failing),
            ("PENDING", CheckOutcome::Pending),
            ("EXPECTED", CheckOutcome::Pending),
            ("SUCCESS", CheckOutcome::Passing),
        ] {
            pr.status_check_state = Some(crate::github::RemoteValue(state.into()));
            let checks = pr.to_work(true).checks.unwrap();
            assert_eq!(checks.passed, 100, "{state}");
            assert_eq!(checks.outcome(), Some(expected), "{state}");
        }
        // Nor does a complete listing hide what GitHub says beyond it.
        pr.status_check_count = Some(100);
        for (state, expected) in [
            ("FAILURE", CheckOutcome::Failing),
            ("EXPECTED", CheckOutcome::Pending),
            ("SUCCESS", CheckOutcome::Passing),
        ] {
            pr.status_check_state = Some(crate::github::RemoteValue(state.into()));
            let checks = pr.to_work(true).checks.unwrap();
            assert_eq!(checks.outcome(), Some(expected), "{state}");
        }
        // GitHub's state calls a cancelled check a failure, which the board
        // keeps distinct.
        let cancelled = serde_json::json!({
            "__typename": "CheckRun", "name": "lint", "status": "COMPLETED",
            "conclusion": "CANCELLED",
        });
        pr.status_check_rollup
            .as_mut()
            .unwrap()
            .push(serde_json::from_value(cancelled).unwrap());
        pr.status_check_count = Some(101);
        pr.status_check_state = Some(crate::github::RemoteValue("FAILURE".into()));
        assert_eq!(
            pr.to_work(true).checks.unwrap().outcome(),
            Some(CheckOutcome::Cancelled)
        );
    }

    #[test]
    fn checks_and_reviews_are_read_only_where_the_listing_has_them() {
        let mut open = pull_request("feature", "feature-oid", "OPEN", false);
        assert_eq!(open.to_work(true).checks, None);
        open.status_check_rollup = Some(Vec::new());
        open.review_decision = Some(crate::github::RemoteValue("CHANGES_REQUESTED".into()));
        let converted = open.to_work(true);
        assert_eq!(converted.checks, Some(Checks::default()));
        assert_eq!(converted.review, Some(Review::ChangesRequested));
    }
    #[test]
    fn branch_card_rules_are_independent_of_name_encoding() {
        let states = [
            ("linked checkout", Some(false), 0, 0, false, [true, true]),
            (
                "unchecked-out with open PR",
                None,
                0,
                0,
                true,
                [true, false],
            ),
            (
                "unchecked-out without PR",
                None,
                0,
                0,
                false,
                [false, false],
            ),
            ("idle primary", Some(true), 0, 0, false, [false, false]),
            ("ahead primary", Some(true), 1, 0, false, [true, true]),
            ("dirty primary", Some(true), 0, 1, false, [true, true]),
        ];
        let mut actual = Vec::new();
        let mut expected = Vec::new();
        for (state, primary, ahead, dirty, open_pr, cards) in states {
            let mut present = [false; 2];
            for (index, identity) in ["legacy-ordinary", ":6c65676163792dff"]
                .into_iter()
                .enumerate()
            {
                let mut fixture = fixture();
                fixture.local = scan::Local::default();
                fixture.local.branch_names.insert(identity.into());
                let mut checkout =
                    worktree("/repo/checkout", Some(identity), primary == Some(true));
                checkout.comparison.as_mut().unwrap().ahead = ahead;
                checkout.dirty.as_mut().unwrap().paths = dirty;
                let head = checkout.head.as_ref().unwrap().clone();
                fixture.local.branches.insert(
                    identity.into(),
                    scan::Branch {
                        oid: head.oid.clone(),
                        committed_at_unix_ms: head.committed_at_unix_ms,
                        comparison: checkout.comparison.clone(),
                    },
                );
                if primary.is_some() {
                    fixture.local.worktrees.push(checkout);
                }
                let pr_branch = crate::work::branch_name(identity)
                    .to_string_lossy()
                    .into_owned();
                // GitHub cannot have an invalid-UTF-8 head branch. A PR under
                // its lossy name belongs to a different, valid branch.
                fixture.snapshot = snapshot(if open_pr {
                    vec![pull_request(&pr_branch, &head.oid, "OPEN", false)]
                } else {
                    Vec::new()
                });
                let forge = Forge::Synced {
                    at_unix_ms: NOW,
                    error: None,
                };
                let project = ProjectView {
                    repository: Path::new("/repo/.git"),
                    name: "repo",
                    local: Some(&fixture.local),
                    scan_error: None,
                    forge: &forge,
                    snapshot: Some(&fixture.snapshot),
                };
                let branch_index = fixture.snapshot.branch_index();
                assert_eq!(
                    pull_request_for(
                        &project,
                        Some(&branch_index),
                        &fixture.local,
                        identity,
                        Some(&head)
                    )
                    .is_some(),
                    open_pr && index == 0,
                    "{state}: PR association for {identity}"
                );
                let board = fixture.board();
                let card = board
                    .items
                    .iter()
                    .find(|item| item.key == ItemKey::Branch(identity.into()));
                present[index] = card.is_some();
                if let Some(card) = card {
                    let display = crate::work::branch_display(&crate::work::branch_name(identity));
                    assert_eq!(card.branch.as_deref(), Some(display.as_str()));
                    assert_eq!(card.pull_request.is_some(), open_pr && index == 0);
                }
            }
            actual.push((state, present));
            expected.push((state, cards));
        }
        assert_eq!(actual, expected);
    }

    #[test]
    fn invalid_byte_branches_keep_distinct_linked_checkout_cards() {
        let mut fixture = fixture();
        let identity = ":6c65676163792dff";
        let mut branch = fixture.local.branches["draft"].clone();
        branch.oid = "raw-oid".into();
        fixture.local.branches.insert(identity.into(), branch);
        fixture.local.branch_names.insert(identity.into());
        for path in ["/repo/.worktrees/legacy", "/repo/.worktrees/legacy-again"] {
            let mut checkout = worktree(path, Some(identity), false);
            checkout.head.as_mut().unwrap().oid = "raw-oid".into();
            fixture.local.worktrees.push(checkout);
        }
        let board = fixture.board();
        let raw = board
            .items
            .iter()
            .filter(|item| item.branch.as_deref() == Some(r"legacy-\xFF"))
            .collect::<Vec<_>>();
        assert_eq!(raw.len(), 2);
        assert_ne!(raw[0].key, raw[1].key);
        // As for any branch, the second checkout is named by its worktree.
        assert_eq!(
            raw.iter().map(|card| card.label()).collect::<Vec<_>>(),
            [r"legacy-\xFF", "/repo/.worktrees/legacy-again"]
        );
        for card in raw {
            assert_eq!(card.head.as_ref().unwrap().oid, "raw-oid");
            assert!(card.pull_request.is_none());
            assert!(!card.worktree.as_ref().unwrap().primary);
            let ItemKey::Branch(key) = &card.key else {
                panic!("missing raw branch identity")
            };
            assert!(crate::work::branch_name(key).to_str().is_none());
        }
    }
    #[test]
    fn active_primary_invalid_branch_keeps_its_checkout_facts() {
        let mut fixture = fixture();
        fixture.local.worktrees[0].branch = Some(":6c65676163792dff".into());
        fixture.local.worktrees[0].dirty.as_mut().unwrap().paths = 1;
        let board = fixture.board();
        let raw = board
            .items
            .iter()
            .find(|item| item.branch.as_deref() == Some(r"legacy-\xFF"))
            .unwrap();
        assert!(raw.worktree.as_ref().unwrap().primary);
        assert_eq!(raw.worktree.as_ref().unwrap().path, Path::new("/repo"));
        assert_eq!(raw.dirty.as_ref().unwrap().paths, 1);
        assert!(raw.head.is_some());
        assert!(raw.comparison.is_some());
    }

    #[test]
    fn project_sync_confirms_listed_pull_requests_but_not_cached_branch_lookups() {
        let mut fixture = fixture();
        let listed_read = crate::work::Read::new("me", NOW - 10_000);
        let other_read = crate::work::Read::new("me", NOW - 20_000);
        let mut other_pr = pull_request("landed", "landed-oid", "OPEN", false);
        other_pr.number = 8;
        other_pr.url = "https://github.com/me/repo/pull/8".parse().unwrap();
        fixture.snapshot.pull_requests =
            vec![pull_request("feature", "feature-oid", "OPEN", false)];
        fixture.snapshot.read = Some(listed_read);
        fixture.snapshot.others.insert("landed".into(), other_pr);
        fixture
            .snapshot
            .others_read
            .insert("landed".into(), other_read);

        let board = fixture.board();
        let listed = board
            .items
            .iter()
            .find(|item| item.branch.as_deref() == Some("feature"))
            .unwrap()
            .pull_request
            .as_ref()
            .unwrap();
        let other = board
            .items
            .iter()
            .find(|item| item.branch.as_deref() == Some("landed"))
            .unwrap()
            .pull_request
            .as_ref()
            .unwrap();

        // The checks are no newer than the listing that has them.
        assert_eq!(
            listed.read,
            Some(crate::work::Read {
                at_unix_ms: NOW,
                ..listed_read
            })
        );
        assert_eq!(other.read, Some(other_read));
    }

    #[test]
    fn branch_index_matches_snapshot_for_branch_and_of_branch() {
        let mut fixture = fixture();
        let mut closed_exact = pull_request("feat-a", "exact-oid", "CLOSED", false);
        closed_exact.number = 10;
        let mut open_other = pull_request("feat-a", "other-oid", "OPEN", false);
        open_other.number = 11;
        let mut merged_old = pull_request("feat-b", "old-oid", "MERGED", false);
        merged_old.number = 12;
        let mut fork_pr =
            serde_json::to_value(pull_request("feat-a", "fork-oid", "OPEN", false)).unwrap();
        fork_pr["number"] = 13.into();
        fork_pr["headRepositoryOwner"]["login"] = "someone-else".into();
        let fork_pr: crate::github::PullRequest = serde_json::from_value(fork_pr).unwrap();
        let mut other_entry = pull_request("feat-c", "c-oid", "OPEN", false);
        other_entry.number = 14;

        fixture.snapshot.pull_requests = vec![merged_old, closed_exact, open_other, fork_pr];
        fixture.snapshot.others.insert("feat-c".into(), other_entry);

        let index = fixture.snapshot.branch_index();
        for (branch, oid) in [
            ("feat-a", Some("exact-oid")),
            ("feat-a", Some("different-oid")),
            ("feat-a", None),
            ("feat-b", Some("unmatched")),
            ("feat-c", Some("c-oid")),
            ("absent", Some("x")),
        ] {
            assert_eq!(
                index.for_branch(branch, oid).map(|pr| pr.number),
                fixture.snapshot.for_branch(branch, oid).map(|pr| pr.number),
                "branch={branch} oid={oid:?}"
            );
            let indexed_nums: Vec<u64> =
                index.of_branch(branch).iter().map(|pr| pr.number).collect();
            let direct_nums: Vec<u64> = fixture
                .snapshot
                .of_branch(branch)
                .map(|pr| pr.number)
                .collect();
            assert_eq!(indexed_nums, direct_nums, "of_branch({branch})");
        }
    }

    #[test]
    fn zero_clone_board_comparators_match_without_read_times() {
        let mut fixture = fixture();
        fixture.snapshot.pull_requests =
            vec![pull_request("feature", "feature-oid", "OPEN", false)];
        fixture.snapshot.read = Some(crate::work::Read::new("me", NOW - 5_000));
        let base = fixture.board();

        // Identical except generated_at_unix_ms.
        let mut newer_gen = base.clone();
        newer_gen.generated_at_unix_ms += 1_000;
        assert!(base.same_except_generated_at(&newer_gen));
        assert!(base.same_without_read_times(&newer_gen));
        assert_eq!(base.without_read_times(), newer_gen.without_read_times());

        // Identical except read/scan timestamps.
        let mut newer_reads = newer_gen.clone();
        newer_reads.projects[0].scanned_at_unix_ms = Some(NOW + 500);
        if let Forge::Synced { at_unix_ms, .. } = &mut newer_reads.projects[0].forge {
            *at_unix_ms += 500;
        }
        if let Some(read) = newer_reads
            .items
            .iter_mut()
            .find_map(|item| item.pull_request.as_mut()?.read.as_mut())
        {
            read.at_unix_ms += 500;
            read.checks_at_unix_ms += 500;
        }
        assert!(!base.same_except_generated_at(&newer_reads));
        assert!(base.same_without_read_times(&newer_reads));
        assert_eq!(base.without_read_times(), newer_reads.without_read_times());

        // Different reader fingerprint must compare unequal even without read times.
        let mut other_reader = newer_reads.clone();
        if let Some(read) = other_reader
            .items
            .iter_mut()
            .find_map(|item| item.pull_request.as_mut()?.read.as_mut())
        {
            read.reader ^= 1;
        }
        assert!(!base.same_without_read_times(&other_reader));
        assert_ne!(base.without_read_times(), other_reader.without_read_times());

        // Content change on an item must compare unequal.
        let mut title_changed = base.clone();
        title_changed.items[0].project_name.push('!');
        assert!(!base.same_except_generated_at(&title_changed));
        assert!(!base.same_without_read_times(&title_changed));
    }

    #[test]
    #[ignore = "measurement benchmark for Work board scale at 1,400 worktrees and 400 PRs"]
    fn measure_board_assemble_and_compare_at_scale() {
        const WORKTREES: usize = 1_400;
        const EXTRA_BRANCHES: usize = 600;
        const PULL_REQUESTS: usize = 400;

        let mut local = scan::Local::default();
        local.scanned_at_unix_ms = NOW;
        local.root = Some(PathBuf::from("/repo"));
        local.base = Some(scan::Base {
            refname: "refs/remotes/origin/main".into(),
            oid: "main-oid".into(),
        });
        local.worktrees = Vec::with_capacity(WORKTREES);
        for i in 0..WORKTREES {
            let branch = format!("feat/wt-{i:04}");
            local.branch_names.insert(branch.clone());
            local
                .worktrees
                .push(worktree(&format!("/repo/wt-{i:04}"), Some(&branch), i == 0));
        }
        for i in 0..EXTRA_BRANCHES {
            let branch = format!("feat/extra-{i:04}");
            local.branch_names.insert(branch.clone());
            local.branches.insert(
                branch,
                scan::Branch {
                    oid: format!("extra-oid-{i:04}"),
                    committed_at_unix_ms: Some(NOW - 20 * HOUR),
                    comparison: Some(Comparison {
                        base: "origin/main".into(),
                        ahead: 1,
                        behind: 0,
                    }),
                },
            );
        }
        let mut prs = Vec::with_capacity(PULL_REQUESTS);
        for i in 0..PULL_REQUESTS {
            let branch = if i < 200 {
                format!("feat/wt-{:04}", i * 5)
            } else {
                format!("feat/extra-{:04}", i - 200)
            };
            let mut pr = pull_request(&branch, &format!("{branch}-oid"), "OPEN", false);
            pr.number = (i + 1) as u64;
            prs.push(pr);
        }
        let mut snap = snapshot(prs);
        snap.read = Some(crate::work::Read::new("me", NOW));

        // 1. Measure PR branch lookups: O(P) linear Snapshot::for_branch vs O(1) BranchIndex::for_branch.
        let linear_start = std::time::Instant::now();
        let mut linear_hits = 0usize;
        for _ in 0..5 {
            for wt in &local.worktrees {
                if let Some(b) = wt.branch.as_deref()
                    && snap
                        .for_branch(b, wt.head.as_ref().map(|h| h.oid.as_str()))
                        .is_some()
                {
                    linear_hits += 1;
                }
            }
            for (b, br) in &local.branches {
                if snap.for_branch(b, Some(&br.oid)).is_some() {
                    linear_hits += 1;
                }
            }
        }
        let linear_ms = linear_start.elapsed().as_secs_f64() * 1000.0;

        let indexed_start = std::time::Instant::now();
        let mut indexed_hits = 0usize;
        for _ in 0..5 {
            let index = snap.branch_index();
            for wt in &local.worktrees {
                if let Some(b) = wt.branch.as_deref()
                    && index
                        .for_branch(b, wt.head.as_ref().map(|h| h.oid.as_str()))
                        .is_some()
                {
                    indexed_hits += 1;
                }
            }
            for (b, br) in &local.branches {
                if index.for_branch(b, Some(&br.oid)).is_some() {
                    indexed_hits += 1;
                }
            }
        }
        let indexed_ms = indexed_start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(linear_hits, indexed_hits);

        // 2. Measure Board comparison: 3x full Board deep clones vs zero-clone comparators.
        let forge = Forge::Synced {
            at_unix_ms: NOW,
            error: None,
        };
        let pins = BTreeMap::new();
        let session_activity = HashMap::new();
        let sizes = Sizes::default();
        let tickets = BTreeMap::new();
        let view = ProjectView {
            repository: Path::new("/repo/.git"),
            name: "repo",
            local: Some(&local),
            scan_error: None,
            forge: &forge,
            snapshot: Some(&snap),
        };
        let context = Context {
            now_unix_ms: NOW,
            stale_after_days: 14,
            pins: &pins,
            session_activity: &session_activity,
            sizes: &sizes,
            sessions: &[],
            tickets: &tickets,
            linear_unavailable: None,
        };
        let board_a = assemble(&[view], &context);
        let mut board_b = board_a.clone();
        board_b.generated_at_unix_ms += 100;

        let clone_cmp_start = std::time::Instant::now();
        for _ in 0..20 {
            let same_wo = board_a.without_read_times() == board_b.without_read_times();
            let read_again = Board {
                generated_at_unix_ms: board_b.generated_at_unix_ms,
                ..board_a.clone()
            } != board_b;
            assert!(same_wo && !read_again);
        }
        let clone_cmp_ms = clone_cmp_start.elapsed().as_secs_f64() * 1000.0;

        let zero_cmp_start = std::time::Instant::now();
        for _ in 0..20 {
            let same_wo = board_a.same_without_read_times(&board_b);
            let read_again = !board_a.same_except_generated_at(&board_b);
            assert!(same_wo && !read_again);
        }
        let zero_cmp_ms = zero_cmp_start.elapsed().as_secs_f64() * 1000.0;

        eprintln!(
            "Work board scale ({WORKTREES} wt, {EXTRA_BRANCHES} branches, {PULL_REQUESTS} PRs, {} items):\n\
             - PR branch lookup x5: linear={linear_ms:.1}ms | BranchIndex={indexed_ms:.1}ms ({:.1}x)\n\
             - Publication::offer compare x20: 3x-clone={clone_cmp_ms:.1}ms | zero-clone={zero_cmp_ms:.1}ms ({:.1}x)",
            board_a.items.len(),
            linear_ms / indexed_ms,
            clone_cmp_ms / zero_cmp_ms,
        );
    }
}
