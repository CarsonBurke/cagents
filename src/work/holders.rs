//! Who made a pull request or branch, as the daemon saw it happen.
//!
//! The session that last opened the pull request, pushed to its branch or
//! edited files there holds it. Its answers travel as JSON in named
//! operations, so a field added here needs a default.
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{ItemKey, Relation};
use crate::{
    account::AccountId,
    agent::Provider,
    agent_execution::{
        Lineage,
        directory::{PromptCache, UsageLimit, Warmth},
    },
    model::TerminalId,
};

/// The cards of a board that sessions hold.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holders {
    pub cards: Vec<Held>,
    /// The daemon is still reading what sessions did before it started, so a
    /// card may miss its holder or name an earlier one.
    #[serde(default)]
    pub reading: bool,
}

impl Holders {
    /// Who holds the card `key` of `project`, as its board identifies it.
    pub fn of(&self, project: &Path, key: &ItemKey) -> Option<&Contributor> {
        self.cards
            .iter()
            .find(|held| held.key == *key && held.project == project)
            .map(|held| &held.holder)
    }
}

/// A card and the session that holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    pub project: PathBuf,
    pub key: ItemKey,
    pub holder: Contributor,
}

/// A session that worked on a pull request or branch, itself or through its
/// subagents. A relaunched session is the same one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contributor {
    /// The newest session of the lineage.
    pub session: TerminalId,
    pub lineage: Lineage,
    #[serde(default, serialize_with = "crate::agent::absent_where_unknown")]
    pub provider: Option<Provider>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub state: Standing,
    /// The account its agent runs on, where the daemon can tell: not for
    /// one in a terminal.
    #[serde(default)]
    pub account: Option<AccountId>,
    /// The usage limit that stopped it.
    #[serde(default)]
    pub limit: Option<UsageLimit>,
    /// The daemon's estimate of its conversation's prompt cache. It has none
    /// for an agent in a terminal.
    #[serde(default)]
    pub cache: Option<PromptCache>,
    /// The last thing it did to the pull request or branch, at
    /// `last_at_unix_ms`.
    pub relation: Relation,
    pub first_at_unix_ms: u64,
    pub last_at_unix_ms: u64,
    /// Only its subagents did.
    #[serde(default)]
    pub by_subagent: bool,
    /// The session has gone on to another conversation, as after `/clear`,
    /// and remembers nothing of this work.
    #[serde(default)]
    pub moved_on: bool,
}

/// What a contributor's agent is doing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    Working,
    /// Waiting for its user's answer.
    Waiting,
    /// Something it started still runs, whether or not it waits for that.
    Background,
    /// Finished, with a turn scheduled to start by itself.
    Scheduled,
    Idle,
    /// Stopped by a usage limit.
    Limited,
    /// The agent has exited; its session can still be opened.
    Exited,
    /// The session itself is gone.
    Closed,
    /// It has not said, or this version does not know the word.
    #[default]
    #[serde(other)]
    Unknown,
}

impl Standing {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Background => "background",
            Self::Scheduled => "scheduled",
            Self::Idle => "idle",
            Self::Limited => "limited",
            Self::Exited => "exited",
            Self::Closed => "closed",
            Self::Unknown => "unknown",
        }
    }
}

impl Contributor {
    /// Whether its agent is there to act on a message.
    pub fn takes_messages(&self) -> bool {
        !matches!(
            self.state,
            Standing::Limited | Standing::Exited | Standing::Closed
        )
    }

    /// Whether its conversation's prompt cache likely still holds at `now`,
    /// in Unix milliseconds, as [`Member::warmth`] judges it. A session that
    /// moved on is cold for this work.
    ///
    /// [`Member::warmth`]: crate::agent_execution::directory::Member::warmth
    pub fn warmth(&self, now: u64) -> Warmth {
        if self.moved_on || matches!(self.state, Standing::Exited | Standing::Closed) {
            return Warmth::Cold;
        }
        if self.state == Standing::Working {
            return Warmth::Warm;
        }
        match self.cold_at_unix_ms() {
            Some(at) if now < at => Warmth::Warm,
            Some(_) => Warmth::Cold,
            None => Warmth::Unknown,
        }
    }

