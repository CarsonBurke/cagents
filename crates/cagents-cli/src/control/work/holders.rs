//! The session that holds a card, as `cagents work` shows it.
use super::super::{
    fields::{Detail, Row, seconds},
    format, sessions,
};
use cagents::{
    agent_execution::directory::PromptCache,
    work::holders::{Contributor, Standing},
};
use serde_json::Value;

/// The state of an agent as `cagents ls --json` spells it.
pub(super) fn state_json(state: Standing) -> String {
    state.label().replace(' ', "_")
}

/// A session that worked on a card as a compact row: its ID, provider, title
/// and state, the usage limit that stopped it, its prompt cache as a session
/// row reports it, the last thing it did to the card's pull request or
/// branch, and when it first and last did, in Unix seconds. `by_subagent`
/// marks one whose subagents did all of it, and `moved_on` one that has since
/// started another conversation, which knows nothing of this.
pub(super) fn holder_json(holder: &Contributor, now_ms: u64, detail: Detail) -> Value {
    Row::new(detail)
        .put("id", holder.session)
        .put(
            "provider",
            holder.provider.map(|provider| provider.executable()),
        )
        .put("title", &holder.title)
        .put("state", state_json(holder.state))
        .put("moved_on", holder.moved_on)
        .put(
            "limit",
            holder
                .limit
                .as_ref()
                .map(|limit| sessions::usage_limit_json(limit, detail)),
        )
        .put(
            "cache",
            holder
                .cache
                .as_ref()
                .map(|cache| sessions::prompt_cache_json(cache, holder.warmth(now_ms), detail)),
        )
        .put("last_action", holder.relation)
        .put("last_at", seconds(holder.last_at_unix_ms))
        .put("first_at", seconds(holder.first_at_unix_ms))
        .put("by_subagent", holder.by_subagent)
        .into_value()
}

/// A card's holder in a cell: the first `length` characters of its ID, then
/// what a message to it would meet: "1a2b3c4d idle, cold", or
/// "1a2b3c4d limited, resets in 2 hr".
pub(super) fn holder_cell(holder: &Contributor, length: usize, now_ms: u64) -> String {
    let id = holder.session.to_string();
    let id = format::prefix(&id, length);
    let standing = standing(holder, now_ms);
    if standing.is_empty() {
        id.to_owned()
    } else {
        format!("{id} {standing}")
    }
}

