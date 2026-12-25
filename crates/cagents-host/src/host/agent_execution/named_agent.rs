//! Shared `--name` handle lookup and resolution for `cagents send`,
//! `cagents transcript`, and `cagents resume`.

use super::{Registry, SharedHost};
use crate::agent_execution::{Agent, Origin};

/// Normalizes a handle for exact open-agent `--name` lookup. Empty handles
/// and whole UUIDs never match an agent by name.
fn lookup_name(handle: &str) -> Option<String> {
    let handle = handle.trim().to_ascii_lowercase();
    let whole_uuid = handle.len() == 36 && uuid::Uuid::parse_str(&handle).is_ok();
    (!handle.is_empty() && !whole_uuid).then_some(handle)
}

/// Every open agent whose exact `--name` matches `handle`, queried directly
/// from `registry` past the bounded 1024-row listing cap. Empty handles and
/// whole UUIDs never match by name.
pub(super) fn lookup(registry: &Registry, handle: &str) -> Result<Vec<Agent>, String> {
    let Some(name) = lookup_name(handle) else {
        return Ok(Vec::new());
    };
    registry.agents_named(&name)
}

/// Same as [`lookup`], locking `host`'s execution registry only when `handle`
/// could name an agent.
pub(super) fn lookup_in_host(host: &SharedHost, handle: &str) -> Result<Vec<Agent>, String> {
    let Some(name) = lookup_name(handle) else {
        return Ok(Vec::new());
    };
    super::registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agents_named(&name)
}

