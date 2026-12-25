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

/// How long after a session's last work on one card it still counts as on it,
/// though it has worked on another since.
const BACK_AND_FORTH_MS: u64 = 10 * 60 * 1_000;

/// The cards of a board that sessions hold.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holders {
    pub cards: Vec<Held>,
    /// The daemon is still reading what sessions did before it started, so a
    /// card may miss its holder or name an earlier one.
    #[serde(default)]
    pub reading: bool,
    /// Pull requests whose problems went back to the agent the person gave
    /// the work to, or need the person.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sent_back: Vec<SentBack>,
}

impl Holders {
    /// What became of the problems of pull request `number` of `project`.
    pub fn sent_back(&self, project: &Path, number: u64) -> Option<&SendBack> {
        self.sent_back
            .iter()
            .find(|sent| sent.number == number && sent.project == project)
            .map(|sent| &sent.state)
    }

    /// Who holds the card `key` of `project`, as its board identifies it.
    pub fn of(&self, project: &Path, key: &ItemKey) -> Option<&Contributor> {
        self.cards
            .iter()
            .find(|held| held.key == *key && held.project == project)
            .map(|held| &held.holder)
    }

    /// Who holds that card and is still on it. A session that opens one pull
    /// request after another holds each of them, but what it does now is
    /// about the last.
    pub fn still_on(
        &self,
        project: &Path,
        key: &ItemKey,
        now_unix_ms: u64,
    ) -> Option<&Contributor> {
        let holder = self.of(project, key)?;
        // It can go back and forth between two, as with a subagent on each.
        let lately = now_unix_ms.saturating_sub(holder.last_at_unix_ms) < BACK_AND_FORTH_MS;
        let went_on = !lately
            && self.cards.iter().any(|other| {
                other.holder.lineage == holder.lineage
                    && other.holder.last_at_unix_ms > holder.last_at_unix_ms
            });
        (!went_on).then_some(holder)
    }
}

/// A pull request whose problems were sent back, or could not be.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentBack {
    pub project: PathBuf,
    pub number: u64,
    pub state: SendBack,
}

/// What became of a pull request's problems: its conflicts, failed checks and
/// reviews that ask for changes. Names in it are safe to show on one line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum SendBack {
    /// Its agent was told and has yet to finish.
    Sent,
    /// A check fails without the pull request's changes too, so nobody is
    /// told.
    FailsOnBase { check: String, base: String },
    /// It still conflicts after its agent was told so often.
    Conflicts { base: String, tries: u32 },
    /// A check still fails after its agent was told so often.
    Fails { check: String, tries: u32 },
    /// Its agent finished without pushing what a review asks for.
    Refused,
    /// Its agent was told so often within 24 hours.
    TooOften { times: u32 },
    /// The person closed its agent.
    AgentClosed,
    /// The person stopped its agent.
    AgentStopped,
    /// Its agent's last turn was cut off, and what that did is not known.
    AgentCutOff,
    /// Its agent runs in a terminal, where nothing can be said to it.
    AgentInTerminal,
    /// This version does not know the word.
    #[serde(other)]
    Unknown,
}

impl SendBack {
    /// Whether it waits for the person.
    pub fn needs_you(&self) -> bool {
        !matches!(self, Self::Sent | Self::FailsOnBase { .. } | Self::Unknown)
    }