/// What a holder is doing, and what it still has of the work: "idle, warm".
fn standing(holder: &Contributor, now_ms: u64) -> String {
    let memory = if holder.moved_on {
        Some("moved on")
    } else {
        met_cache(holder).map(|cache| {
            if now_ms < cache.expires_at() {
                "warm"
            } else {
                "cold"
            }
        })
    };
    doing(holder, now_ms)
        .into_iter()
        .chain(memory.map(str::to_owned))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What a contributor's agent is doing: "idle", or "limited, resets in 2 hr".
/// None while nothing is known of it.
pub(super) fn doing(contributor: &Contributor, now_ms: u64) -> Option<String> {
    let label = contributor.state.label();
    let reset = contributor
        .limit
        .as_ref()
        .filter(|_| contributor.state == Standing::Limited)
        .and_then(|limit| sessions::reset_phrase(limit, now_ms));
    (contributor.state != Standing::Unknown).then(|| match reset {
        Some(reset) => format!("{label}, {reset}"),
        None => label.to_owned(),
    })
}

/// The prompt cache a message to `contributor` would meet, where it is worth
/// saying: one at work keeps its cache warm, one that cannot answer for now
/// has no use for it, and one that moved on has another conversation's.
pub(super) fn met_cache(contributor: &Contributor) -> Option<&PromptCache> {
    let met = contributor.takes_messages() && !contributor.moved_on && !contributor.state.at_work();
    contributor.cache.as_ref().filter(|_| met)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use cagents::{
        agent::Provider,
        agent_execution::{
            Lineage,
            directory::{TtlBasis, UsageLimit},
        },
        work::Relation,
    };
    use serde_json::json;

    const NOW: u64 = 1_800_000_000_000;
    const HOUR: u64 = 60 * 60 * 1_000;

    /// An idle session that pushed an hour ago, and whose prompt cache lasts
    /// another ten minutes.
    pub(in super::super) fn holder(id: &str) -> Contributor {
        let session = id.parse().unwrap();
        Contributor {
            session,
            lineage: Lineage(session),
            provider: Some(Provider::Claude),
            title: Some("Fix login".into()),
            state: Standing::Idle,
            account: None,
            limit: None,
            cache: Some(PromptCache {
                requested_at: NOW - 50 * 60 * 1_000,
                ttl_ms: HOUR,
                basis: TtlBasis::Reported,
                context_tokens: 120_000,
            }),
            relation: Relation::Pushed,
            first_at_unix_ms: NOW - 3 * HOUR,
            last_at_unix_ms: NOW - HOUR,
            by_subagent: false,
            moved_on: false,
        }
    }

    const ID: &str = "1a2b3c4d-0000-4000-8000-000000000001";

    #[test]
    fn a_cell_says_what_a_message_to_the_holder_would_meet() {
        let idle = holder(ID);
        let cell = |holder: &Contributor, now| holder_cell(holder, 8, now);
        assert_eq!(cell(&idle, NOW), "1a2b3c4d idle, warm");
        assert_eq!(cell(&idle, NOW + HOUR), "1a2b3c4d idle, cold");
        let in_a_terminal = Contributor {
            cache: None,
            ..idle.clone()
        };
        assert_eq!(cell(&in_a_terminal, NOW), "1a2b3c4d idle");
        let unheard = Contributor {
            state: Standing::Unknown,
            ..in_a_terminal
        };
        assert_eq!(cell(&unheard, NOW), "1a2b3c4d");
        for (state, says) in [
            (Standing::Working, "1a2b3c4d working"),
            (Standing::Waiting, "1a2b3c4d waiting, cold"),
            (Standing::Limited, "1a2b3c4d limited, resets in 2 hr"),
            (Standing::Exited, "1a2b3c4d exited"),
            (Standing::Closed, "1a2b3c4d closed"),
        ] {
            let holder = Contributor {
                state,
                limit: Some(UsageLimit {
                    summary: "Claude weekly limit reached".into(),
                    reset: Some("3pm".into()),
                    resets_at: Some(((NOW + 3 * HOUR) / 1_000) as i64),
                }),
                ..idle.clone()
            };
            assert_eq!(cell(&holder, NOW + HOUR), says);
        }
        let elsewhere = Contributor {
            state: Standing::Working,
            moved_on: true,
            cache: None,
            ..idle
        };
        assert_eq!(cell(&elsewhere, NOW), "1a2b3c4d working, moved on");
    }

    #[test]
    fn a_holder_as_json_states_only_what_it_has() {
        let idle = holder(ID);
        assert_eq!(
            holder_json(&idle, NOW, Detail::Sparse),
            json!({
                "id": ID,
                "provider": "claude",
                "title": "Fix login",
                "state": "idle",
                "cache": {
                    "expires_at": (NOW + HOUR / 6) / 1_000,
                    "context_tokens": 120_000,
                    "basis": "reported",
                },
                "last_action": "pushed",
                "last_at": (NOW - HOUR) / 1_000,
                "first_at": (NOW - 3 * HOUR) / 1_000,
            })
        );
        assert_eq!(
            holder_json(&idle, NOW + HOUR, Detail::Sparse)["cache"]["cold"],
            true
        );
        let complete = holder_json(&idle, NOW, Detail::Complete);
        assert_eq!(complete["limit"], Value::Null);
        assert_eq!(complete["moved_on"], false);
        assert_eq!(complete["by_subagent"], false);
        assert_eq!(complete["cache"]["cold"], false);
    }
}
