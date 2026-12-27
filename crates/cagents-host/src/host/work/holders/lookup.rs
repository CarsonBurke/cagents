//! Answers who holds a card: what conversations did to its pull request and
//! its branch, with what their sessions are doing now.

use super::{
    super::{
        super::{agent_execution, state::SharedHost},
        Handle, conversations, forge, scan,
        store::{Span, Worked},
    },
    touches,
};
use crate::{
    agent::{
        ActivityState,
        standing::{Evidence, Failure},
    },
    agent_execution::{
        HostedSession, Lineage,
        directory::{Member, Shown},
    },
    chat::Launch,
    github::PullRequest,
    github_identity::GitHubRepoKey,
    model::TerminalId,
    pull_request_signals::RepoKeyOrd,
    work::{
        Forge, Item, ItemKey, Relation, Scope,
        holders::{Contributor, Held, Holders, Standing},
        show::Occupant,
    },
    workspace_model::ModelProject,
};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap, hash_map::Entry},
    path::{Path, PathBuf},
    sync::Arc,
};

impl Handle {
    /// Who holds each card on the board of `scope`, as saved. It reads no
    /// transcript and asks nobody, but takes the host's lock.
    pub(in crate::host) fn held(
        &self,
        host: &SharedHost,
        scope: &Scope,
    ) -> Result<Holders, String> {
        let cards = self
            .contributors(host, scope)?
            .into_iter()
            .filter_map(|(card, contributors)| {
                let holder = contributors.into_iter().next()?;
                holder.relation.holds().then_some(Held {
                    project: card.project,
                    key: card.key,
                    holder,
                })
            })
            .collect::<Vec<_>>();
        super::lock(&self.0.holders.named).extend(cards.iter().map(|held| held.holder.session));
        Ok(Holders {
            cards,
            reading: self.0.holders.is_reading(),
            sent_back: self.sent_back(host, scope)?,
        })
    }

    /// Who holds each of `pull_requests` of `project`, as it is `known`, where
    /// that is beyond doubt: the holder itself opened it or pushed to its
    /// branch, on GitHub and by its full name, and is still in the
    /// conversation that did. One that only edited or committed there may be
    /// a reviewer trying something, and a branch of the same name may be a
    /// fork's.
    pub(in super::super) fn surely_held(
        &self,
        host: &SharedHost,
        project: &Path,
        known: &Known,
        pull_requests: &[&PullRequest],
    ) -> Result<Vec<Option<Lineage>>, String> {
        let common = crate::project_location::common_directory(project);
        let Some(project) = common.to_str() else {
            return Ok(vec![None; pull_requests.len()]);
        };
        let names = pull_requests
            .iter()
            .map(|pull_request| {
                let Some(head) = pull_request.head_repository_key() else {
                    return Names::default();
                };
                let branch = Some(pull_request.head_ref_name.as_str());
                Names::of(
                    project,
                    known,
                    Some(pull_request.number),
                    branch,
                    Some(&head),
                )
            })
            .collect::<Vec<_>>();
        let contributors = self.worked_on(host, names.iter())?;
        let targets = names
            .iter()
            .flat_map(|names| names.pull_request.iter().chain(&names.branch).cloned())
            .collect::<Vec<_>>();
        let worked = self
            .store(|store| store.work_on(&targets))
            .ok_or("What sessions worked on could not be read")?;
        names
            .iter()
            .zip(contributors)
            .zip(pull_requests)
            .map(|((names, contributors), pull_request)| {
                let Some(holder) = contributors
                    .first()
                    .filter(|holder| holder.relation.holds() && !holder.moved_on)
                else {
                    return Ok(None);
                };
                let local = touches::branch(project, &pull_request.head_ref_name);
                let (since, until) = names.window();
                for one in worked.iter().filter(|one| {
                    one.lineage == holder.lineage
                        && !one.left
                        && matches!(one.relation, Relation::Created | Relation::Pushed)
                }) {
                    if names.pull_request.contains(&one.target) {
                        return Ok(Some(holder.lineage));
                    }
                    if one.target != local && names.branch.contains(&one.target) {
                        let within = self
                            .store(|store| store.span_between(one.id, since, until))
                            .ok_or("What sessions worked on could not be read")?;
                        if within.is_some() {
                            return Ok(Some(holder.lineage));
                        }
                    }
                }
                Ok(None)
            })
            .collect()
    }

