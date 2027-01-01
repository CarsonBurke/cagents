//! The sessions here as a linked computer's daemon is told of them; see
//! [`crate::device_trust::RelayDirectory`].

use super::*;
use crate::{
    agent_execution::HostedSession,
    device_trust::{DirectoryRow, RelayDirectory, RowOwner, RowRest, RowState},
};

/// What `peer`, a linked computer, is told of the live sessions here: those
/// one of its sessions would list with every project, but for the agents of
/// automations that answer permission prompts, which quote other sessions'
/// requests. Those that no longer fit are the last of: `peer`'s own agents,
/// then sessions that wait on somebody or work, then the rest. Without `rests`
/// the rows leave out what waking each costs, so a list for a computer that
/// can't be told of it doesn't change with it.
pub(in crate::host::agent_execution) fn relayed(
    host: &SharedHost,
    peer: uuid::Uuid,
    rests: bool,
) -> Result<RelayDirectory, String> {
    let mut listing = list(
        host,
        &Authority::default(),
        Wanted::Scope(Scope::All),
        false,
        // How long a cache lasts is learned for each account.
        rests,
    )?;
    leave_out_prompt_answerers(host, &mut listing.sessions)?;
    let standings: HashMap<TerminalId, Standing> = standings(host).into_iter().collect();
    let (theirs, names) = {
        let registry = registry(host)?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let agents =
            registry.agents_hosting(listing.sessions.iter().map(|member| member.session.id))?;
        let names: HashMap<TerminalId, String> = agents
            .into_iter()
            .filter_map(|agent| Some((agent.session.as_ref().map(HostedSession::id)?, agent.name?)))
            .collect();
        (registry.lineages_of_peer(peer)?, names)
    };
    let mut rows: Vec<DirectoryRow> = listing
        .sessions
        .into_iter()
        .map(|mut member| {
            member.standing = standings.get(&member.session.id).copied();
            let name = names.get(&member.session.id).cloned();
            let mut row = row(member, name, &theirs);
            row.rest = row.rest.filter(|_| rests);
            row
        })
        .collect();
    rows.sort_by_key(|row| (rank(row), row.session));
    Ok(RelayDirectory::of(rows))
}

/// `member` as it is told of. `theirs` maps the lineages the asking
/// computer's sessions have here to the ones they have there.
fn row(member: Member, name: Option<String>, theirs: &BTreeMap<Lineage, Lineage>) -> DirectoryRow {
    let state = member.shown().map_or(RowState::Unknown, RowState::from);
    // At work its cache holds, and its times change all the while: the list
    // would too.
    let working = matches!(
        state,
        RowState::Working | RowState::Starting | RowState::Stopping
    );
    // A terminal program that redraws itself is active all the while, so the
    // list tells no more than the minute.
    let active_at = member.active_at.map(|at| at - at % 60_000);
    let rest = (!working)
        .then(|| RowRest::of(active_at, member.context, member.cache))
        .flatten();
    let entry = member.session;
    let owner = match entry
        .delegation
        .as_ref()
        .map(|delegation| &delegation.owner)
    {
        None | Some(Owner::User) => RowOwner::Person,
        Some(Owner::Session(owner)) => theirs
            .get(owner)
            .map_or(RowOwner::Other, |&remote| RowOwner::Yours(remote)),
        Some(Owner::Automation(_)) => RowOwner::Other,
    };
    // Only its owner may use an agent by its ID.
    let agent = entry
        .delegation
        .filter(|_| matches!(owner, RowOwner::Yours(_)));
    DirectoryRow {
        session: entry.id,
        lineage: entry.lineage,
        run: agent.as_ref().and_then(|agent| agent.run),
        agent: agent.map(|agent| agent.agent),
        name,
        provider: entry
            .provider
            .map(|provider| provider.executable().to_owned()),
        title: entry.title,
        project: entry.project_name,
        terminal: entry.surface == Surface::Terminal,
        state,
        owner,
        rest,
    }
}