/// The open agent whose exact `--name` handle is `handle`: a unique open match
/// resolves for any caller, a duplicate resolves to the caller's own agent only
/// when `origin` owns exactly one of them, and any remaining duplicate
/// (including multiple open agents of the same name owned by `origin`) fails
/// with an ambiguity error listing every matching agent ID. Whole UUIDs never
/// match by name.
pub(super) fn resolve<'a>(
    agents: &'a [Agent],
    origin: Option<&Origin>,
    handle: &str,
) -> Result<Option<&'a Agent>, String> {
    let Some(handle) = lookup_name(handle) else {
        return Ok(None);
    };
    let mut matching: Vec<&Agent> = agents
        .iter()
        .filter(|agent| !agent.closed && agent.name.as_deref() == Some(handle.as_str()))
        .collect();
    matching.sort_by_key(|agent| agent.id);
    match matching.as_slice() {
        [] => Ok(None),
        [only] => Ok(Some(*only)),
        many => {
            let mut owned = origin.into_iter().flat_map(|origin| {
                many.iter()
                    .copied()
                    .filter(move |agent| agent.origin == *origin)
            });
            match (owned.next(), owned.next()) {
                (Some(only), None) => Ok(Some(only)),
                _ => {
                    let ids = many
                        .iter()
                        .map(|agent| agent.id.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    Err(format!(
                        "Agent name {handle:?} is ambiguous. Use an agent ID from {ids}"
                    ))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::Provider,
        agent_execution::{Lineage, Placement, Spec, Surface, Target},
        model::{AgentId, ChannelId, TerminalId},
    };

    fn agent(id: &str, name: Option<&str>, origin: Origin, closed: bool) -> Agent {
        let placement = Placement::Channel(ChannelId::new());
        Agent {
            name: name.map(str::to_owned),
            id: id.parse().unwrap(),
            origin,
            spec: Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: "/repo".into(),
                    directory: "/repo".into(),
                    placement: Some(placement.clone()),
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            placement,
            session: None,
            console: None,
            created_ms: 0,
            closed,
        }
    }

    #[test]
    fn resolve_requires_unique_or_uniquely_owned_open_agent() {
        let first_id = "11111111-0000-4000-8000-000000000001";
        let second_id = "22222222-0000-4000-8000-000000000002";
        let third_id = "33333333-0000-4000-8000-000000000003";
        let parent_a = Origin::Child {
            parent: Lineage("aaaa0000-0000-4000-8000-000000000001".parse().unwrap()),
        };
        let parent_b = Origin::Child {
            parent: Lineage("bbbb0000-0000-4000-8000-000000000002".parse().unwrap()),
        };

        // Empty handles and whole UUIDs never resolve by name.
        let uuid_named = agent(first_id, Some(first_id), Origin::User, false);
        let uuid_slice = std::slice::from_ref(&uuid_named);
        assert!(
            resolve(uuid_slice, Some(&Origin::User), "")
                .unwrap()
                .is_none()
        );
        assert!(
            resolve(uuid_slice, Some(&Origin::User), "   ")
                .unwrap()
                .is_none()
        );
        assert!(
            resolve(uuid_slice, Some(&Origin::User), first_id)
                .unwrap()
                .is_none()
        );
        assert!(
            resolve(
                uuid_slice,
                Some(&Origin::User),
                &first_id.to_ascii_uppercase()
            )
            .unwrap()
            .is_none()
        );

        // Unique open agent resolves trimmed/case-insensitively and ignores
        // closed agents with the same name.
        let open = agent(first_id, Some("qa"), parent_a.clone(), false);
        let closed = agent(second_id, Some("qa"), parent_b.clone(), true);
        let agents = [closed, open];
        let found = resolve(&agents, Some(&Origin::User), " QA ")
            .unwrap()
            .unwrap();
        assert_eq!(found.id, first_id.parse::<AgentId>().unwrap());

        // Duplicates with distinct owners: ambiguous unless the caller owns
        // exactly one of them, with matching IDs sorted deterministically.
        let dup_b = agent(second_id, Some("reviewer"), parent_b.clone(), false);
        let dup_a = agent(first_id, Some("reviewer"), parent_a.clone(), false);
        let pair = [dup_b.clone(), dup_a.clone()];
        let expected_pair = format!(
            "Agent name \"reviewer\" is ambiguous. Use an agent ID from {first_id}, {second_id}"
        );
        assert_eq!(resolve(&pair, None, "reviewer").unwrap_err(), expected_pair);
        assert_eq!(
            resolve(&pair, Some(&Origin::User), "reviewer").unwrap_err(),
            expected_pair
        );
        assert_eq!(
            resolve(&pair, Some(&parent_a), " Reviewer ")
                .unwrap()
                .unwrap()
                .id,
            first_id.parse::<AgentId>().unwrap()
        );
        assert_eq!(
            resolve(&pair, Some(&parent_b), "reviewer")
                .unwrap()
                .unwrap()
                .id,
            second_id.parse::<AgentId>().unwrap()
        );

        // A caller owning two open agents with the same name must get an
        // ambiguity error instead of silently picking the first one.
        let dup_a2 = agent(third_id, Some("reviewer"), parent_a.clone(), false);
        let owned_only = [dup_a2.clone(), dup_a.clone()];
        assert_eq!(
            resolve(&owned_only, Some(&parent_a), "reviewer").unwrap_err(),
            format!(
                "Agent name \"reviewer\" is ambiguous. Use an agent ID from {first_id}, {third_id}"
            )
        );
        let mixed = [dup_a2, dup_b, dup_a];
        assert_eq!(
            resolve(&mixed, Some(&parent_a), "reviewer").unwrap_err(),
            format!(
                "Agent name \"reviewer\" is ambiguous. Use an agent ID from {first_id}, {second_id}, {third_id}"
            )
        );
        assert_eq!(
            resolve(&mixed, Some(&parent_b), "reviewer")
                .unwrap()
                .unwrap()
                .id,
            second_id.parse::<AgentId>().unwrap()
        );
    }

    #[test]
    fn lookup_skips_empty_and_whole_uuids_and_reads_open_agents() {
        let name = "host::agent_execution::named_agent::tests::lookup_skips_empty_and_whole_uuids_and_reads_open_agents";
        if super::super::tests::isolated(name).is_some() {
            return;
        }
        let (host, mut request, _path) = super::super::tests::fixture();
        request.name = Some("qa".into());
        let agent_id = {
            let store = super::super::registry(&host).unwrap();
            let mut store = store.lock().unwrap();
            let accepted = store.submit_agent(&Origin::User, &request, 1).unwrap();
            let id = accepted.agent.id;
            assert!(lookup(&store, "").unwrap().is_empty());
            assert!(lookup(&store, "   ").unwrap().is_empty());
            assert!(lookup(&store, &id.to_string()).unwrap().is_empty());
            assert!(
                lookup(&store, &id.to_string().to_ascii_uppercase())
                    .unwrap()
                    .is_empty()
            );
            let found = lookup(&store, " QA ").unwrap();
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].id, id);
            id
        };

        assert!(lookup_in_host(&host, "").unwrap().is_empty());
        assert!(
            lookup_in_host(&host, &TerminalId::new().to_string())
                .unwrap()
                .is_empty()
        );
        let found = lookup_in_host(&host, " QA ").unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, agent_id);
    }
}