    /// Who worked on each card of `scope` that anyone did, those who made it
    /// first.
    pub(super) fn contributors(
        &self,
        host: &SharedHost,
        scope: &Scope,
    ) -> Result<Vec<(Card, Vec<Contributor>)>, String> {
        let (selected, known) = self.known(host, scope)?;
        let cards = self
            .assemble(host, &selected)
            .items
            .into_iter()
            .filter_map(|item| {
                let known = known.get(&item.project)?;
                Card::of(item, known)
            })
            .collect::<Vec<_>>();
        let contributors = self.worked_on(host, cards.iter().map(|card| &card.names))?;
        Ok(cards
            .into_iter()
            .zip(contributors)
            .filter(|(_, contributors)| !contributors.is_empty())
            .collect())
    }

    /// The open projects of `scope`, and what was last read of each, by its
    /// repository.
    pub(in super::super) fn known(
        &self,
        host: &SharedHost,
        scope: &Scope,
    ) -> Result<(Vec<ModelProject>, HashMap<PathBuf, Known>), String> {
        let (selected, shared) = self.trackable_projects(true, || self.resolve(host, scope))?;
        let known = selected
            .iter()
            .filter_map(|project| {
                let tracked = shared.projects.get(&project.repository)?;
                Some((
                    project.repository.clone(),
                    Known {
                        local: tracked.local.clone(),
                        forge: tracked.forge.clone(),
                        snapshot: tracked.snapshot.clone(),
                    },
                ))
            })
            .collect();
        Ok((selected, known))
    }

    /// Who worked on what each of `names` is, those who made it first.
    pub(super) fn worked_on<'a>(
        &self,
        host: &SharedHost,
        names: impl Iterator<Item = &'a Names> + Clone,
    ) -> Result<Vec<Vec<Contributor>>, String> {
        let targets = names
            .clone()
            .flat_map(|names| names.pull_request.iter().chain(&names.branch).cloned())
            .collect::<Vec<_>>();
        let worked = self
            .store(|store| store.work_on(&targets))
            .ok_or("What sessions worked on could not be read")?;
        if worked.is_empty() {
            return Ok(names.map(|_| Vec::new()).collect());
        }
        let mut by_name = HashMap::<&str, Vec<&Worked>>::new();
        for one in &worked {
            by_name.entry(&one.target).or_default().push(one);
        }
        // Outside what was done to a pull request's branch for it, a
        // conversation may have worked on the branch for another.
        let mut within = HashMap::new();
        for names in names.clone() {
            let (since, until) = names.window();
            for worked in named(&names.branch, &by_name) {
                let Span {
                    first_at_unix_ms: first,
                    last_at_unix_ms: last,
                    ..
                } = worked.span;
                if last > since && first <= until && (first <= since || last > until) {
                    let span = self
                        .store(|store| store.span_between(worked.id, since, until))
                        .ok_or("What sessions worked on could not be read")?;
                    within.insert((worked.id, since, until), span);
                }
            }
        }
        let sessions = Sessions::read(host, worked.iter().map(|one| one.lineage))?;
        Ok(names
            .map(|names| {
                shares(names, &by_name, &within)
                    .iter()
                    .map(|share| sessions.contributor(share))
                    .collect()
            })
            .collect())
    }
}

/// What was last read of a project.
pub(in super::super) struct Known {
    local: Option<Arc<scan::Local>>,
    pub(super) forge: Forge,
    pub(in super::super) snapshot: Option<Arc<forge::Snapshot>>,
}

