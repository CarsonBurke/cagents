//! Answers directory reads from the live hosted sessions and the durable
//! delegation records. Reading confers no authority over any listed session.

mod hosted;
mod relayed;

use hosted::hosted_sessions;
#[cfg(test)]
pub(in crate::host) use hosted::tests::add_chat as fixture_chat;
pub(in crate::host) use hosted::{Live, everything_live, live_session, live_sessions};
pub(super) use relayed::relayed;

use super::{SharedHost, caller, continuation, registry};
use crate::chat::runtime::ProviderState;
use crate::host::{model::SessionDirectorySnapshot, unfinished::Known};
use crate::workspace_model::views::Scope as ViewScope;
use crate::{
    account::{UsageStatus, UsageWindow, info::RemainingWindow},
    agent::{
        ActivityState, Provider,
        standing::{Evidence, Failure, Standing},
    },
    agent_execution::{
        Authority, Lineage, Origin,
        directory::{
            ContextUsage, Delegation, Directory, Entry, Member, Members, Owner, Relation, Scope,
            SessionAccount, Sessions, Surface, UsageLimit,
        },
    },
    model::{ChannelId, TerminalId},
    project_location::{Placement, place_among},
    workspace_model::{ModelProject, NEW_CHAT, UNLABELLED_AGENTS, is_unnamed_chat},
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

/// A failure is context in a listing, not a diagnostic dump.
const FAILURE_BYTES: usize = 300;

/// Which sessions a listing returns.
pub(super) enum Wanted {
    Scope(Scope),
    /// Members of this channel, or of the caller's own when absent.
    Channel(Option<ChannelId>),
    /// Every session a phone lists: those that run, and the chats whose agent
    /// ended while a pane shows them. A message to one starts its agent again,
    /// so it is listed as one whose idle agent was let go is.
    Phone,
}

/// Sessions with the state a member view reports.
pub(super) struct Listing {
    pub(super) caller: Option<Member>,
    pub(super) sessions: Vec<Member>,
    /// What was served: a directory widened to `All`, or the caller's channel.
    pub(super) served: Wanted,
    /// The launch of each listed chat that only a saved pane holds, which
    /// locates its provider history.
    pub(super) saved: HashMap<TerminalId, crate::chat::Launch>,
    pub(super) placement: BTreeMap<TerminalId, crate::agent_execution::directory::PanePlacement>,
}

impl Listing {
    pub(super) fn members(&self) -> impl Iterator<Item = &Member> {
        self.caller.iter().chain(&self.sessions)
    }
}

pub(super) fn read(
    host: &SharedHost,
    authority: &Authority,
    scope: Scope,
) -> Result<Directory, String> {
    let listing = list(host, authority, Wanted::Scope(scope), false, false)?;
    let Wanted::Scope(scope) = listing.served else {
        unreachable!("a directory read serves a scope");
    };
    Ok(Directory {
        caller: listing.caller.map(|member| member.session),
        scope,
        sessions: listing
            .sessions
            .into_iter()
            .map(|member| member.session)
            .collect(),
    })
}

/// A directory read as members, with each session's usage limit and account.
pub(super) fn sessions(
    host: &SharedHost,
    authority: &Authority,
    scope: Scope,
) -> Result<Sessions, String> {
    let listing = list(host, authority, Wanted::Scope(scope), false, true)?;
    let Wanted::Scope(scope) = listing.served else {
        unreachable!("a directory read serves a scope");
    };
    Ok(Sessions {
        caller: listing.caller,
        scope,
        sessions: listing.sessions,
    })
}

pub(super) fn sessions_with_placement(
    host: &SharedHost,
    authority: &Authority,
    scope: Scope,
) -> Result<crate::agent_execution::directory::SessionsWithPlacement, String> {
    // Only `ls --all` asks for every project by name; a narrower request the
    // daemon widened still leaves prompt answerers out.
    let answerers = scope == Scope::All;
    sessions_with_answerers(host, authority, scope, answerers).map(|(listing, _)| listing)
}

/// The sessions in `scope` with their placement, leaving out those of
/// automations that answer permission prompts unless `answerers`; and how
/// many it left out.
fn sessions_with_answerers(
    host: &SharedHost,
    authority: &Authority,
    scope: Scope,
    answerers: bool,
) -> Result<
    (
        crate::agent_execution::directory::SessionsWithPlacement,
        u32,
    ),
    String,
> {
    let mut listing = list(host, authority, Wanted::Scope(scope), false, true)?;
    let left_out = if answerers {
        0
    } else {
        leave_out_prompt_answerers(host, &mut listing.sessions)?
    };
    let mut placement = std::mem::take(&mut listing.placement);
    placement.retain(|session, _| {
        listing
            .members()
            .any(|member| member.session.id == *session)
    });
    Ok((
        crate::agent_execution::directory::SessionsWithPlacement {
            context: listing_context(listing),
            placement,
        },
        left_out,
    ))
}

/// A session listing that says how many sessions of automations that answer
/// permission prompts it left out, and lists them too with `answerers`.
pub(super) fn listing_with_answerers(
    host: &SharedHost,
    authority: &Authority,
    listed: crate::agent_execution::directory::Listed,
    answerers: bool,
) -> Result<crate::agent_execution::directory::ListingWithAnswerers, String> {
    use crate::agent_execution::directory::{Listed, Listing, ListingWithAnswerers};
    let (listing, answerers_left_out) = match listed {
        Listed::Scope(scope) => {
            let (listing, left_out) = sessions_with_answerers(host, authority, scope, answerers)?;
            (Listing::Sessions(listing), left_out)
        }
        Listed::Channel(channel) => {
            let (members, left_out) = channel_with_answerers(host, authority, channel, answerers)?;
            (Listing::Members(members), left_out)
        }
    };
    Ok(ListingWithAnswerers {
        listing,
        answerers_left_out,
    })
}

pub(super) fn context(
    host: &SharedHost,
    authority: &Authority,
    scope: Scope,
    standing: bool,
) -> Result<crate::agent_execution::directory::Context, String> {
    list(host, authority, Wanted::Scope(scope), false, standing).map(listing_context)
}

/// The sessions a phone lists; see [`Wanted::Phone`].
pub(super) fn for_phone(host: &SharedHost, authority: &Authority) -> Result<Vec<Member>, String> {
    list(host, authority, Wanted::Phone, false, false).map(|listing| listing.sessions)
}

fn listing_context(listing: Listing) -> crate::agent_execution::directory::Context {
    let Wanted::Scope(scope) = listing.served else {
        unreachable!("a context read serves a scope");
    };
    let lineage_channel = listing
        .caller
        .as_ref()
        .and_then(|caller| caller.session.lineage_channel.clone());
    crate::agent_execution::directory::Context {
        sessions: Sessions {
            caller: listing.caller,
            scope,
            sessions: listing.sessions,
        },
        lineage_channel,
    }
}

/// The sessions in a channel, including chats whose provider exited.
pub(super) fn channel(
    host: &SharedHost,
    authority: &Authority,
    channel: Option<ChannelId>,
) -> Result<Members, String> {
    channel_with_answerers(host, authority, channel, false).map(|(members, _)| members)
}

/// [`channel`], leaving out the sessions of automations that answer
/// permission prompts unless `answerers`; and how many it left out.
fn channel_with_answerers(
    host: &SharedHost,
    authority: &Authority,
    channel: Option<ChannelId>,
    answerers: bool,
) -> Result<(Members, u32), String> {
    let mut listing = list(host, authority, Wanted::Channel(channel), true, true)?;
    let Wanted::Channel(Some(channel)) = listing.served else {
        unreachable!("a channel read serves one channel");
    };
    let left_out = if answerers {
        0
    } else {
        leave_out_prompt_answerers(host, &mut listing.sessions)?
    };
    // No provider is left to report the limit that stopped one that exited.
    if listing
        .caller
        .iter()
        .chain(&listing.sessions)
        .any(|member| member.exited)
    {
        let out_of_usage = continuation::chats_out_of_usage(host, super::now());
        let presentation = host.chat_presentation();
        for member in listing.caller.iter_mut().chain(&mut listing.sessions) {
            let id = member.session.id;
            if member.exited
                && let Some(provider) = member.session.provider
                && let Some(out) = out_of_usage.get(&id)
                && presentation
                    .handle(id)
                    .is_none_or(|handle| out.stops(&handle))
            {
                let limit = member.limit.insert(out_of_usage_limit(provider));
                if let Some(until) = out.until_ms {
                    until_it_goes_on(limit, until);
                }
            }
        }
    }
    // How recently each session worked is what a reader picking up a
    // channel's work needs first; it costs a file lookup per session, so only
    // the small channel listing pays for it.
    for member in listing.caller.iter_mut().chain(&mut listing.sessions) {
        let saved = listing.saved.get(&member.session.id);
        // A plain shell, though an agent may have left a conversation in it,
        // is not at work on one.
        if member.session.provider.is_none() {
            continue;
        }
        if let Some(modified) = super::transcript::source(host, member.session.id, false, saved)
            .ok()
            .and_then(|source| source.modified())
        {
            member.active_at = Some(
                member
                    .active_at
                    .map_or(modified, |live_at| live_at.max(modified)),
            );
        }
    }
    // Whoever worked most recently is likeliest the one to pick up from.
    listing
        .sessions
        .sort_by_key(|member| std::cmp::Reverse(member.active_at));
    Ok((
        Members {
            channel,
            caller: listing.caller,
            sessions: listing.sessions,
        },
        left_out,
    ))
}

/// Drops other sessions run by an automation that answers permission
/// prompts. Each quotes the requests of the sessions it answers for, so a
/// listing of the person's work shows them only when asked to. Returns how
/// many it dropped.
fn leave_out_prompt_answerers(
    host: &SharedHost,
    sessions: &mut Vec<Member>,
) -> Result<u32, String> {
    let answering = registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .only_prompt_answering_automations()?;
    let listed = sessions.len();
    sessions.retain(|member| {
        !member.session.delegation.as_ref().is_some_and(|delegation| {
            matches!(delegation.owner, Owner::Automation(id) if answering.contains(&id))
        })
    });
    Ok(u32::try_from(listed - sessions.len()).unwrap_or(u32::MAX))
}

#[cfg(test)]
thread_local! {
    static FULL_LISTINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn full_listing_count() -> usize {
    FULL_LISTINGS.get()
}

/// The listing behind every directory read. A view of individual members, as
/// of one channel or one session's history, also includes chats whose
/// provider exited, and names each session only by its own title: the
/// channel's title, a fallback elsewhere, would label every member alike.
/// With `standing`, each chat member also reports the account it runs on,
/// which costs a read of the account registry and cache. Every listing reports
/// the usage limit that stops a chat, and reads those only once one does. A
/// chat opened again since its limit is stopped by the wait saved for it.
pub(super) fn list(
    host: &SharedHost,
    authority: &Authority,
    wanted: Wanted,
    members: bool,
    standing: bool,
) -> Result<Listing, String> {
    #[cfg(test)]
    FULL_LISTINGS.set(FULL_LISTINGS.get() + 1);
    // Reading confers nothing, so a capability whose session has ended reads
    // as a caller outside cagents rather than failing the whole listing.
    let (caller_origin, caller) = caller(host, authority).unwrap_or((Origin::User, None));
    let now = super::now();
    let phone = matches!(wanted, Wanted::Phone);
    let mut live = hosted_sessions(host, members || phone);
    if phone {
        let presentation = host.chat_presentation();
        live.retain(|entry| !entry.exited || presentation.resumes_ended(entry.id));
    }
    use crate::agent_execution::directory::PanePlacement;
    let mut saved = HashMap::new();
    let mut placement = BTreeMap::new();
    let (
        model,
        agents,
        scopes,
        delegations,
        lineages,
        succession,
        channel_history,
        names,
        out_of_usage,
    ) = {
        let registry = registry(host)?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        registry.with_session_directory(|model| {
            if members {
                // A named channel's listing needs only that channel's panes.
                let only = match &wanted {
                    Wanted::Channel(Some(channel)) => Some(ViewScope::Channel(*channel)),
                    _ => None,
                };
                for (entry, launch) in saved_chats(&registry, &model, only.as_ref(), &live)? {
                    saved.insert(entry.id, launch);
                    live.push(entry);
                }
            }
            if phone {
                let mut unshown = HashSet::new();
                for entry in live.iter().filter(|entry| entry.exited) {
                    if registry.chat_placement(entry.id)?.panes.is_empty() {
                        unshown.insert(entry.id);
                    }
                }
                live.retain(|entry| !unshown.contains(&entry.id));
            }
            let lineages = registry.session_lineages(live.iter().map(|entry| entry.id))?;
            // Only the caller's lineage is followed: it is what an agent the
            // caller starts falls back to.
            let succession = match caller {
                Some(caller) => registry.lineage_succession(
                    lineages.get(&caller).copied().unwrap_or(Lineage(caller)),
                )?,
                None => Vec::new(),
            };
            let channel_history = registry.session_channels(&succession)?;
            // Only the agents a listing reports on are read: those hosting a
            // listed session or one of the caller's lineage.
            let agents = registry.agents_hosting(
                live.iter()
                    .map(|entry| entry.id)
                    .chain(succession.iter().copied()),
            )?;
            let mut delegations = BTreeMap::new();
            // Only a live session's delegation is listed, so only its latest run
            // is read.
            for agent in &agents {
                let Some(session) = &agent.session else {
                    continue;
                };
                if !live.iter().any(|entry| entry.id == session.id()) {
                    continue;
                }
                let latest = registry.latest_agent_run_state(agent.id)?;
                delegations.insert(
                    session.id(),
                    (
                        Delegation {
                            agent: agent.id,
                            owner: Owner::from(&agent.origin),
                            run: latest.map(|(run, _)| run),
                            run_state: latest.map(|(_, state)| state),
                        },
                        agent.placement.clone(),
                    ),
                );
            }
            let mut scopes = session_scopes(&model);
            // A general listing can locate a live successor through an older
            // pane. Member listings keep their exact rows for saved histories.
            if !members {
                for entry in &live {
                    if entry.surface != Surface::Chat || entry.exited {
                        continue;
                    }
                    let saved = registry.chat_placement(entry.id)?;
                    match saved.panes.len() {
                        0 if !delegations.contains_key(&entry.id) => {
                            placement.insert(entry.id, PanePlacement::Unshown);
                        }
                        2.. => {
                            placement.insert(entry.id, PanePlacement::Ambiguous);
                        }
                        _ => {}
                    }
                    if saved.predecessor && !saved.panes.is_empty() {
                        let mut showing = model.views.iter().filter(|view| {
                            view.panes.iter().any(|pane| saved.panes.contains(&pane.id))
                        });
                        if let Some(view) = showing.next() {
                            let scope = showing.next().is_none().then(|| view.scope.clone());
                            scopes.insert(entry.id, scope);
                        }
                    }
                }
            }
            let ids: Vec<_> = live.iter().map(|entry| entry.id).collect();
            let names = registry.saved_names_batch(&ids)?;
            let out_of_usage = continuation::out_of_usage(&registry, now)?;
            Ok((
                model,
                agents,
                scopes,
                delegations,
                lineages,
                succession,
                channel_history,
                names,
                out_of_usage,
            ))
        })?
    };
    // A chat's saved title may be the name Muse picked for it.
    for entry in &mut live {
        if let (Some(launch), Some(title)) = (saved.get(&entry.id), &entry.title)
            && let Some(title) = crate::agent::muse::instead_of_own_name(launch, title)
        {
            entry.title = Some(title).filter(|title| !is_unnamed_chat(title, launch.provider));
        }
    }
    let lineage = |id: TerminalId| lineages.get(&id).copied().unwrap_or(Lineage(id));
    // A plain shell is listed only where it matters: as the caller, or as the
    // session that owns a listed agent.
    live.retain(|entry| {
        entry.provider.is_some()
            || Some(entry.id) == caller
            || delegations
                .values()
                .any(|(delegation, _)| delegation.owner == Owner::Session(lineage(entry.id)))
    });
    let caller_owner = Owner::from(&caller_origin);
    let parent = caller
        .and_then(|caller| delegations.get(&caller))
        .and_then(|(delegation, _)| match delegation.owner {
            Owner::Session(parent) => Some(parent),
            Owner::User | Owner::Automation(_) => None,
        });

    let mut placements: HashMap<PathBuf, Placement> = HashMap::new();
    let mut place_cached = |directory: &PathBuf| -> (Option<PathBuf>, Option<PathBuf>) {
        let placement = placements
            .entry(directory.clone())
            .or_insert_with(|| place_among(directory, &model.projects));
        (placement.worktree.clone(), placement.project.clone())
    };
    let (served, wanted) = match wanted {
        Wanted::Channel(Some(channel)) if model.channel(channel).is_none() => {
            return Err(format!(
                "No channel {channel}; list them with `cagents channel list`"
            ));
        }
        // Resolved against the caller's own entry below.
        Wanted::Channel(channel) => (Wanted::Channel(channel), None),
        Wanted::Phone | Wanted::Scope(Scope::All) => (Wanted::Scope(Scope::All), None),
        Wanted::Scope(Scope::Containing(directory)) => match place_cached(&directory).1 {
            Some(project) => (
                Wanted::Scope(Scope::Project(project.clone())),
                Some(project),
            ),
            None => (Wanted::Scope(Scope::All), None),
        },
        Wanted::Scope(Scope::Project(path)) => {
            let project = if model.project(&path).is_some() {
                path
            } else if path.is_relative() {
                named(&model.projects, &path)?
            } else {
                place_cached(&path)
                    .1
                    .ok_or_else(|| format!("No open project contains {}", path.display()))?
            };
            (
                Wanted::Scope(Scope::Project(project.clone())),
                Some(project),
            )
        }
    };

    let view_scope = |id: TerminalId| {
        scopes
            .get(&id)
            .cloned()
            .unwrap_or_else(|| delegations.get(&id).map(|(_, scope)| scope.clone()))
    };
    let channel_of = |scope: &Option<crate::agent_execution::Placement>| match scope {
        Some(crate::agent_execution::Placement::Channel(id)) => Some(*id),
        _ => None,
    };
    let caller_channel = caller.and_then(|caller| channel_of(&view_scope(caller)));
    let lineage_channel = lineage_channel(&model, &agents, &scopes, &succession, &channel_history);
    let accounts = std::cell::OnceCell::new();
    let account_of = |chat: Option<&crate::chat::runtime::Handle>, provider| {
        accounts
            .get_or_init(|| super::account_info::Accounts::load(host, now))
            .as_ref()?
            .of(provider?, chat?)
    };
    let calibration = standing.then(|| host.services().prompt_cache());
    let mut me = None;
    let mut sessions = Vec::new();
    for live in live {
        let (worktree, project) = place_cached(&live.directory);
        let delegation = delegations
            .get(&live.id)
            .map(|(delegation, _)| delegation.clone());
        let view_scope = view_scope(live.id);
        let channel = channel_of(&view_scope);
        let relation = if Some(live.id) == caller {
            Relation::Myself
        } else if Some(lineage(live.id)) == parent {
            Relation::Parent
        } else if delegation
            .as_ref()
            .is_some_and(|delegation| delegation.owner == caller_owner)
        {
            Relation::Child
        } else {
            Relation::Peer
        };
        let related = relation != Relation::Peer;
        let channel_repository = channel
            .and_then(|id| model.channel(id))
            .map(|channel| channel.repository.clone());
        // A project's sessions are those working in it and those shown in its
        // channels: a moved pane can be shown in one project and work in
        // another.
        if !related
            && wanted.is_some()
            && project != wanted
            && channel_repository.as_ref() != wanted.as_ref()
        {
            placement.remove(&live.id);
            continue;
        }
        // The live state already counts it as a wait for permission.
        let (_, sandbox_request) = host
            .services()
            .sandbox_approvals()
            .directory_overlay(live.id, Some(&live.directory));
        let request = sandbox_request.or_else(|| {
            live.chat
                .as_ref()
                .filter(|_| !live.exited)
                .and_then(|chat| chat.request_summary(Some(&live.directory)))
        });
        let entry = Entry {
            id: live.id,
            surface: live.surface,
            channel,
            view_scope,
            channel_repository,
            lineage_channel: (Some(live.id) == caller)
                .then(|| lineage_channel.clone())
                .flatten(),
            provider: live.provider,
            // The name its tab has. A terminal agent without one is listed
            // by its channel's, except where that would name the caller's own
            // channel or every member of one alike, and last by its
            // terminal's title.
            title: names
                .get(&live.id)
                .and_then(|names| live.name(names))
                .or_else(|| (live.surface == Surface::Chat).then(|| NEW_CHAT.to_owned()))
                .or_else(|| {
                    channel
                        .filter(|channel| !members && Some(*channel) != caller_channel)
                        .and_then(|channel| model.channel(channel))
                        .map(|channel| channel.title.clone())
                })
                .or(live.terminal_title),
            state: live.state,
            directory: Some(live.directory),
            worktree,
            project_name: project
                .as_ref()
                .and_then(|project| model.project(project))
                .map(|project| project.name.clone()),
            project,
            delegation,
            relation,
            lineage: lineage(live.id),
        };
        let mut account = standing
            .then(|| account_of(live.chat.as_ref(), live.provider))
            .flatten();
        let out = out_of_usage.get(&lineage(live.id));
        let exited = live.exited && !phone;
        let running = live.provider.filter(|_| !exited);
        let finished_at = live.chat.as_ref().and_then(|chat| chat.finished_at());
        let mut limit = running.and_then(|provider| {
            stopping_limit(
                provider,
                live.chat.as_ref().is_some_and(|chat| chat.turn_accepted()),
                live.failure.as_deref(),
                finished_at,
                || {
                    account
                        .clone()
                        .or_else(|| account_of(live.chat.as_ref(), live.provider))
                },
                now,
            )
        });
        let mut stopped_at = finished_at;
        if limit.is_none()
            && let Some(((provider, out), chat)) = running.zip(out).zip(live.chat.as_ref())
            && out.stops(chat)
        {
            limit = Some(out_of_usage_limit(provider));
            stopped_at = Some(out.stopped_ms);
        }
        if let Some((limit, until)) = limit.as_mut().zip(out.and_then(|out| out.until_ms)) {
            until_it_goes_on(limit, until);
        }
        // Allowance read before the provider refused a turn is no basis for a
        // plan: the refusal is newer evidence.
        if limit.is_some()
            && let Some(account) = account.as_mut()
            && account.status != Some(UsageStatus::Limited)
            && account
                .observed_at
                .zip(stopped_at)
                .is_none_or(|(observed, failed)| observed <= failed)
        {
            account.stale = true;
        }
        let (requested_at, cache) =
            match live.chat.as_ref() {
                Some(chat) => {
                    let (activity, context_tokens) = chat.prompt_cache();
                    let requested_at = activity.requested_at;
                    let cache = calibration.as_ref().zip(live.provider).and_then(
                        |(calibration, provider)| {
                            calibration.estimate(
                                provider,
                                chat.active_model()
                                    .1
                                    .as_ref()
                                    .map(|model| model.id.as_str()),
                                account.as_ref(),
                                activity,
                                context_tokens,
                            )
                        },
                    );
                    (requested_at, cache)
                }
                None => (None, None),
            };
        let active_at = live_active_at(
            live.active_at,
            live.chat.as_ref(),
            finished_at,
            stopped_at,
            requested_at,
        );
        let member = Member {
            session: entry,
            exited,
            limit,
            account,
            cache,
            context: live
                .chat
                .as_ref()
                .filter(|_| standing)
                .and_then(|chat| ContextUsage::from_usage(&chat.usage())),
            request,
            failure: live.failure.map(|failure| {
                let mut failure = match live.provider {
                    Some(provider) => {
                        crate::chat::failure::standing_summary(provider, &failure).into_owned()
                    }
                    None => failure,
                };
                if crate::agent_execution::truncate(&mut failure, FAILURE_BYTES) {
                    failure.push('…');
                }
                failure
            }),
            active_at,
            background: live.background,
            standing: None,
        };
        if relation == Relation::Myself {
            me = Some(member);
        } else {
            sessions.push(member);
        }
    }
    let served = match served {
        Wanted::Channel(channel) => {
            let channel = channel
                .or_else(|| me.as_ref().and_then(|me: &Member| me.session.channel))
                .ok_or(
                    "This caller is not in a channel; name one with --channel CHANNEL, \
                     from `cagents channel list`",
                )?;
            sessions.retain(|member| member.session.channel == Some(channel));
            if me
                .as_ref()
                .is_some_and(|me| me.session.channel != Some(channel))
            {
                me = None;
            }
            Wanted::Channel(Some(channel))
        }
        served => served,
    };
    sessions.sort_by_cached_key(|Member { session: entry, .. }| {
        (
            match entry.relation {
                Relation::Parent => 0,
                Relation::Child => 1,
                Relation::Myself | Relation::Peer => 2,
            },
            match entry.state {
                ActivityState::Waiting
                | ActivityState::Approval
                | ActivityState::Question
                | ActivityState::Plan => 0,
                ActivityState::Working => 1,
                ActivityState::Background
                | ActivityState::LeftRunning
                | ActivityState::Scheduled => 2,
                ActivityState::Idle => 3,
                ActivityState::Unknown => 4,
            },
            // Sessions outside every open project come after those in one.
            entry.project_name.is_none(),
            entry.project_name.clone(),
            entry.title.is_none(),
            entry.title.clone(),
        )
    });
    let listed = me
        .iter()
        .chain(&sessions)
        .map(|member| member.session.id)
        .collect::<HashSet<_>>();
    saved.retain(|id, _| listed.contains(id));
    if let Some(calibration) = &calibration {
        calibration.save();
    }
    Ok(Listing {
        caller: me,
        sessions,
        served,
        saved,
        placement,
    })
}

/// When a hosted session was last observed active, in Unix milliseconds, from
/// in-memory runtime state alone (no filesystem reads).
fn live_active_at(
    terminal_active_at: Option<u64>,
    chat: Option<&crate::chat::runtime::Handle>,
    finished_at: Option<u64>,
    stopped_at: Option<u64>,
    requested_at: Option<u64>,
) -> Option<u64> {
    let latest = chat.map(crate::chat::runtime::Handle::latest);
    [
        terminal_active_at,
        finished_at,
        stopped_at,
        requested_at,
        latest.as_ref().and_then(|latest| latest.finished_at),
        latest.as_ref().and_then(|latest| latest.started_at),
    ]
    .into_iter()
    .flatten()
    .max()
}

/// The open project called `name`, ignoring case. Names are not unique, so a
/// name two projects share is refused with their paths.
pub(in crate::host) fn named(projects: &[ModelProject], name: &Path) -> Result<PathBuf, String> {
    let wanted = name.to_string_lossy();
    let matches: Vec<_> = projects
        .iter()
        .filter(|project| project.name.eq_ignore_ascii_case(&wanted))
        .collect();
    match matches.as_slice() {
        [project] => Ok(project.repository.clone()),
        [] => Err(format!("No open project is named {wanted}")),
        projects => Err(format!(
            "{} open projects are named {wanted}; pass one's path: {}",
            projects.len(),
            projects
                .iter()
                .map(|project| {
                    crate::workspace_model::primary_checkout(&project.repository)
                        .display()
                        .to_string()
                })
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Chats a pane still shows that this daemon is not hosting, such as one
/// saved before a restart that no window has reopened yet, with the launch
/// that locates each one's history. Its provider is not running, but its
/// conversation is still a member of its view and stays readable. With
/// `only`, just that view's panes are read.
fn saved_chats(
    registry: &crate::host::model::Registry,
    model: &SessionDirectorySnapshot,
    only: Option<&ViewScope>,
    hosted: &[Live],
) -> Result<Vec<(Live, crate::chat::Launch)>, String> {
    let hosted = hosted.iter().map(|live| live.id).collect::<HashSet<_>>();
    let mut saved: BTreeMap<TerminalId, (Live, crate::chat::Launch)> = BTreeMap::new();
    let views = model
        .views
        .iter()
        .filter(|view| only.is_none_or(|scope| view.scope == *scope));
    // Only an unhosted chat's descriptor is read: it holds the launch.
    let unhosted = views.flat_map(|view| &view.panes).filter(|pane| {
        pane.chat
            && pane
                .session
                .is_some_and(|session| !hosted.contains(&session))
    });
    for member in unhosted {
        let Some(pane) = registry.saved_pane(member.id)? else {
            continue;
        };
        let crate::model::CardKind::Chat(session) = &pane.kind else {
            continue;
        };
        if session.is_unstarted() {
            continue;
        }
        saved.entry(session.id).or_insert_with(|| {
            let live = Live {
                id: session.id,
                surface: Surface::Chat,
                provider: Some(session.launch.provider),
                title: Some(pane.title.clone()).filter(|title| {
                    !is_unnamed_chat(title, session.launch.provider)
                        && !UNLABELLED_AGENTS.contains(&title.trim())
                }),
                terminal_title: None,
                state: ActivityState::Idle,
                background: None,
                hook_work_expires_at: None,
                directory: session.launch.recipe.working_directory.clone(),
                exited: true,
                failure: None,
                active_at: None,
                chat: None,
            };
            (live, session.launch.clone())
        });
    }
    Ok(saved.into_values().collect())
}

/// What every agent is doing, by everything the daemon knows of it: each one
/// hosted, and of the chats no process is left of, those that something
/// stopped. A plain shell is no agent, and has no entry.
pub(super) fn standings(host: &SharedHost) -> Vec<(TerminalId, Standing)> {
    judged(evidence(host))
}

/// What each agent of `live` is doing, as [`standings`] says it.
pub(in crate::host) fn standings_of(
    host: &SharedHost,
    live: &[Live],
) -> Vec<(TerminalId, Standing)> {
    judged(evidence_of(host, live, false))
}

fn judged(agents: Vec<(TerminalId, Evidence)>) -> Vec<(TerminalId, Standing)> {
    agents
        .into_iter()
        .map(|(session, evidence)| (session, evidence.standing()))
        .collect()
}

/// What [`standings`] judges each agent by.
pub(super) fn evidence(host: &SharedHost) -> Vec<(TerminalId, Evidence)> {
    evidence_of(host, &hosted_sessions(host, true), true)
}

/// What is known of each agent of `live`. With `others`, for a `live` that is
/// everything hosted, also of the chats no process is left of that something
/// stopped.
fn evidence_of(host: &SharedHost, live: &[Live], others: bool) -> Vec<(TerminalId, Evidence)> {
    let now = super::now();
    let recorded = host
        .services()
        .unfinished()
        .map(|unfinished| unfinished.known());
    let out_of_usage = continuation::chats_out_of_usage(host, now);
    // Read only once a provider reports a limit.
    let accounts = std::cell::OnceCell::new();
    let requests = undecided_requests(host);
    let mut agents: Vec<_> = live
        .iter()
        .filter_map(|entry| {
            let provider = entry.provider?;
            let evidence = match &entry.chat {
                Some(handle) => {
                    let limited = out_of_usage
                        .get(&entry.id)
                        .is_some_and(|out| out.stops(handle))
                        || !entry.exited
                            && chat_limit(
                                provider,
                                handle,
                                || {
                                    accounts
                                        .get_or_init(|| {
                                            super::account_info::Accounts::load(host, now)
                                        })
                                        .as_ref()
                                        .and_then(|accounts| accounts.of(provider, handle))
                                },
                                now,
                            )
                            .is_some();
                    let known = recorded.as_ref().map_or_else(
                        // With no record kept, what its provider said is all
                        // that is known of a failure. Losing touch with it
                        // is none.
                        || Known {
                            failure: (entry.failure.is_some() && !handle.is_out_of_reach())
                                .then_some(Failure::Failed),
                            stopped: None,
                        },
                        |recorded| recorded.get(&entry.id).copied().unwrap_or_default(),
                    );
                    chat_evidence(entry, handle, known, limited)
                }
                None => Evidence {
                    activity: Some(entry.state),
                    ..Evidence::default()
                },
            };
            // What it asked to save or schedule waits on, whatever its
            // provider went on to do, for as long as it can hear the answer.
            let ended = entry.exited || evidence.ended;
            let evidence = Evidence {
                requesting: !ended && requests.contains_key(&entry.id),
                ..evidence
            };
            Some((entry.id, evidence))
        })
        .collect();
    if !others {
        return agents;
    }
    let mut gone: BTreeMap<TerminalId, Evidence> = BTreeMap::new();
    for (chat, known) in recorded.into_iter().flatten() {
        if known.failure.is_some() {
            gone.entry(chat).or_default().failure = known.failure;
        }
    }
    for chat in out_of_usage.into_keys() {
        gone.entry(chat).or_default().limited = true;
    }
    for entry in live {
        gone.remove(&entry.id);
    }
    agents.extend(gone.into_iter().map(|(chat, evidence)| {
        let evidence = Evidence {
            ended: true,
            ..evidence
        };
        (chat, evidence)
    }));
    agents
}

/// The hosted agents the tray counts, each as its row in the window counts it.
pub(in crate::host) fn tally(host: &SharedHost) -> crate::tray::AgentTally {
    let mut tally = crate::tray::AgentTally::default();
    for (_, standing) in standings_of(host, &hosted_sessions(host, true)) {
        match standing {
            Standing::Working | Standing::Stopping => tally.working += 1,
            Standing::Limited => tally.limited += 1,
            standing if standing.waits_on_user() => tally.waiting += 1,
            _ => {}
        }
    }
    tally
}

fn chat_evidence(
    entry: &Live,
    handle: &crate::chat::runtime::Handle,
    known: Known,
    limited: bool,
) -> Evidence {
    use crate::agent_execution::State;
    let ended = entry.exited || handle.is_read_only_history();
    let out_of_reach = !ended && handle.is_out_of_reach();
    let turn = handle.turn_generation();
    // One that has not come up reports itself idle all the same. One taken
    // down again before its first turn, as after a while of nothing to do, is
    // not ready either.
    let coming_up = !ended
        && turn == 0
        && !handle.is_ready()
        && !out_of_reach
        && handle.provider_state() == ProviderState::Running
        && !handle.is_ending();
    let start_failed = coming_up && entry.failure.is_some();
    Evidence {
        activity: (!ended).then_some(entry.state),
        requesting: false,
        failure: known.failure.or(start_failed.then_some(Failure::Failed)),
        limited,
        // A subagent works on after the turn that was stopped.
        stopping: known.stopped == Some(turn) && handle.parent_activity() == Some(State::Running),
        starting: coming_up && !start_failed,
        out_of_reach,
        ended,
    }
}

/// What the conversation of each session asked to save or schedule that nobody
/// has decided. A listing stands without it.
pub(super) fn undecided_requests(host: &SharedHost) -> HashMap<TerminalId, String> {
    registry(host)
        .and_then(|registry| {
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .undecided_requests()
        })
        .unwrap_or_else(|error| {
            tracing::debug!(%error, "cannot read what agents asked to save");
            HashMap::new()
        })
}

/// The usage limit that stops a conversation now: the one its provider last
/// reported, dated and lifted by the readings of the account it runs on.
/// `account` is asked for only when the provider did report a limit, since
/// reading accounts touches the registry and the usage cache.
pub(in crate::host) fn chat_limit(
    provider: Provider,
    handle: &crate::chat::runtime::Handle,
    account: impl FnOnce() -> Option<SessionAccount>,
    now_ms: u64,
) -> Option<UsageLimit> {
    let account = || {
        let account = account()?;
        Some(if provider == Provider::Antigravity {
            on_antigravity_pool(account, running_model(handle).as_deref())
        } else {
            account
        })
    };
    stopping_limit(
        provider,
        handle.turn_accepted(),
        handle.failure().as_deref(),
        handle.finished_at(),
        account,
        now_ms,
    )
}

/// The model `handle`'s conversation runs on, where one was chosen or reported.
pub(in crate::host) fn running_model(handle: &crate::chat::runtime::Handle) -> Option<String> {
    handle
        .local_model_settings()
        .map(|(model, _)| model)
        .unwrap_or_else(|| handle.snapshot(None)?.selected_model)
}

/// An Antigravity account as a conversation on `model` finds it. Each pool of
/// models has allowances of its own, while the account counts as usable for as
/// long as any of them has some left. Where the pool can't be told, no window
/// dates a limit, and only an account with nothing spent lifts one.
pub(in crate::host) fn on_antigravity_pool(
    mut account: SessionAccount,
    model: Option<&str>,
) -> SessionAccount {
    let spent = |account: &SessionAccount| {
        account
            .remaining
            .iter()
            .any(|window| window.remaining_fraction <= 0.0)
    };
    let any_spent = spent(&account);
    crate::account::routing::keep_antigravity_pool(model, &mut account.remaining);
    let out = if account.remaining.is_empty() {
        any_spent
    } else {
        spent(&account)
    };
    account.ordinary_usage_allowed = None;
    if out {
        account.status = Some(UsageStatus::Limited);
    }
    account
}

/// The usage limit that stops a conversation whose provider last reported
/// `failure`. Once its own next turn is accepted (`turn_accepted`), no limit
/// stops it, whatever failure is still on record.
/// Background children working on do not count: they keep a refused
/// conversation looking busy without its taking a prompt.
fn stopping_limit(
    provider: Provider,
    turn_accepted: bool,
    failure: Option<&str>,
    failed_at: Option<u64>,
    account: impl FnOnce() -> Option<SessionAccount>,
    now_ms: u64,
) -> Option<UsageLimit> {
    if turn_accepted {
        return None;
    }
    let failure = failure?;
    usage_limit(provider, failure, failed_at, None, now_ms)?;
    usage_limit(provider, failure, failed_at, account().as_ref(), now_ms)
}

/// The usage limit of a conversation opened again since, whose process reports
/// none. Which of the account's limits it was isn't saved.
fn out_of_usage_limit(provider: Provider) -> UsageLimit {
    UsageLimit {
        summary: crate::chat::failure::summary(provider, "usage limit reached").into_owned(),
        reset: None,
        resets_at: None,
    }
}

/// Dates `limit` by when its conversation goes on by itself, `until_ms`,
/// rather than by when the account it ran out on is back.
pub(in crate::host) fn until_it_goes_on(limit: &mut UsageLimit, until_ms: u64) {
    let until = i64::try_from(until_ms.div_ceil(1000)).ok();
    if limit.resets_at != until {
        // The provider's words are of the other time.
        limit.reset = None;
        limit.resets_at = until;
    }
}

/// The usage limit a provider's reported `failure` names, while it holds.
///
/// The provider's message says which limit and, in its own words, when it
/// resets. The account's usage readings supply the reset as a time: the
/// latest reset among its exhausted windows that falls after the failure,
/// since the account is out until all of them have reset, and a reset
/// before the failure cannot be the one that ends it. The limit no longer
/// holds once that reset passes, or once a reading taken after the failure
/// shows the account with allowance again, even though the failure itself
/// stays until the next turn starts. That reading is newer evidence than the
/// failure however old it grows, and outranks the windows' dates, since a
/// provider can permit usage with a window used up. A provider that counts
/// down to the reset dates it itself, from the failure. `failed_at` is when
/// the turn that reported it finished, in Unix milliseconds, where known.
pub(in crate::host) fn usage_limit(
    provider: Provider,
    failure: &str,
    failed_at: Option<u64>,
    account: Option<&SessionAccount>,
    now_ms: u64,
) -> Option<UsageLimit> {
    let failure = crate::chat::failure::Failure::parse(provider, failure)?;
    if failure.kind != crate::chat::failure::FailureKind::AccountLimit {
        return None;
    }
    let summary = failure.without_reset().to_owned();
    // Listings read these words for as long as the limit holds. What only
    // counted down from the failure is kept as the moment it named.
    let (reset, counted_down_to) = match failure.reset {
        Some(reset) if crate::chat::failure::counts_down(&reset) => (
            None,
            failed_at
                .zip(crate::chat::failure::countdown(&reset))
                .and_then(|(failed, left)| {
                    i64::try_from((failed / 1000).checked_add(left.as_secs())?).ok()
                }),
        ),
        reset => (reset, None),
    };
    let after_failure = |at_ms: u64| failed_at.is_none_or(|failed| at_ms > failed);
    // A window used up until after the failure that bears on it. One whose
    // reset has since passed still counts: that reset is what ends the limit.
    // A window scoped to one model, of any span, bears on it only when the
    // provider named that model: one model's allowance running out leaves
    // the others usable.
    let spent_past_failure = |remaining: &&RemainingWindow| {
        let window = &remaining.window;
        remaining.remaining_fraction <= 0.0
            && bears_on(&summary, window.kind, scope(provider, window))
            && window
                .resets_at
                .is_some_and(|at| at >= 0 && after_failure((at as u64).saturating_mul(1000)))
    };
    let spent = || {
        account
            .into_iter()
            .flat_map(|account| account.remaining.iter())
            .filter(spent_past_failure)
    };
    let spent_until = spent().filter_map(|window| window.window.resets_at).max();
    let model_spent = spent().any(|window| scope(provider, &window.window).is_some());
    let limit = UsageLimit {
        summary,
        reset,
        // A countdown is of the very limit that refused the turn. A spent
        // window may be of other models.
        resets_at: counted_down_to.or(spent_until),
    };
    if limit.has_reset(now_ms) {
        return None;
    }
    // A reading taken after the failure is newer evidence than it, however
    // old that reading has since grown. It lifts the limit when the provider
    // says the account may be used as usual, or else when it shows allowance
    // and no window spent past the failure. Either way the spent window of a
    // model the failure named still holds it: it leaves the account's status,
    // and Codex's permission, untouched, yet stops a conversation on that model.
    let recovered = failed_at.is_some()
        && !model_spent
        && account.is_some_and(|account| {
            account.observed_at.is_some_and(after_failure)
                && account.ordinary_usage_allowed.unwrap_or(
                    spent_until.is_none()
                        && matches!(account.status, Some(UsageStatus::Ok | UsageStatus::Warning)),
                )
        });
    (!recovered).then_some(limit)
}

/// The model, bucket or surface a provider scoped a window to, read from
/// what it reported rather than from how the label reads.
fn scope(provider: Provider, window: &UsageWindow) -> Option<&str> {
    match provider {
        Provider::Claude => crate::account::claude::window_scope(window),
        Provider::Codex => crate::account::codex::window_scope(window),
        Provider::Omp
        | Provider::Antigravity
        | Provider::Muse
        | Provider::OpenCode
        | Provider::Vibe => None,
    }
}

/// Whether a window bears on a limit: one scoped to a model bears on it only
/// when the limit's summary names that model, as "Claude Opus limit reached"
/// names the Opus weekly window. An account-wide window bears on an unnamed
/// limit or one naming its own window kind, so a spent session window does not
/// date a weekly limit refusal. A pool window without a separate model scope
/// (Antigravity's `WindowKind::Scoped` pools, already narrowed to the model's
/// pool) bears on either kind.
fn bears_on(summary: &str, kind: crate::account::WindowKind, scope: Option<&str>) -> bool {
    if let Some(scope) = scope {
        return summary.to_lowercase().contains(&scope.to_lowercase());
    }
    match crate::chat::failure::named_limit(summary) {
        Some("session") => matches!(
            kind,
            crate::account::WindowKind::Session | crate::account::WindowKind::Scoped
        ),
        Some("weekly") => matches!(
            kind,
            crate::account::WindowKind::Weekly | crate::account::WindowKind::Scoped
        ),
        _ => true,
    }
}

/// The channel the latest session of a lineage belonged to, `succession`
/// listing its sessions newest first and `agents` holding the agents that
/// host them. A managed agent's own placement is its membership; any other
/// session belongs where exactly one channel shows it. Missing or ambiguous
/// panes retain the session's last recorded channel.
fn lineage_channel(
    model: &SessionDirectorySnapshot,
    agents: &[crate::agent_execution::Agent],
    scopes: &BTreeMap<TerminalId, Option<crate::agent_execution::Placement>>,
    succession: &[TerminalId],
    history: &BTreeMap<TerminalId, crate::agent_execution::directory::ChannelHome>,
) -> Option<crate::agent_execution::directory::ChannelHome> {
    succession.iter().find_map(|session| {
        let placed = agents
            .iter()
            .filter(|agent| !agent.closed)
            .find(|agent| {
                agent
                    .session
                    .as_ref()
                    .is_some_and(|hosted| hosted.id() == *session)
            })
            .and_then(|agent| agent.channel());
        let shown = match scopes.get(session) {
            Some(Some(crate::agent_execution::Placement::Channel(channel))) => Some(*channel),
            _ => None,
        };
        let channel = placed
            .or(shown)
            .or_else(|| history.get(session).map(|home| home.id))?;
        let channel = model.channel(channel)?;
        Some(crate::agent_execution::directory::ChannelHome {
            id: channel.id,
            repository: channel.repository.clone(),
        })
    })
}

/// The channel `lineage` last belonged to, which `agent spawn` starts agents
/// in where the caller's own view is missing or ambiguous.
pub(in crate::host) fn lineage_home(
    host: &SharedHost,
    lineage: Lineage,
) -> Result<Option<crate::agent_execution::directory::ChannelHome>, String> {
    let registry = registry(host)?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    registry.with_session_directory(|model| {
        let succession = registry.lineage_succession(lineage)?;
        let history = registry.session_channels(&succession)?;
        let agents = registry.agents_hosting(succession.iter().copied())?;
        let scopes = session_scopes(&model);
        Ok(lineage_channel(
            &model,
            &agents,
            &scopes,
            &succession,
            &history,
        ))
    })
}

/// Only exact live pane membership supplies a view. Multiple distinct views
/// are ambiguous; neither cwd nor window focus chooses one of them.
fn session_scopes(
    model: &SessionDirectorySnapshot,
) -> BTreeMap<TerminalId, Option<crate::agent_execution::Placement>> {
    let mut scopes: BTreeMap<TerminalId, Option<crate::agent_execution::Placement>> =
        BTreeMap::new();
    for view in &model.views {
        for pane in &view.panes {
            let Some(id) = pane.session else {
                continue;
            };
            scopes
                .entry(id)
                .and_modify(|known| {
                    if known.as_ref() != Some(&view.scope) {
                        *known = None;
                    }
                })
                .or_insert_with(|| Some(view.scope.clone()));
        }
    }
    scopes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_two_projects_share_is_refused_with_their_folders() {
        let project = |repository: &str, ordinal| ModelProject {
            kind: Default::default(),
            repository: repository.into(),
            name: "app".into(),
            ordinal,
        };
        let projects = [project("/a/app/.git", 1), project("/b/app/.git", 2)];
        assert_eq!(
            named(&projects, Path::new("App")).unwrap_err(),
            "2 open projects are named App; pass one's path: /a/app, /b/app"
        );
    }

    /// An account as [`super::super::account_info::Accounts::of`] reports
    /// it at `now`: windows, staleness and all, from one usage reading.
    fn account_reading(
        status: crate::account::UsageStatus,
        observed_at: u64,
        windows: &[(&str, crate::account::WindowKind, f32, i64)],
        now: u64,
    ) -> SessionAccount {
        use crate::account::{UsageSnapshot, UsageSource, UsageWindow, info::RemainingWindow};
        let usage = UsageSnapshot {
            resets: Vec::new(),
            windows: windows
                .iter()
                .map(|(label, kind, used, resets_at)| UsageWindow {
                    // Keyed as both providers key a scoped window.
                    key: label
                        .split_once(" · ")
                        .map_or_else(|| (*label).into(), |(_, scope)| format!("scoped:{scope}")),
                    kind: *kind,
                    label: (*label).into(),
                    used: *used,
                    resets_at: Some(*resets_at),
                    span_secs: None,
                    binding: false,
                })
                .collect(),
            credits: None,
            status,
            ordinary_usage_allowed: None,
            observed_at,
            source: UsageSource::Live,
            plan: None,
            codex_partial_observations: Default::default(),
            codex_plan_observed_at: None,
            plan_display_name: None,
            rate_limit_tier: None,
            detail: None,
            resets_unread: None,
            key_setting: None,
            off_plan: false,
            shell_key: None,
        };
        let remaining = RemainingWindow::of(&usage, now);
        SessionAccount {
            id: "claude/system".parse().unwrap(),
            label: None,
            status: Some(status),
            stale: RemainingWindow::stale(&usage, &remaining, now),
            remaining,
            observed_at: Some(observed_at),
            ordinary_usage_allowed: None,
        }
    }

    #[test]
    fn a_usage_limit_is_dated_by_its_exhausted_window_until_that_window_resets() {
        use crate::account::{UsageStatus, WindowKind};
        let failure = "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)";
        // The turn failed at 1,000,000 s; the weekly window resets two hours
        // later, the five-hour one later still, with allowance left.
        let failed_at = 1_000_000_000;
        let weekly_reset = 1_007_200;
        let exhausted = |now| {
            account_reading(
                UsageStatus::Limited,
                failed_at - 60_000,
                &[
                    ("Session", WindowKind::Session, 0.5, 1_009_000),
                    ("Weekly", WindowKind::Weekly, 1.0, weekly_reset),
                ],
                now,
            )
        };
        let limit = |account: Option<&SessionAccount>, now| {
            usage_limit(Provider::Claude, failure, Some(failed_at), account, now)
        };
        let soon = failed_at + 3_600_000;
        let held = limit(Some(&exhausted(soon)), soon).unwrap();
        assert_eq!(held.summary, "Claude weekly limit reached");
        assert_eq!(
            held.reset.as_deref(),
            Some("Nov 8, 8am (America/Vancouver)")
        );
        assert_eq!(
            held.resets_at,
            Some(weekly_reset),
            "the window with allowance left does not date it"
        );

        // The same reading, read once its reset has passed, marks that window
        // elapsed; the reset it names still ends the limit.
        let after_reset = weekly_reset as u64 * 1000 + 1;
        assert_eq!(
            limit(Some(&exhausted(after_reset)), after_reset),
            None,
            "a reset that passed lifts the limit"
        );

        // A reading taken after the reset no longer shows an exhausted window,
        // but it was taken after the failure and shows allowance: lifted.
        let refreshed = account_reading(
            UsageStatus::Ok,
            after_reset,
            &[("Weekly", WindowKind::Weekly, 0.02, weekly_reset + 604_800)],
            after_reset + 1_000,
        );
        assert_eq!(
            limit(Some(&refreshed), after_reset + 1_000),
            None,
            "allowance read after the failure lifts it"
        );
        assert!(
            usage_limit(
                Provider::Claude,
                failure,
                None,
                Some(&refreshed),
                after_reset + 1_000
            )
            .is_some(),
            "a failure of unknown time is not known to predate the reading"
        );

        // Allowance read soon after the failure stays evidence once that
        // reading has grown stale, before any reset: the limit does not
        // return without another refusal.
        let recovered_early = |now| {
            account_reading(
                UsageStatus::Ok,
                failed_at + 60_000,
                &[("Weekly", WindowKind::Weekly, 0.5, weekly_reset)],
                now,
            )
        };
        let stale_later = failed_at + 3_000_000;
        assert!(recovered_early(stale_later).stale);
        assert_eq!(
            limit(Some(&recovered_early(stale_later)), stale_later),
            None,
            "a recovery does not lapse as its reading ages"
        );
        // Codex can permit ordinary usage with a window used up; a reading
        // after the failure that says so outranks that window's date.
        let codex = |status, allowed| {
            usage_limit(
                Provider::Codex,
                "Usage limit reached for this plan",
                Some(failed_at),
                Some(&SessionAccount {
                    ordinary_usage_allowed: allowed,
                    ..account_reading(
                        status,
                        failed_at + 60_000,
                        &[("Weekly", WindowKind::Weekly, 1.0, weekly_reset)],
                        failed_at + 120_000,
                    )
                }),
                failed_at + 120_000,
            )
        };
        assert_eq!(
            codex(UsageStatus::Limited, Some(false)).unwrap().resets_at,
            Some(weekly_reset)
        );
        assert_eq!(
            codex(UsageStatus::Warning, Some(true)),
            None,
            "permission read after the failure lifts a dated limit"
        );
        let codex_model_spent = usage_limit(
            Provider::Codex,
            "Usage limit reached for this plan",
            Some(failed_at),
            Some(&SessionAccount {
                ordinary_usage_allowed: Some(true),
                ..account_reading(
                    UsageStatus::Warning,
                    failed_at + 60_000,
                    &[(
                        "Weekly · GPT-5.1-Codex-Max",
                        WindowKind::Scoped,
                        1.0,
                        weekly_reset,
                    )],
                    failed_at + 120_000,
                )
            }),
            failed_at + 120_000,
        );
        let codex_model_session = usage_limit(
            Provider::Codex,
            "Usage limit reached for this plan",
            Some(failed_at),
            Some(&account_reading(
                UsageStatus::Ok,
                failed_at + 60_000,
                &[
                    ("5h window", WindowKind::Session, 0.3, 1_009_000),
                    (
                        "5h window · GPT-5.1-Codex-Max",
                        WindowKind::Session,
                        1.0,
                        weekly_reset,
                    ),
                ],
                failed_at + 120_000,
            )),
            failed_at + 120_000,
        );
        assert_eq!(
            codex_model_session, None,
            "a model's own short window does not date a limit that did not name it"
        );
        assert_eq!(
            codex_model_spent, None,
            "a model's spent window does not hold a limit that did not name it"
        );

        // Scope is what the provider said a window applies to, not its label:
        // a kind this build does not know is labelled under its group, yet an
        // account-wide one still dates a limit.
        let mut burst = account_reading(
            UsageStatus::Limited,
            failed_at + 60_000,
            &[(
                "Session · Daily burst",
                WindowKind::Session,
                1.0,
                weekly_reset,
            )],
            failed_at + 120_000,
        );
        burst.remaining[0].window.key = "daily_burst".into();
        assert_eq!(
            usage_limit(
                Provider::Claude,
                "You've hit your limit",
                Some(failed_at),
                Some(&burst),
                failed_at + 120_000,
            )
            .expect("an account-wide window holds")
            .resets_at,
            Some(weekly_reset)
        );

        // A model's own window used up leaves the account's status Ok, yet
        // stops a conversation on that model until it resets: a reading after
        // the failure that still shows it used up does not lift the limit.
        let opus = |used| {
            usage_limit(
                Provider::Claude,
                "You've hit your Opus limit · resets Nov 8, 8am (America/Vancouver)",
                Some(failed_at),
                Some(&account_reading(
                    UsageStatus::Ok,
                    failed_at + 60_000,
                    &[
                        ("Session", WindowKind::Session, 0.1, 1_009_000),
                        ("Weekly · Opus", WindowKind::Scoped, used, weekly_reset),
                    ],
                    failed_at + 120_000,
                )),
                failed_at + 120_000,
            )
        };
        assert_eq!(
            opus(1.0).expect("a used-up model window holds").resets_at,
            Some(weekly_reset)
        );
        assert_eq!(opus(0.4), None, "that window with allowance lifts it");

        // Another model's spent window says nothing of a session limit: the
        // session window dates it, and a reading with allowance lifts it.
        let session_reset = 1_003_600;
        let session_limit = |session_used, now| {
            usage_limit(
                Provider::Claude,
                "You've hit your session limit · resets 2pm",
                Some(failed_at),
                Some(&account_reading(
                    UsageStatus::Warning,
                    failed_at + 60_000,
                    &[
                        ("Session", WindowKind::Session, session_used, session_reset),
                        ("Weekly · Opus", WindowKind::Scoped, 1.0, weekly_reset),
                    ],
                    now,
                )),
                now,
            )
        };
        assert_eq!(
            session_limit(1.0, failed_at + 120_000)
                .expect("the spent session window holds it")
                .resets_at,
            Some(session_reset)
        );
        assert_eq!(
            session_limit(1.0, session_reset as u64 * 1000 + 1),
            None,
            "the session reset lifts it, not the Opus one"
        );
        assert_eq!(
            session_limit(0.2, failed_at + 120_000),
            None,
            "allowance read after the failure lifts it despite Opus"
        );

        // A spent session window does not date a weekly limit refusal, and a
        // spent weekly window does not date a session limit refusal.
        let session_spent_only = account_reading(
            UsageStatus::Limited,
            failed_at - 10_000,
            &[
                ("Session", WindowKind::Session, 1.0, session_reset),
                ("Weekly", WindowKind::Weekly, 0.41, weekly_reset),
            ],
            failed_at + 60_000,
        );
        assert_eq!(
            usage_limit(
                Provider::Claude,
                "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)",
                Some(failed_at),
                Some(&session_spent_only),
                failed_at + 60_000,
            )
            .expect("the weekly refusal still holds")
            .resets_at,
            None,
            "a spent session window must not date a weekly refusal"
        );
        let weekly_spent_only = account_reading(
            UsageStatus::Limited,
            failed_at - 10_000,
            &[
                ("Session", WindowKind::Session, 0.18, session_reset),
                ("Weekly", WindowKind::Weekly, 1.0, weekly_reset),
            ],
            failed_at + 60_000,
        );
        assert_eq!(
            usage_limit(
                Provider::Claude,
                "You've hit your session limit · resets 2pm",
                Some(failed_at),
                Some(&weekly_spent_only),
                failed_at + 60_000,
            )
            .expect("the session refusal still holds")
            .resets_at,
            None,
            "a spent weekly window must not date a session refusal"
        );

        // Allowance read before the failure says nothing about after it, and
        // a window that reset before the failure is not the one that ends it.
        let earlier = account_reading(
            UsageStatus::Ok,
            failed_at - 600_000,
            &[
                (
                    "Session",
                    WindowKind::Session,
                    1.0,
                    (failed_at / 1000) as i64 - 60,
                ),
                ("Weekly", WindowKind::Weekly, 0.9, weekly_reset),
            ],
            failed_at + 60_000,
        );
        let undated = limit(Some(&earlier), failed_at + 60_000).unwrap();
        assert_eq!(undated.resets_at, None);

        assert_eq!(
            limit(None, u64::MAX).unwrap().resets_at,
            None,
            "only the provider's words date it"
        );
        assert_eq!(
            usage_limit(
                Provider::Claude,
                "API Error: 500 Internal server error",
                Some(failed_at),
                None,
                0
            ),
            None
        );
    }

    /// Antigravity says how long is left rather than when it resets, which no
    /// listing may repeat hours later.
    #[test]
    fn a_countdown_dates_a_limit_from_its_failure_and_is_never_repeated() {
        use crate::account::{UsageStatus, WindowKind};
        let failure = "You've reached your weekly quota limit. Resets in 3h 59m.";
        let failed_at = 1_000_000_000;
        let resets_at = 1_000_000 + 3 * 3_600 + 59 * 60;
        let limit = |failed_at, account: Option<&SessionAccount>, now| {
            usage_limit(Provider::Antigravity, failure, failed_at, account, now)
        };
        let later = failed_at + 2 * 3_600_000;
        let held = limit(Some(failed_at), None, later).unwrap();
        assert_eq!(held.summary, "Antigravity weekly limit reached");
        assert_eq!((held.reset, held.resets_at), (None, Some(resets_at)));
        assert_eq!(
            limit(Some(failed_at), None, resets_at as u64 * 1000),
            None,
            "it lifts once that time has passed"
        );
        // Without the failure's time the words name none.
        let undated = limit(None, None, later).unwrap();
        assert_eq!((undated.reset, undated.resets_at), (None, None));

        // The spent quota of other models doesn't date it instead, and a
        // newer reading that shows allowance still lifts it.
        let read = |used| {
            account_reading(
                UsageStatus::Ok,
                failed_at + 60_000,
                &[(
                    "Claude · Weekly",
                    WindowKind::Scoped,
                    used,
                    resets_at + 86_400,
                )],
                later,
            )
        };
        assert_eq!(
            limit(Some(failed_at), Some(&read(1.0)), later)
                .unwrap()
                .resets_at,
            Some(resets_at)
        );
        assert_eq!(limit(Some(failed_at), Some(&read(0.5)), later), None);
    }

    #[test]
    fn an_antigravity_limit_goes_by_the_pool_its_model_draws_on() {
        use crate::account::WindowKind;
        let failed_at = 1_000_000_000;
        let now = failed_at + 120_000;
        let (gemini_reset, third_party_reset) = (1_007_200, 1_009_000);
        let limit = |model, gemini_used, third_party_used| {
            let mut account = account_reading(
                UsageStatus::Warning,
                failed_at + 60_000,
                &[
                    (
                        "gemini-weekly",
                        WindowKind::Scoped,
                        gemini_used,
                        gemini_reset,
                    ),
                    (
                        "3p-weekly",
                        WindowKind::Scoped,
                        third_party_used,
                        third_party_reset,
                    ),
                ],
                now,
            );
            // As it is reported while any pool has some left.
            account.ordinary_usage_allowed = Some(true);
            for (window, pool) in account.remaining.iter_mut().zip(["gemini", "other"]) {
                window.window.key = format!("agy:{pool}:{}", window.window.key);
            }
            usage_limit(
                Provider::Antigravity,
                "5-hour usage limit reached",
                Some(failed_at),
                Some(&on_antigravity_pool(account, model)),
                now,
            )
            .map(|limit| limit.resets_at)
        };
        let gemini = Some("gemini-3-pro");
        let claude = Some("claude-opus-4-6");
        assert_eq!(limit(gemini, 1.0, 0.2), Some(Some(gemini_reset)));
        assert_eq!(limit(claude, 0.2, 1.0), Some(Some(third_party_reset)));
        // Each is dated by its own, also where both ran out.
        assert_eq!(limit(gemini, 1.0, 1.0), Some(Some(gemini_reset)));
        // The other pool's spent window doesn't keep it stopped.
        assert_eq!(limit(claude, 1.0, 0.2), None);
        // Rather no time than one of the wrong pool.
        for unknown in [None, Some("a-new-model")] {
            assert_eq!(limit(unknown, 1.0, 0.2), Some(None));
            assert_eq!(limit(unknown, 0.2, 0.2), None);
        }
    }

    #[test]
    fn a_conversation_whose_turn_was_accepted_is_not_stopped_by_its_last_limit() {
        let failure = Some("You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)");
        let limit = |turn_accepted| {
            stopping_limit(
                Provider::Claude,
                turn_accepted,
                failure,
                Some(1_000_000_000),
                || None,
                1_000_060_000,
            )
        };
        // Refused, though background children may still be working.
        assert!(limit(false).is_some());
        // An accepted turn outranks whatever failure is still on record.
        assert_eq!(limit(true), None, "an accepted turn is not limited");
        assert_eq!(
            stopping_limit(
                Provider::Claude,
                false,
                None,
                None,
                || panic!("no account is read without a reported limit"),
                0,
            ),
            None
        );
    }

    /// A terminal pane showing session `id`, as a listing reads it.
    fn shown(id: TerminalId) -> crate::host::model::PaneMember {
        crate::host::model::PaneMember {
            id: crate::model::CardId::new(),
            session: Some(id),
            chat: false,
        }
    }

    /// A view of `scope` showing `panes`.
    fn view(
        scope: crate::workspace_model::views::Scope,
        panes: impl IntoIterator<Item = crate::host::model::PaneMember>,
    ) -> crate::host::model::ViewMembers {
        crate::host::model::ViewMembers {
            scope,
            panes: panes.into_iter().collect(),
        }
    }

    /// A shell session `id`, as an agent hosts it.
    fn terminal_session(id: TerminalId) -> crate::model::TerminalSession {
        use crate::model::{LaunchRecipe, TerminalContinuity, TerminalSession};
        let recipe = LaunchRecipe {
            program: "sh".into(),
            arguments: vec![],
            working_directory: "/repo".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        TerminalSession {
            id,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        }
    }

    #[test]
    fn lineage_channel_is_where_the_latest_placed_session_of_the_lineage_belongs() {
        use crate::{
            agent_execution::directory::ChannelHome,
            workspace_model::{ModelChannel, views::Scope},
        };
        let mut model = SessionDirectorySnapshot::default();
        let mut agents = Vec::new();
        let [first, second, third] = [(); 3].map(|_| ChannelId::new());
        for (ordinal, id) in [first, second, third].into_iter().enumerate() {
            model.channels.push(ModelChannel {
                id,
                repository: "/repo".into(),
                title: format!("Channel {ordinal}"),
                title_source: Default::default(),
                ordinal: ordinal as u32,
                checkout: None,
                internal: false,
                agent_title: None,
            });
        }
        let home = |id| {
            Some(ChannelHome {
                id,
                repository: "/repo".into(),
            })
        };
        let (caller, predecessor) = (TerminalId::new(), TerminalId::new());
        let succession = [caller, predecessor];
        let history = BTreeMap::new();
        // Nothing of the lineage is in a channel.
        let scopes = session_scopes(&model);
        assert_eq!(
            lineage_channel(&model, &agents, &scopes, &succession, &history),
            None
        );

        // The predecessor's pane is still in one channel.
        model
            .views
            .push(view(Scope::Channel(first), [shown(predecessor)]));
        let scopes = session_scopes(&model);
        assert_eq!(
            lineage_channel(&model, &agents, &scopes, &succession, &history),
            home(first)
        );

        // The caller shown in two channels says nothing; the older session
        // still decides.
        for channel in [second, third] {
            model
                .views
                .push(view(Scope::Channel(channel), [shown(caller)]));
        }
        let scopes = session_scopes(&model);
        assert_eq!(scopes[&caller], None);
        assert_eq!(
            lineage_channel(&model, &agents, &scopes, &succession, &history),
            home(first)
        );

        // A root session needs no still-visible predecessor to remember its
        // last channel when two views now make its membership ambiguous.
        let remembered = BTreeMap::from([(caller, home(second).unwrap())]);
        assert_eq!(
            lineage_channel(&model, &agents, &scopes, &[caller], &remembered),
            home(second)
        );
        // The same last channel survives when the current pane is missing.
        assert_eq!(
            lineage_channel(&model, &agents, &BTreeMap::new(), &[caller], &remembered),
            home(second)
        );

        // A managed agent's own placement is its membership, however many
        // views show it.
        let mut agent = crate::agent_execution::Agent::fixture_placed_in(third);
        agent.session = Some(crate::agent_execution::HostedSession::Terminal(
            terminal_session(caller),
        ));
        agents.push(agent);
        assert_eq!(
            lineage_channel(&model, &agents, &scopes, &succession, &history),
            home(third)
        );
        // ...until it is closed.
        agents[0].closed = true;
        assert_eq!(
            lineage_channel(&model, &agents, &scopes, &succession, &history),
            home(first)
        );

        // A deleted channel is no home; nothing older is placed.
        model.channels.retain(|channel| channel.id != first);
        assert_eq!(
            lineage_channel(&model, &agents, &scopes, &succession, &history),
            None
        );
    }

    #[test]
    fn terminal_membership_reports_worktree_views_and_refuses_ambiguous_placement() {
        use crate::{model::ChannelId, workspace_model::views::Scope};
        let id = TerminalId::new();
        let pane = shown(id);
        let mut model = SessionDirectorySnapshot::default();
        model.views.push(view(
            Scope::Worktree {
                repository: "/repo".into(),
                path: "/repo".into(),
            },
            [pane],
        ));
        let worktree = model.views[0].scope.clone();
        assert_eq!(session_scopes(&model)[&id], Some(worktree));
        model.views.clear();
        let channel = ChannelId::new();
        let first = view(Scope::Channel(channel), [pane]);
        model.views.push(first.clone());
        assert_eq!(session_scopes(&model)[&id], Some(channel.into()));
        model.views.push(first);
        assert_eq!(
            session_scopes(&model)[&id],
            Some(channel.into()),
            "duplicate same-channel metadata is unambiguous"
        );
        model
            .views
            .push(view(Scope::Channel(ChannelId::new()), [pane]));
        assert_eq!(
            session_scopes(&model)[&id],
            None,
            "conflicting legacy descriptors choose no channel"
        );
    }

    #[test]
    fn live_sessions_populate_active_at_in_unix_milliseconds() {
        fn add_scripted_chat(
            host: &SharedHost,
            proof: &crate::model::HostSessionProof,
            configure: impl FnOnce(&mut crate::chat::runtime::Script),
        ) -> (TerminalId, crate::chat::runtime::ScriptedHelper) {
            let id = TerminalId::new();
            let source = crate::chat::Session {
                id,
                proof: Some(proof.clone()),
                terminal: None,
                native_continuity: Default::default(),
                owned_codex_listener: None,
                launch: crate::chat::Launch {
                    provider: Provider::Claude,
                    recipe: crate::model::LaunchRecipe::shell("/fixture".into()).unwrap(),
                    session_id: None,
                    draft_model: None,
                },
            };
            let (handle, helper) = crate::chat::runtime::Handle::fixture_scripted(
                &source,
                Err("fixture has no account".into()),
            );
            configure(&mut helper.script.lock().unwrap());
            handle.refresh_retained_state().unwrap();
            host.lock().unwrap().chats.insert(
                id,
                crate::host::chat::Record {
                    console_recipe: None,
                    paired_terminal: None,
                    source_process: None,
                    completion_observed: false,
                    stream: crate::host::chat::presentation::ChatStream::shared(
                        handle,
                        uuid::Uuid::new_v4(),
                        &source,
                        Default::default(),
                        Default::default(),
                    ),
                },
            );
            (id, helper)
        }

        let root = tempfile::tempdir().unwrap();
        let host = crate::host::service::test_host();
        let proof = host.lock().unwrap().proof().clone();
        host.lock().unwrap().install_model(
            crate::host::model::Registry::at(&root.path().join("model.db")).unwrap(),
        );

        let (finished_chat, _finished_helper) = add_scripted_chat(&host, &proof, |script| {
            script.finished_at = Some(1_700_000_200_000);
            script.prompt_cache.requested_at = Some(1_700_000_100_000);
        });
        let (waiting_chat, _waiting_helper) = add_scripted_chat(&host, &proof, |script| {
            script.activity = Some(ActivityState::Approval);
            script.prompt_cache.requested_at = Some(1_700_000_180_000);
            script.latest.started_at = Some(1_700_000_120_000);
        });
        let (started_only_chat, _started_only_helper) =
            add_scripted_chat(&host, &proof, |script| {
                script.activity = Some(ActivityState::Working);
                script.latest.started_at = Some(1_700_000_060_000);
            });
        let (fresh_chat, _fresh_helper) = add_scripted_chat(&host, &proof, |_| {});

        host.lock().unwrap().register_client(1);
        let add_terminal = |agent: bool, output_ms: Option<i64>| {
            let id = TerminalId::new();
            let fixture = crate::terminal::RenderStreamFixture::new(|_| {});
            let recipe = crate::model::LaunchRecipe::shell("/fixture".into()).unwrap();
            {
                let mut state = host.lock().unwrap();
                state.reserve_spawn(id).unwrap();
                state
                    .finish_spawn(
                        1,
                        crate::terminal_ipc::TerminalDescriptor::relaunchable(id, recipe, None)
                            .session,
                        fixture.handle.clone(),
                        false,
                    )
                    .unwrap();
            }
            fixture.set_agent_activity(agent.then_some(crate::agent::Activity::new(
                Provider::Claude,
                ActivityState::Idle,
            )));
            fixture.set_activity(output_ms.map(|last_output_at_unix_ms| {
                crate::model::TerminalOutputActivity {
                    sequence: 1,
                    last_output_at_unix_ms,
                }
            }));
            (id, fixture)
        };

        let (agent_terminal, _agent_terminal) = add_terminal(true, Some(1_700_000_300_000));
        let (clock_error_terminal, _clock_error_terminal) = add_terminal(true, Some(-1));
        let (plain_shell, _plain_shell) = add_terminal(false, Some(1_700_000_400_000));

        let listed = context(&host, &Authority::default(), Scope::All, false).unwrap();
        let active_of = |id: TerminalId| {
            listed
                .sessions
                .sessions
                .iter()
                .find(|member| member.session.id == id)
                .unwrap()
                .active_at
        };

        assert_eq!(active_of(finished_chat), Some(1_700_000_200_000));
        assert_eq!(active_of(waiting_chat), Some(1_700_000_180_000));
        assert_eq!(active_of(started_only_chat), Some(1_700_000_060_000));
        assert_eq!(active_of(fresh_chat), None);
        assert_eq!(active_of(agent_terminal), Some(1_700_000_300_000));
        assert_eq!(active_of(clock_error_terminal), None);

        // Plain shells carry no agent activity timestamp even when output was seen.
        let shell_live = hosted_sessions(&host, false)
            .into_iter()
            .find(|session| session.id == plain_shell)
            .unwrap();
        assert_eq!(shell_live.active_at, None);
        assert_eq!(
            live_active_at(
                shell_live.active_at,
                shell_live.chat.as_ref(),
                None,
                Some(1_700_000_500_000),
                None,
            ),
            Some(1_700_000_500_000)
        );
    }
}