fn rank(row: &DirectoryRow) -> u8 {
    match (row.owner, row.state) {
        (RowOwner::Yours(_), _) => 0,
        (_, RowState::Unknown | RowState::Idle | RowState::LeftRunning | RowState::Exited) => 2,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(number: u128) -> TerminalId {
        TerminalId::from_uuid(uuid::Uuid::from_u128(number))
    }

    fn member(owner: Option<Owner>) -> Member {
        Member {
            session: Entry {
                id: session(1),
                surface: Surface::Chat,
                provider: Some(Provider::Claude),
                title: Some("Fix login".into()),
                channel: None,
                view_scope: None,
                channel_repository: None,
                lineage_channel: None,
                state: ActivityState::Working,
                directory: Some("/private/place".into()),
                worktree: Some("/private/place".into()),
                project: Some("/private/place/.git".into()),
                project_name: Some("cagents".into()),
                delegation: owner.map(|owner| Delegation {
                    agent: uuid::Uuid::from_u128(2).into(),
                    owner,
                    run: None,
                    run_state: None,
                }),
                relation: Relation::Peer,
                lineage: Lineage(session(3)),
            },
            exited: false,
            failure: Some("Failed in /private/place".into()),
            active_at: None,
            limit: None,
            account: None,
            cache: None,
            context: None,
            request: None,
            background: None,
            standing: None,
        }
    }

    /// The asking computer knows its own sessions' agents by its own
    /// lineages, and of any other's only that they are somebody's. Where a
    /// session works is told to neither.
    #[test]
    fn a_row_names_only_the_asking_computers_own_lineages() {
        let (here, there) = (Lineage(session(10)), Lineage(session(11)));
        let another = Lineage(session(12));
        let theirs = BTreeMap::from([(here, there)]);
        let told = |owner| row(member(owner), Some("tests".into()), &theirs);

        let own = told(Some(Owner::Session(here)));
        assert_eq!(own.owner, RowOwner::Yours(there));
        assert_eq!(own.agent, Some(uuid::Uuid::from_u128(2).into()));
        assert_eq!(own.lineage, Lineage(session(3)));
        assert_eq!(own.state, RowState::Working);
        for (owner, says) in [
            (Some(Owner::Session(another)), RowOwner::Other),
            (
                Some(Owner::Automation(uuid::Uuid::from_u128(4))),
                RowOwner::Other,
            ),
            (Some(Owner::User), RowOwner::Person),
            (None, RowOwner::Person),
        ] {
            let row = told(owner);
            assert_eq!(row.owner, says);
            assert_eq!(row.agent, None);
            let said = format!("{row:?}");
            assert!(!said.contains(&another.to_string()), "{said}");
            assert!(!said.contains("/private"), "{said}");
        }
    }

    /// What waking a session costs is told once it rests. While it works its
    /// times change with every request, and each change would send the list
    /// again.
    #[test]
    fn a_row_tells_what_waking_costs_once_the_session_rests() {
        use crate::agent_execution::directory::{ContextUsage, PromptCache, TtlBasis};
        let mut member = member(None);
        member.active_at = Some(3 * 60_000 + 5);
        member.context = Some(ContextUsage {
            tokens: 90_000,
            budget: Some(200_000),
        });
        member.cache = Some(PromptCache {
            requested_at: 4,
            ttl_ms: 3,
            basis: TtlBasis::Observed,
            context_tokens: 90_000,
        });
        let told = |member: &Member| row(member.clone(), None, &BTreeMap::new()).rest;
        assert_eq!(told(&member), None);

        member.session.state = ActivityState::Idle;
        let rest = told(&member).unwrap();
        assert_eq!(rest.active_at, Some(3 * 60_000));
        assert_eq!(rest.context(), member.context);
        assert_eq!(rest.cache(), member.cache);

        (member.active_at, member.context, member.cache) = (None, None, None);
        assert_eq!(told(&member), None);
    }
}