impl Known {
    /// The pull requests GitHub lists for it.
    pub(in super::super) fn listed(&self) -> impl Iterator<Item = &PullRequest> {
        self.snapshot.iter().flat_map(|snapshot| {
            snapshot
                .pull_requests
                .iter()
                .chain(snapshot.others.values())
        })
    }

    /// The name of its default branch.
    fn default_branch(&self) -> Option<&str> {
        let refname = self.local.as_ref()?.base.as_ref()?.refname.as_str();
        refname.strip_prefix("refs/heads/").or_else(|| {
            let (_, branch) = refname.strip_prefix("refs/remotes/")?.split_once('/')?;
            Some(branch)
        })
    }
}

/// A card of the board.
pub(super) struct Card {
    project: PathBuf,
    pub(super) key: ItemKey,
    names: Names,
}

impl Card {
    /// `None` when a path isn't UTF-8, which nothing is saved under.
    fn of(item: Item, known: &Known) -> Option<Self> {
        if let ItemKey::Worktree(path) = &item.key {
            path.to_str()?;
        }
        let number = item
            .pull_request
            .as_ref()
            .map(|pull_request| pull_request.number);
        let head = known
            .listed()
            .find(|listed| Some(listed.number) == number)
            .and_then(|listed| listed.head_repository_key());
        let names = Names::of(
            crate::project_location::common_directory(&item.project).to_str()?,
            known,
            number,
            item.branch.as_deref(),
            head.as_ref(),
        );
        Some(Self {
            project: item.project,
            key: item.key,
            names,
        })
    }
}

/// The names that what was done to a pull request and its branch is saved
/// under.
#[derive(Default)]
pub(super) struct Names {
    pull_request: Vec<String>,
    branch: Vec<String>,
    /// What was done to the branch before this was for an earlier pull request
    /// from it,
    since_unix_ms: u64,
    /// and after this, into none or a later one.
    until_unix_ms: Option<u64>,
}

impl Names {
    /// The names of pull request `number`, whose head is in the repository
    /// `head`, and of its `branch`, in `project` as it is `known`.
    pub(super) fn of(
        project: &str,
        known: &Known,
        number: Option<u64>,
        branch: Option<&str>,
        head: Option<&GitHubRepoKey>,
    ) -> Self {
        let snapshot = known.snapshot.as_deref();
        let mut names = Self {
            pull_request: number
                .iter()
                .flat_map(|&number| {
                    [touches::numbered(project, number)]
                        .into_iter()
                        .chain(snapshot.map(|snapshot| {
                            touches::pull_request(&RepoKeyOrd::from(&snapshot.repository), number)
                        }))
                })
                .collect(),
            ..Self::default()
        };
        let Some(branch) = branch else {
            return names;
        };
        // A pull request whose head repository is unknown (such as one from a
        // deleted fork) cannot safely match a local branch or remote push by
        // branch name alone.
        if number.is_some() && head.is_none() {
            return names;
        }
        let remotes = snapshot
            .into_iter()
            .flat_map(|snapshot| snapshot.remotes.iter().chain([&snapshot.repository]))
            .collect::<Vec<_>>();
        let ours = |head: &GitHubRepoKey| remotes.iter().any(|remote| head.same_repository(remote));
        // The default branch is everyone's, and one of the same name in a
        // fork the project has no remote for is another branch.
        let default = known.default_branch() == Some(branch);
        if !default && head.is_none_or(ours) {
            names.branch.push(touches::branch(project, branch));
        }
        match head {
            // A push through an SSH alias names the alias, not the host.
            Some(head) => names.branch.extend(
                std::iter::once(head)
                    .chain(remotes.iter().copied().filter(|remote| {
                        !remote.same_repository(head)
                            && remote.owner.eq_ignore_ascii_case(&head.owner)
                            && remote.name.eq_ignore_ascii_case(&head.name)
                    }))
                    .map(|repository| touches::pushed(&RepoKeyOrd::from(repository), branch)),
            ),
            None if !default => names.branch.extend(
                remotes
                    .iter()
                    .map(|remote| touches::pushed(&RepoKeyOrd::from(*remote), branch)),
            ),
            None => {}
        }
        // Closed without being merged and opened again with the commits it had,
        // it is the same work. With any others it can be someone else's, even
        // on top of those.
        let head_oid = known
            .listed()
            .find(|this| Some(this.number) == number)
            .map(|this| this.head_ref_oid.as_str())
            .filter(|oid| !oid.is_empty());
        names.since_unix_ms = number
            .into_iter()
            .flat_map(|number| {
                known
                    .listed()
                    .filter(move |earlier| earlier.number < number)
            })
            .filter(|earlier| {
                earlier.head_ref_name == branch
                    && head.is_some_and(|repository| earlier.belongs_to_head(repository))
            })
            .filter(|earlier| {
                earlier.merged_at.is_some() || Some(earlier.head_ref_oid.as_str()) != head_oid
            })
            .filter_map(conversations::finished_at)
            .max()
            .unwrap_or_default();
        names
    }