    /// What a row says of it, if anything.
    pub fn label(&self) -> Option<String> {
        let after = |tries: u32| match tries {
            0 | 1 => String::new(),
            2 => " after two tries".to_owned(),
            tries => format!(" after {tries} tries"),
        };
        Some(match self {
            Self::Sent => "Its agent was told what to fix".to_owned(),
            Self::FailsOnBase { check, base } => format!("`{check}` fails on {base} too"),
            Self::Conflicts { base, tries } => {
                format!("Needs you: still conflicts with {base}{}", after(*tries))
            }
            Self::Fails { check, tries } => {
                format!("Needs you: `{check}` still fails{}", after(*tries))
            }
            Self::Refused => "Needs you: a reviewer still asks for changes".to_owned(),
            Self::TooOften { times } => {
                format!("Needs you: its agent was told what to fix {times} times in 24 hours")
            }
            Self::AgentClosed => "Needs you: its agent is closed".to_owned(),
            Self::AgentStopped => "Needs you: you stopped its agent".to_owned(),
            Self::AgentCutOff => "Needs you: its agent was cut off".to_owned(),
            Self::AgentInTerminal => {
                "Needs you: tell its agent what to fix, in its terminal".to_owned()
            }
            Self::Unknown => return None,
        })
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
    /// At work still, on a turn it was told to stop.
    Stopping,
    /// Its provider has not come up yet.
    Starting,
    /// Waiting for its user's answer.
    Waiting,
    /// It waits for something it started, and goes on after that.
    Background,
    /// Finished; something it started, such as a server, still runs.
    LeftRunning,
    /// Finished, with a turn scheduled to start by itself.
    Scheduled,
    Idle,
    /// Its last run went wrong, and it was not tried again since.
    Failed,
    /// Its own program ended by itself, and it was not tried again since.
    Crashed,
    /// The machine or the background service stopped while it ran, and it was
    /// not tried again since.
    CutOff,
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
            Self::Stopping => "stopping",
            Self::Starting => "starting",
            Self::Waiting => "waiting",
            Self::Background => "background",
            Self::LeftRunning => "left running",
            Self::Scheduled => "scheduled",
            Self::Idle => "idle",
            Self::Failed => "failed",
            Self::Crashed => "crashed",
            Self::CutOff => "cut off",
            Self::Limited => "limited",
            Self::Exited => "exited",
            Self::Closed => "closed",
            Self::Unknown => "unknown",
        }
    }

    /// Whether its agent is on a turn.
    pub const fn at_work(self) -> bool {
        matches!(self, Self::Working | Self::Stopping)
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
        if self.state.at_work() {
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
        (!self.state.at_work())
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
            (Standing::Stopping, true, Warm, Warm, Warm),
            (Standing::Starting, true, Warm, Cold, Unknown),
            (Standing::Crashed, true, Warm, Cold, Unknown),
            (Standing::Waiting, true, Warm, Cold, Unknown),
            (Standing::Background, true, Warm, Cold, Unknown),
            (Standing::LeftRunning, true, Warm, Cold, Unknown),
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
    fn a_session_is_on_the_last_card_it_worked_on() {
        let project = Path::new("/src/atlas/.git");
        let key = |branch: &str| ItemKey::Branch(branch.to_owned());
        let agent = holder(Standing::Working, None);
        let held = |branch: &str, holder: &Contributor, last_at_unix_ms| Held {
            project: project.to_owned(),
            key: key(branch),
            holder: Contributor {
                last_at_unix_ms,
                ..holder.clone()
            },
        };
        let hour = 60 * 60 * 1_000;
        let holders = Holders {
            cards: vec![
                held("first", &agent, hour),
                held("second", &agent, 2 * hour),
                held("of another", &holder(Standing::Working, None), 1),
            ],
            ..Holders::default()
        };
        let on = |branch: &str, now| holders.still_on(project, &key(branch), now).is_some();
        let now = 2 * hour;
        assert!(!on("first", now), "it went on to the second");
        assert!(on("second", now) && on("second", 9 * hour));
        assert!(on("of another", now), "another session's work is its own");
        assert!(!on("not held", now));
        assert!(
            on("first", hour + BACK_AND_FORTH_MS - 1),
            "it can be on both"
        );
        assert!(!on("first", hour + BACK_AND_FORTH_MS));
        assert!(holders.of(project, &key("first")).is_some());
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
        assert!(read.sent_back.is_empty());
    }

    #[test]
    fn a_row_says_what_became_of_a_pull_requests_problems() {
        let check = || "test".to_owned();
        let base = || "main".to_owned();
        for (state, label, needs_you) in [
            (SendBack::Sent, "Its agent was told what to fix", false),
            (
                SendBack::FailsOnBase {
                    check: check(),
                    base: base(),
                },
                "`test` fails on main too",
                false,
            ),
            (
                SendBack::Conflicts {
                    base: base(),
                    tries: 2,
                },
                "Needs you: still conflicts with main after two tries",
                true,
            ),
            (
                SendBack::Fails {
                    check: check(),
                    tries: 1,
                },
                "Needs you: `test` still fails",
                true,
            ),
            (
                SendBack::TooOften { times: 6 },
                "Needs you: its agent was told what to fix 6 times in 24 hours",
                true,
            ),
            (
                SendBack::AgentClosed,
                "Needs you: its agent is closed",
                true,
            ),
            (
                SendBack::AgentInTerminal,
                "Needs you: tell its agent what to fix, in its terminal",
                true,
            ),
        ] {
            assert_eq!(state.label().as_deref(), Some(label));
            assert_eq!(state.needs_you(), needs_you, "{label}");
            let sent = serde_json::to_value(&state).unwrap();
            assert_eq!(serde_json::from_value::<SendBack>(sent).unwrap(), state);
        }
        let newer = serde_json::json!({"is": "argued_about", "with": "main"});
        let newer = serde_json::from_value::<SendBack>(newer).unwrap();
        assert_eq!((newer.label(), newer.needs_you()), (None, false));
    }
}