    /// When the cache likely expires. None when nothing is known of it, and
    /// while a turn runs, which keeps renewing it.
    pub fn cold_at_unix_ms(&self) -> Option<u64> {
        (self.state != Standing::Working)
            .then(|| self.cache.as_ref().map(PromptCache::expires_at))
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_execution::directory::TtlBasis;

    fn holder(state: Standing, cache: Option<PromptCache>) -> Contributor {
        let session = TerminalId::new();
        Contributor {
            session,
            lineage: Lineage(session),
            provider: Some(Provider::Claude),
            title: None,
            state,
            account: None,
            limit: None,
            cache,
            relation: Relation::Pushed,
            first_at_unix_ms: 1,
            last_at_unix_ms: 2,
            by_subagent: false,
            moved_on: false,
        }
    }

    #[test]
    fn a_holder_is_warm_until_its_cache_expires_and_while_it_works() {
        use Warmth::{Cold, Unknown, Warm};
        let cache = PromptCache {
            requested_at: 1_000,
            ttl_ms: 500,
            basis: TtlBasis::Reported,
            context_tokens: 120_000,
        };
        for (state, takes_messages, early, late, without_cache) in [
            (Standing::Working, true, Warm, Warm, Warm),
            (Standing::Waiting, true, Warm, Cold, Unknown),
            (Standing::Background, true, Warm, Cold, Unknown),
            (Standing::Scheduled, true, Warm, Cold, Unknown),
            (Standing::Idle, true, Warm, Cold, Unknown),
            (Standing::Unknown, true, Warm, Cold, Unknown),
            (Standing::Limited, false, Warm, Cold, Unknown),
            (Standing::Exited, false, Cold, Cold, Cold),
            (Standing::Closed, false, Cold, Cold, Cold),
        ] {
            let cached = holder(state, Some(cache));
            assert_eq!(cached.takes_messages(), takes_messages, "{state:?}");
            assert_eq!(cached.warmth(1_499), early, "{state:?}");
            assert_eq!(cached.warmth(1_500), late, "{state:?}");
            assert_eq!(holder(state, None).warmth(0), without_cache, "{state:?}");
            let moved_on = Contributor {
                moved_on: true,
                ..cached
            };
            assert_eq!(moved_on.warmth(0), Cold, "{state:?}");
        }
        assert_eq!(
            holder(Standing::Idle, Some(cache)).cold_at_unix_ms(),
            Some(1_500)
        );
        assert_eq!(
            holder(Standing::Working, Some(cache)).cold_at_unix_ms(),
            None
        );
    }

    #[test]
    fn a_relation_is_stored_by_the_word_it_is_sent_by() {
        for relation in Relation::ALL {
            assert_eq!(
                serde_json::to_value(relation).unwrap(),
                serde_json::Value::from(relation.as_str())
            );
        }
    }

    #[test]
    fn a_holder_from_an_older_or_newer_daemon_is_read() {
        let session = TerminalId::new();
        let read = serde_json::from_value::<Holders>(serde_json::json!({
            "cards": [{
                "project": "/work/app/.git",
                "key": {"branch": "fix/login"},
                "holder": {
                    "session": session,
                    "lineage": session,
                    "relation": "pushed",
                    "state": "meditating",
                    "first_at_unix_ms": 1,
                    "last_at_unix_ms": 2,
                    "mood": "calm",
                },
            }],
        }))
        .unwrap();
        let key = ItemKey::Branch("fix/login".to_owned());
        let expected = Contributor {
            session,
            lineage: Lineage(session),
            provider: None,
            ..holder(Standing::Unknown, None)
        };
        assert_eq!(read.of(Path::new("/work/app/.git"), &key), Some(&expected));
        assert_eq!(read.of(Path::new("/work/docs/.git"), &key), None);
        assert!(!read.reading);
    }
}