    /// The names of pull request `number` of `repository`, which no open
    /// project is of, and of the branch it was opened from.
    pub(super) fn elsewhere(
        repository: &GitHubRepoKey,
        number: u64,
        head: Option<(&GitHubRepoKey, &str)>,
    ) -> Self {
        Self {
            pull_request: vec![touches::pull_request(&RepoKeyOrd::from(repository), number)],
            branch: head
                .map(|(head, branch)| touches::pushed(&RepoKeyOrd::from(head), branch))
                .into_iter()
                .collect(),
            ..Self::default()
        }
    }

    /// Of a pull request that merged or closed at `finished_at_unix_ms`:
    /// its branch may have been used again since.
    pub(super) fn until(self, finished_at_unix_ms: Option<u64>) -> Self {
        Self {
            until_unix_ms: finished_at_unix_ms,
            ..self
        }
    }

    /// What was done to the branch was for this after the first of these
    /// and up to the second.
    fn window(&self) -> (u64, u64) {
        (self.since_unix_ms, self.until_unix_ms.unwrap_or(u64::MAX))
    }
}

/// What part of a work, by its ID, was done in a window that it began before
/// or went on after.
type Within = HashMap<(i64, u64, u64), Option<Span>>;

/// What is saved under any of `names`.
fn named<'a>(
    names: &[String],
    by_name: &HashMap<&str, Vec<&'a Worked>>,
) -> impl Iterator<Item = &'a Worked> {
    names
        .iter()
        .filter_map(move |name| by_name.get(name.as_str()))
        .flatten()
        .copied()
}

/// What one lineage did to a pull request and its branch.
struct Share<'a> {
    /// The last of it. What holds the pull request counts before any other.
    last: &'a Worked,
    span: Span,
}

/// Everyone's share in what `names` is, whoever holds it first, from what is
/// saved by name.
fn shares<'a>(
    names: &Names,
    by_name: &HashMap<&str, Vec<&'a Worked>>,
    within: &Within,
) -> Vec<Share<'a>> {
    let (since, until) = names.window();
    let whole = named(&names.pull_request, by_name).map(|last| Share {
        last,
        span: last.span,
    });
    let part = named(&names.branch, by_name).filter_map(|last| {
        let span = match within.get(&(last.id, since, until)) {
            Some(span) => (*span)?,
            None if last.span.last_at_unix_ms > since && last.span.first_at_unix_ms <= until => {
                last.span
            }
            None => return None,
        };
        Some(Share { last, span })
    });
    let mut lineages = BTreeMap::<Lineage, Vec<Share<'a>>>::new();
    for share in whole.chain(part) {
        lineages.entry(share.last.lineage).or_default().push(share);
    }
    let mut shares = lineages
        .into_values()
        .filter_map(|mut work| {
            let holds = |share: &Share<'_>| share.last.relation.holds();
            if work.iter().any(holds) {
                work.retain(holds);
            }
            let first_at_unix_ms = work.iter().map(|share| share.span.first_at_unix_ms).min()?;
            let by_subagent = work.iter().all(|share| share.span.by_subagent);
            let mut share = work.into_iter().min_by_key(Share::rank)?;
            share.span.first_at_unix_ms = first_at_unix_ms;
            share.span.by_subagent = by_subagent;
            Some(share)
        })
        .collect::<Vec<_>>();
    shares.sort_by_key(Share::rank);
    shares
}

impl Share<'_> {
    /// Orders work so that the holder's comes first: who made it before who
    /// only looked at it or decided about it, then the latest. At the same
    /// moment the stronger relation counts, and then the conversation seen
    /// first: a fork repeats what its original did.
    fn rank(&self) -> impl Ord + use<> {
        let relation = self.last.relation;
        (
            !relation.holds(),
            Reverse(self.span.last_at_unix_ms),
            relation,
            self.last.row,
        )
    }
}

/// Sessions as they are now.
pub(in super::super) struct Sessions<'a> {
    host: &'a SharedHost,
    /// One per lineage: a live one, if there is one.
    members: HashMap<Lineage, Member>,
    /// What each session would be said to do if nothing it asked to save or
    /// schedule waited for the person, where something does.
    apart_from_request: HashMap<TerminalId, crate::agent::standing::Standing>,
    /// Agents of the lineages asked about that no window shows and this
    /// daemon isn't hosting, by the session each was last in: they finished
    /// before it started, say. Nobody put them away.
    ended: HashMap<Lineage, TerminalId>,
    /// Locates the chats that this daemon isn't hosting.
    saved: HashMap<TerminalId, Launch>,
}

impl<'a> Sessions<'a> {
    /// Reads every session there is, and what became of the agents of
    /// `lineages` that have none now. It takes the registry's lock.
    pub(in super::super) fn read(
        host: &'a SharedHost,
        lineages: impl IntoIterator<Item = Lineage>,
    ) -> Result<Self, String> {
        let (listed, mut saved) = agent_execution::sessions(host, true)?;
        let evidence = agent_execution::evidence(host)
            .into_iter()
            .collect::<HashMap<_, _>>();
        let apart_from_request = evidence
            .iter()
            .filter(|(_, evidence)| evidence.requesting)
            .map(|(session, evidence)| {
                let apart = Evidence {
                    requesting: false,
                    ..*evidence
                };
                (*session, apart.standing())
            })
            .collect();
        let mut members = HashMap::new();
        for mut member in listed {
            member.standing = evidence
                .get(&member.session.id)
                .map(|evidence| evidence.standing());
            match members.entry(member.session.lineage) {
                Entry::Vacant(entry) => {
                    entry.insert(member);
                }
                Entry::Occupied(mut entry) => {
                    if entry.get().exited && !member.exited {
                        entry.insert(member);
                    }
                }
            }
        }
        let unlisted = lineages
            .into_iter()
            .filter(|lineage| !members.contains_key(lineage))
            .collect::<BTreeSet<_>>();
        let mut ended = HashMap::new();
        if !unlisted.is_empty() {
            let registry = agent_execution::registry(host)?;
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            for lineage in unlisted {
                let Some(agent) = registry.agent_of_lineage(lineage)? else {
                    continue;
                };
                if registry.was_put_away(&agent)? {
                    continue;
                }
                let Some(session) = agent.session else {
                    continue;
                };
                ended.insert(lineage, session.id());
                if let HostedSession::Chat(session) = session {
                    saved.insert(session.id, session.launch);
                }
            }
        }
        Ok(Self {
            host,
            members,
            apart_from_request,
            ended,
            saved,
        })
    }

    /// Whether nobody can say what the live session of `lineage` does, such as
    /// a chat whose helper is lost: what failed there may still run, and takes
    /// no message.
    pub(in super::super) fn is_silent(&self, lineage: Lineage) -> bool {
        self.members
            .get(&lineage)
            .is_some_and(|member| !member.exited && member.session.state == ActivityState::Unknown)
    }

    /// What the newest session of `lineage` is doing.
    pub(in super::super) fn standing_of(&self, lineage: Lineage) -> Standing {
        match self.members.get(&lineage) {
            Some(member) => standing(member),
            None if self.ended.contains_key(&lineage) => Standing::Exited,
            None => Standing::Closed,
        }
    }

    /// [`Self::standing_of`] but for what it asked to save or schedule: that
    /// waits for the person, and the agent can be told more meanwhile.
    pub(in super::super) fn standing_apart_from_request(&self, lineage: Lineage) -> Standing {
        let asks = self.members.get(&lineage).and_then(|member| {
            let apart = *self.apart_from_request.get(&member.session.id)?;
            Some((member, apart))
        });
        match asks {
            Some((member, apart)) => standing(&Member {
                standing: Some(apart),
                ..member.clone()
            }),
            None => self.standing_of(lineage),
        }
    }

    /// The agent in `session`, which is in a card's worktree.
    pub(super) fn occupant(&self, session: TerminalId) -> Option<Occupant> {
        let member = self
            .members
            .values()
            .find(|member| member.session.id == session && !member.exited)?;
        Some(Occupant {
            session,
            lineage: member.session.lineage,
            provider: Some(member.session.provider?),
            title: member.session.title.clone(),
            state: standing(member),
        })
    }

    fn contributor(&self, share: &Share<'_>) -> Contributor {
        let Share {
            last,
            span:
                Span {
                    first_at_unix_ms,
                    last_at_unix_ms,
                    by_subagent,
                },
        } = *share;
        let member = self.members.get(&last.lineage);
        let ended = self.ended.get(&last.lineage).copied();
        let session = member
            .map(|member| member.session.id)
            .or(ended)
            .unwrap_or(last.session);
        let moved_on =
            agent_execution::conversation_id(self.host, session, self.saved.get(&session))
                .map_or(last.left, |now| now != last.conversation);
        let shown = member.filter(|_| !moved_on);
        Contributor {
            session,
            lineage: last.lineage,
            provider: shown
                .and_then(|member| member.session.provider)
                .or(last.provider),
            title: shown
                .and_then(|member| super::own_name(&member.session))
                .or_else(|| last.title.clone()),
            state: match member {
                Some(member) => standing(member),
                // A shell its agent has left.
                None if ended.is_some()
                    || agent_execution::live_session(self.host, session).is_some() =>
                {
                    Standing::Exited
                }
                None => Standing::Closed,
            },
            account: member
                .and_then(|member| member.account.as_ref())
                .map(|account| account.id.clone()),
            limit: member.and_then(|member| member.limit.clone()),
            cache: shown
                .filter(|member| !member.exited)
                .and_then(|member| member.cache),
            relation: last.relation,
            first_at_unix_ms,
            last_at_unix_ms,
            by_subagent,
            moved_on,
        }
    }
}

fn standing(member: &Member) -> Standing {
    // Whether it takes a message, which none without its program does, matters
    // more here than what ended it.
    if member.exited {
        return Standing::Exited;
    }
    match member.shown() {
        None => Standing::Unknown,
        Some(Shown::Exited) => Standing::Exited,
        Some(Shown::Limited) => Standing::Limited,
        Some(Shown::Failed(Failure::Failed)) => Standing::Failed,
        Some(Shown::Failed(Failure::Crashed)) => Standing::Crashed,
        Some(Shown::Failed(Failure::CutOff)) => Standing::CutOff,
        Some(Shown::Starting) => Standing::Starting,
        Some(Shown::Stopping) => Standing::Stopping,
        Some(Shown::Reported(activity)) => match activity {
            ActivityState::Working => Standing::Working,
            ActivityState::Idle => Standing::Idle,
            ActivityState::Waiting
            | ActivityState::Approval
            | ActivityState::Question
            | ActivityState::Plan => Standing::Waiting,
            ActivityState::Background => Standing::Background,
            ActivityState::LeftRunning => Standing::LeftRunning,
            ActivityState::Scheduled => Standing::Scheduled,
            ActivityState::Unknown => Standing::Unknown,
        },
    }
}
