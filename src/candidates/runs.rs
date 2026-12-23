//! Running the person's prompt on items of the Work board: what a run is asked
//! to do, which conversation each item goes to, and how it went.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use cagents_repository::work::WorkSession;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    account::AccountId,
    agent::Provider,
    chat::Attachment,
    github_identity::PullRequestKey,
    model::{AgentId, TerminalId},
    work::{Item, ItemKey},
};

use super::items::ItemRef;

/// The most items one run takes.
pub const MAX_ITEMS: usize = 200;

/// A request of `candidate.run.v1`, which only the person makes. What a run
/// does afterwards is told by `CandidatesChanged`, then read with
/// [`RunRequest::List`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunRequest {
    /// Answered with the run once it is saved, before any agent starts. A
    /// refusal saves nothing.
    Start(Start),
    /// The runs that were not put away, newest first, as many as one reply
    /// holds.
    List,
    /// Takes back what has not started, and interrupts what the run itself
    /// began. What came back stays.
    Stop { id: Uuid },
    /// Leaves a run that is over out of [`RunRequest::List`] from now on.
    PutAway { id: Uuid },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Start {
    /// Repeating the ID of a saved run with the same request returns that
    /// run, so a request whose answer was lost can be sent again.
    pub id: Uuid,
    /// The person's words. An agent gets them first and unchanged, then its
    /// items with the comments waiting on each. Blank only when something is
    /// attached, or a comment waits on every item and is what is asked.
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    pub items: Vec<ItemRef>,
    /// A conversation for each item, rather than one for all of a project's.
    #[serde(default)]
    pub each: bool,
    /// Go back to no conversation that has finished, even one that made an
    /// item and still has it cached.
    #[serde(default)]
    pub fresh: bool,
    /// How new conversations start. One that goes on keeps what it has.
    pub launch: Launch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launch {
    pub provider: Provider,
    /// Absent for Automatic, which chooses for each conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountId>,
    // The provider's own default applies where one of these is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunResponse {
    /// The run a request was about, as it is afterwards.
    Run(Run),
    Runs(Vec<Run>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: Uuid,
    pub at_unix_ms: u64,
    /// The person's words, cut short when there are very many.
    pub prompt: String,
    pub each: bool,
    /// One for each conversation, in the order of the items. An item asked
    /// for twice is in one of them.
    pub parts: Vec<Part>,
}

impl Run {
    /// Whether nobody is on any of it, or will be.
    pub fn is_over(&self) -> bool {
        self.parts.iter().all(|part| part.state.is_final())
    }
}

/// What one conversation of a run was given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    /// In the order the agent was told of them.
    pub items: Vec<PartItem>,
    pub state: PartState,
    /// Absent until it is known which one it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<Conversation>,
}

impl Part {
    /// Has the conversation stand at `state`, and there with it each item it
    /// is not done with.
    pub fn set_state(&mut self, state: PartState) {
        let item = match state {
            PartState::Waiting { .. } | PartState::Starting => ItemState::Waiting,
            // One that nobody got yet waits for an account to start with.
            PartState::OutOfUsage { .. } if self.conversation.is_none() => ItemState::Waiting,
            PartState::Working | PartState::NeedsYou | PartState::OutOfUsage { .. } => {
                ItemState::Working
            }
            PartState::Done { at_unix_ms } => ItemState::Back {
                at_unix_ms,
                words: None,
            },
            PartState::Failed { .. } | PartState::Stopped { .. } | PartState::NotStarted { .. } => {
                ItemState::Unfinished
            }
        };
        for unfinished in self.items.iter_mut().filter(|it| !it.state.is_final()) {
            unfinished.state = item.clone();
        }
        self.state = state;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartItem {
    pub item: ItemRef,
    pub state: ItemState,
}

/// Where one item stands, whatever else its conversation has to do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ItemState {
    /// Its turn has not come.
    Waiting,
    /// The agent is done with it.
    Back {
        at_unix_ms: u64,
        /// What the agent said about it, in Markdown.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        words: Option<String>,
    },
    /// Nobody is on it any more and it is not done. Its part says why.
    Unfinished,
    /// The agent is on it. Also what a state that was added later reads as.
    #[serde(other)]
    Working,
}

impl ItemState {
    /// Whether it stays as it is.
    pub fn is_final(&self) -> bool {
        matches!(self, Self::Back { .. } | Self::Unfinished)
    }
}

/// Where the conversation of a part stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PartState {
    /// Nobody was given the items yet.
    Waiting {
        /// What it waits for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Starting,
    /// The agent asked for something and stands still until it gets it.
    NeedsYou,
    /// No allowance is left. The part goes on by itself once there is some.
    OutOfUsage {
        /// The account that ran out, if the project starts only on that one.
        /// Absent when none has any left to start with.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<AccountId>,
        /// When there will be some, as far as the provider says.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until_unix_ms: Option<u64>,
    },
    /// The agent finished. What it does later is not the run's.
    Done {
        at_unix_ms: u64,
    },
    Failed {
        at_unix_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The person stopped it.
    Stopped {
        at_unix_ms: u64,
    },
    /// Nobody got the items, and nobody will.
    NotStarted {
        reason: String,
    },
    /// The agent has them. Also what a state that was added later reads as.
    #[serde(other)]
    Working,
}

impl PartState {
    /// Whether it stays as it is.
    pub fn is_final(&self) -> bool {
        matches!(
            self,
            Self::Done { .. }
                | Self::Failed { .. }
                | Self::Stopped { .. }
                | Self::NotStarted { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conversation {
    /// The pane it is open in, which another one replaces when it changes
    /// accounts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<TerminalId>,
    /// The agent the run started for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentId>,
    pub provider: Provider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountId>,
    /// It was there before, and went on with these items.
    #[serde(default)]
    pub continued: bool,
}

/// The conversation an item belongs with, where that decides who is given it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Maker {
    /// It is at work on the item, or waits for the person there.
    OnIt(TerminalId),
    /// The same, but it takes no messages. Absent while it is being started.
    Busy(Option<TerminalId>),
    /// It made the item and is done, and its provider still has what it read
    /// cached, so going on costs less than another agent reading it again.
    Warm(TerminalId),
}

/// Tells who an item belongs with. The daemon decides by it who gets what of
/// a run, and the window can say so beforehand. Collected from the parts of
/// the runs so far.
#[derive(Debug, Default)]
pub struct Makers {
    /// The conversations that have items of a run and are not done with
    /// them, by the items' names.
    given: HashMap<Name, Option<TerminalId>>,
}

/// What an item is recognised by: its place in its project, where its files
/// are too, and its pull request, which other projects can show.
#[derive(Debug, PartialEq, Eq, Hash)]
enum Name {
    Place(PathBuf, ItemKey),
    PullRequest(String),
}

impl Makers {
    /// Takes into account what `part` is not done with.
    pub fn add(&mut self, part: &Part) {
        let session = part.conversation.as_ref().and_then(|it| it.session);
        let unfinished = part.items.iter().filter(|it| !it.state.is_final());
        for name in unfinished.flat_map(|it| names(&it.item)) {
            let known = self.given.entry(name).or_insert(session);
            *known = known.or(session);
        }
    }

    /// Who `item` belongs with. `shown` is the item as the board shows it, if
    /// it does.
    ///
    /// An agent in a worktree is at work on that worktree's item. One in the
    /// project's main checkout may well not be, as those that work elsewhere
    /// start there too.
    pub fn of(&self, item: &ItemRef, shown: Option<&Item>) -> Option<Maker> {
        let there = shown
            .filter(|shown| shown.worktree.as_ref().is_some_and(|tree| !tree.primary))
            .and_then(|shown| {
                let mut sessions = shown.sessions.iter();
                sessions.find(|session| session.provider.is_some() && session.is_live())
            })
            .map(|session| Some(session.id));
        there
            .or_else(|| names(item).find_map(|name| self.given.get(&name).copied()))
            .map(Maker::Busy)
    }
}

impl<'a> FromIterator<&'a Part> for Makers {
    fn from_iter<T: IntoIterator<Item = &'a Part>>(parts: T) -> Self {
        let mut makers = Self::default();
        for part in parts {
            makers.add(part);
        }
        makers
    }
}

fn names(item: &ItemRef) -> impl Iterator<Item = Name> {
    let place = (!item.project.as_os_str().is_empty())
        .then(|| Name::Place(item.project.clone(), item.key.clone()));
    let pull_request = item
        .pull_request
        .as_deref()
        .and_then(|url| PullRequestKey::from_url(url).ok())
        .map(|key| Name::PullRequest(key.canonical()));
    place.into_iter().chain(pull_request)
}

/// Items that go to the same conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    pub items: Vec<ItemRef>,
    pub to: Recipient,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Recipient {
    New,
    Conversation(TerminalId),
    /// A new one, once this one has left the items alone: it is at work on
    /// them and takes no messages.
    NewAfter(Option<TerminalId>),
}

/// Which items go together and to whom, in the order given, each item with
/// what [`Makers::of`] says of it.
///
/// Whoever is at work on an item is given it whatever was asked, as a second
/// agent would edit the same files. Of the rest, one for each goes back to
/// the conversation that made it if that is warm, and a project's together
/// do if that made them all.
pub fn assign(items: &[(ItemRef, Option<Maker>)], each: bool, fresh: bool) -> Vec<Assignment> {
    let mut made_all: HashMap<&Path, Option<TerminalId>> = HashMap::new();
    for (item, maker) in items {
        let session = match maker {
            Some(Maker::OnIt(_) | Maker::Busy(_)) => continue,
            Some(Maker::Warm(session)) if !fresh => Some(*session),
            _ => None,
        };
        let made = made_all.entry(&item.project).or_insert(session);
        *made = made.filter(|made| Some(*made) == session);
    }
    let mut assignments: Vec<Assignment> = Vec::new();
    let mut joined: HashMap<(Recipient, Option<&Path>), usize> = HashMap::new();
    for (item, maker) in items {
        let project = item.project.as_path();
        let to = match *maker {
            Some(Maker::OnIt(session)) => Recipient::Conversation(session),
            Some(Maker::Busy(session)) => Recipient::NewAfter(session),
            Some(Maker::Warm(session)) if each && !fresh => Recipient::Conversation(session),
            _ if each => Recipient::New,
            _ => made_all[project].map_or(Recipient::New, Recipient::Conversation),
        };
        let with = match to {
            Recipient::Conversation(_) => Some((to, None)),
            _ if each => None,
            _ => Some((to, Some(project))),
        };
        let next = assignments.len();
        let part = with.map_or(next, |with| *joined.entry(with).or_insert(next));
        if part == next {
            assignments.push(Assignment {
                items: Vec::new(),
                to,
            });
        }
        assignments[part].items.push(item.clone());
    }
    assignments
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::ItemKey;

    fn item(project: &str, branch: &str) -> ItemRef {
        ItemRef {
            project: project.into(),
            key: ItemKey::Branch(branch.into()),
            pull_request: None,
        }
    }

    /// Daemons and clients of other versions exchange these: a field can be
    /// added, but what is here keeps its name and meaning.
    #[test]
    fn requests_and_runs_keep_their_json() {
        let id = Uuid::from_u128(1);
        let id_json = "00000000-0000-0000-0000-000000000001";
        let session = TerminalId::from_uuid(Uuid::from_u128(2));
        let session_json = "00000000-0000-0000-0000-000000000002";
        let item_json = serde_json::json!({"project": "/app/.git", "key": {"branch": "fix"}});
        for (request, json) in [
            (
                RunRequest::Start(Start {
                    id,
                    prompt: "/steward-pr".into(),
                    attachments: vec![Attachment::file("/notes.txt")],
                    items: vec![item("/app/.git", "fix")],
                    each: true,
                    fresh: false,
                    launch: Launch {
                        provider: Provider::Claude,
                        account: None,
                        model: Some("opus".into()),
                        effort: Some("high".into()),
                        permission_mode: Some("plan".into()),
                    },
                }),
                serde_json::json!({"start": {
                    "id": id_json,
                    "prompt": "/steward-pr",
                    "attachments": [{"path": "/notes.txt", "reference": null}],
                    "items": [item_json],
                    "each": true,
                    "fresh": false,
                    "launch": {
                        "provider": "Claude",
                        "model": "opus",
                        "effort": "high",
                        "permission_mode": "plan"
                    }
                }}),
            ),
            (RunRequest::List, serde_json::json!("list")),
            (
                RunRequest::Stop { id },
                serde_json::json!({"stop": {"id": id_json}}),
            ),
            (
                RunRequest::PutAway { id },
                serde_json::json!({"put_away": {"id": id_json}}),
            ),
        ] {
            assert_eq!(serde_json::to_value(&request).unwrap(), json);
            assert_eq!(serde_json::from_value::<RunRequest>(json).unwrap(), request);
        }
        let response = RunResponse::Runs(vec![Run {
            id,
            at_unix_ms: 4,
            prompt: "/steward-pr".into(),
            each: false,
            parts: vec![Part {
                items: vec![PartItem {
                    item: item("/app/.git", "fix"),
                    state: ItemState::Working,
                }],
                state: PartState::NeedsYou,
                conversation: Some(Conversation {
                    session: Some(session),
                    agent: None,
                    provider: Provider::Codex,
                    account: None,
                    continued: true,
                }),
            }],
        }]);
        let json = serde_json::json!({"runs": [{
            "id": id_json,
            "at_unix_ms": 4,
            "prompt": "/steward-pr",
            "each": false,
            "parts": [{
                "items": [{"item": item_json, "state": {"kind": "working"}}],
                "state": {"kind": "needs_you"},
                "conversation": {
                    "session": session_json, "provider": "Codex", "continued": true
                }
            }]
        }]});
        assert_eq!(serde_json::to_value(&response).unwrap(), json);
        assert_eq!(
            serde_json::from_value::<RunResponse>(json).unwrap(),
            response
        );
    }

    #[test]
    fn states_keep_their_json_and_one_added_later_reads_as_working() {
        let account: AccountId = "claude/system".parse().unwrap();
        for (state, json) in [
            (
                PartState::Waiting { reason: None },
                serde_json::json!({"kind": "waiting"}),
            ),
            (PartState::Starting, serde_json::json!({"kind": "starting"})),
            (PartState::Working, serde_json::json!({"kind": "working"})),
            (
                PartState::NeedsYou,
                serde_json::json!({"kind": "needs_you"}),
            ),
            (
                PartState::OutOfUsage {
                    account: Some(account),
                    until_unix_ms: Some(9),
                },
                serde_json::json!({
                    "kind": "out_of_usage",
                    "account": "claude/system",
                    "until_unix_ms": 9
                }),
            ),
            (
                PartState::Done { at_unix_ms: 5 },
                serde_json::json!({"kind": "done", "at_unix_ms": 5}),
            ),
            (
                PartState::Failed {
                    at_unix_ms: 5,
                    reason: Some("Overloaded".into()),
                },
                serde_json::json!({"kind": "failed", "at_unix_ms": 5, "reason": "Overloaded"}),
            ),
            (
                PartState::Stopped { at_unix_ms: 5 },
                serde_json::json!({"kind": "stopped", "at_unix_ms": 5}),
            ),
            (
                PartState::NotStarted {
                    reason: "Signed out".into(),
                },
                serde_json::json!({"kind": "not_started", "reason": "Signed out"}),
            ),
        ] {
            assert_eq!(serde_json::to_value(&state).unwrap(), json);
            assert_eq!(serde_json::from_value::<PartState>(json).unwrap(), state);
        }
        for (state, json) in [
            (ItemState::Waiting, serde_json::json!({"kind": "waiting"})),
            (ItemState::Working, serde_json::json!({"kind": "working"})),
            (
                ItemState::Back {
                    at_unix_ms: 5,
                    words: Some("Merged.".into()),
                },
                serde_json::json!({"kind": "back", "at_unix_ms": 5, "words": "Merged."}),
            ),
            (
                ItemState::Unfinished,
                serde_json::json!({"kind": "unfinished"}),
            ),
        ] {
            assert_eq!(serde_json::to_value(&state).unwrap(), json);
            assert_eq!(serde_json::from_value::<ItemState>(json).unwrap(), state);
        }
        let later = serde_json::json!({"kind": "added_later", "reason": {"any": 1}});
        assert_eq!(
            serde_json::from_value::<PartState>(later.clone()).unwrap(),
            PartState::Working
        );
        assert_eq!(
            serde_json::from_value::<ItemState>(later).unwrap(),
            ItemState::Working
        );
    }

    #[test]
    fn an_item_stands_where_its_conversation_does_until_it_is_back() {
        let back = ItemState::Back {
            at_unix_ms: 4,
            words: Some("Merged.".into()),
        };
        let conversation = Conversation {
            session: None,
            agent: None,
            provider: Provider::Claude,
            account: None,
            continued: false,
        };
        let out_of_usage = PartState::OutOfUsage {
            account: None,
            until_unix_ms: None,
        };
        for (state, has_conversation, item_state) in [
            (PartState::Starting, true, ItemState::Waiting),
            (PartState::NeedsYou, true, ItemState::Working),
            (out_of_usage.clone(), true, ItemState::Working),
            (out_of_usage, false, ItemState::Waiting),
            (
                PartState::Done { at_unix_ms: 5 },
                true,
                ItemState::Back {
                    at_unix_ms: 5,
                    words: None,
                },
            ),
            (
                PartState::Stopped { at_unix_ms: 5 },
                true,
                ItemState::Unfinished,
            ),
        ] {
            let mut part = Part {
                items: [back.clone(), ItemState::Waiting]
                    .map(|state| PartItem {
                        item: item("/app/.git", "fix"),
                        state,
                    })
                    .into(),
                state: PartState::Waiting { reason: None },
                conversation: has_conversation.then(|| conversation.clone()),
            };
            part.set_state(state.clone());
            assert_eq!(part.state, state);
            let states: Vec<_> = part.items.into_iter().map(|it| it.state).collect();
            assert_eq!(states, [back.clone(), item_state], "{state:?}");
        }
    }

    fn session(number: u128) -> TerminalId {
        TerminalId::from_uuid(Uuid::from_u128(number))
    }

    fn number(session: TerminalId) -> String {
        session.as_uuid().as_u128().to_string()
    }

    /// Assigns `items`, each with who it belongs with, and writes down who
    /// gets which.
    fn assigned(items: &[(&str, &str, Option<Maker>)], each: bool, fresh: bool) -> Vec<String> {
        let items: Vec<_> = items
            .iter()
            .map(|(project, branch, maker)| (item(project, branch), *maker))
            .collect();
        assign(&items, each, fresh)
            .iter()
            .map(|assignment| {
                let to = match assignment.to {
                    Recipient::New => "new".into(),
                    Recipient::Conversation(session) => number(session),
                    Recipient::NewAfter(session) => {
                        format!("after {}", session.map_or("?".into(), number))
                    }
                };
                let items: Vec<_> = assignment
                    .items
                    .iter()
                    .map(|item| item.key.storage_key().replace("branch:", ""))
                    .collect();
                format!("{to}: {}", items.join(" "))
            })
            .collect()
    }

    #[test]
    fn items_go_back_to_a_warm_maker_and_otherwise_to_a_new_conversation() {
        let items = [
            ("/a", "a1", Some(Maker::Warm(session(1)))),
            ("/b", "b1", Some(Maker::Warm(session(2)))),
            ("/a", "a2", None),
            ("/b", "b2", Some(Maker::Warm(session(2)))),
            ("/c", "c1", None),
            ("/c", "c2", None),
        ];
        assert_eq!(
            assigned(&items, true, false),
            ["1: a1", "2: b1 b2", "new: a2", "new: c1", "new: c2"]
        );
        assert_eq!(
            assigned(&items, false, false),
            ["new: a1 a2", "2: b1 b2", "new: c1 c2"],
            "together, only a conversation that made all of a project's"
        );
        assert_eq!(
            assigned(&items, true, true),
            [
                "new: a1", "new: b1", "new: a2", "new: b2", "new: c1", "new: c2"
            ]
        );
        assert_eq!(
            assigned(&items, false, true),
            ["new: a1 a2", "new: b1 b2", "new: c1 c2"]
        );
        assert!(assigned(&[], false, false).is_empty());
    }

    /// Two agents in one checkout undo each other's work.
    #[test]
    fn an_item_somebody_is_at_work_on_gets_no_second_agent() {
        let on_it = Some(Maker::OnIt(session(1)));
        let busy = Some(Maker::Busy(Some(session(2))));
        let warm = Some(Maker::Warm(session(3)));
        let items = [
            ("/a", "a1", on_it),
            ("/a", "a2", warm),
            ("/a", "a3", busy),
            ("/a", "a4", warm),
            ("/a", "a5", busy),
            ("/a", "a6", Some(Maker::Busy(None))),
            ("/b", "b1", on_it),
        ];
        assert_eq!(
            assigned(&items, false, true),
            ["1: a1 b1", "new: a2 a4", "after 2: a3 a5", "after ?: a6"]
        );
        assert_eq!(
            assigned(&items, false, false),
            ["1: a1 b1", "3: a2 a4", "after 2: a3 a5", "after ?: a6"],
            "the rest are one conversation's"
        );
        assert_eq!(
            assigned(&items, true, true),
            [
                "1: a1 b1",
                "new: a2",
                "after 2: a3",
                "new: a4",
                "after 2: a5",
                "after ?: a6"
            ]
        );
    }

    #[test]
    fn an_item_belongs_with_whoever_is_in_its_worktree() {
        let shown = |primary: bool, provider: Option<&str>, state: &str| -> Item {
            serde_json::from_value(serde_json::json!({
                "project": "/app/.git",
                "project_name": "app",
                "key": {"branch": "fix"},
                "branch": "fix",
                "worktree": {
                    "path": "/app/tree",
                    "primary": primary,
                    "locked": false,
                    "created_at_unix_ms": null
                },
                "head": null,
                "comparison": null,
                "dirty": null,
                "pull_request": null,
                "linear": null,
                "sessions": [
                    {
                        "id": session(1),
                        "provider": "Claude",
                        "title": null,
                        "state": "Idle"
                    },
                    {
                        "id": session(2),
                        "provider": provider,
                        "title": null,
                        "state": state
                    }
                ],
                "last_activity": null,
                "error": null,
                "column": "active",
                "derived": "active",
                "pinned": false
            }))
            .unwrap()
        };
        let makers = Makers::default();
        let there = Some(Maker::Busy(Some(session(2))));
        for (primary, provider, state, maker) in [
            (false, Some("Claude"), "Working", there),
            (false, Some("Codex"), "Approval", there),
            (false, Some("Claude"), "Idle", None),
            (false, None, "Working", None),
            (true, Some("Claude"), "Working", None),
        ] {
            let shown = shown(primary, provider, state);
            assert_eq!(
                makers.of(&ItemRef::of(&shown), Some(&shown)),
                maker,
                "{primary} {provider:?} {state}"
            );
        }
        assert_eq!(makers.of(&item("/app/.git", "fix"), None), None);
    }

    #[test]
    fn an_item_belongs_with_the_run_that_has_it_until_that_is_done_with_it() {
        let pull_request = |project: &str, branch: &str, url: &str| ItemRef {
            pull_request: Some(url.into()),
            ..item(project, branch)
        };
        let part = |item: &ItemRef, state: ItemState, session: Option<TerminalId>| Part {
            items: vec![PartItem {
                item: item.clone(),
                state,
            }],
            // What it does with another item leaves this one alone.
            state: PartState::Working,
            conversation: session.map(|session| Conversation {
                session: Some(session),
                agent: None,
                provider: Provider::Claude,
                account: None,
                continued: false,
            }),
        };
        let fix = pull_request("/app/.git", "fix", "https://github.com/me/app/pull/7");
        let back = ItemState::Back {
            at_unix_ms: 5,
            words: None,
        };
        let of = |parts: &[&Part], item: &ItemRef| {
            let makers: Makers = parts.iter().copied().collect();
            makers.of(item, None)
        };

        let working = part(&fix, ItemState::Working, Some(session(1)));
        let known = Some(Maker::Busy(Some(session(1))));
        assert_eq!(of(&[&working], &fix), known);
        assert_eq!(
            of(&[&working], &item("/app/.git", "fix")),
            known,
            "the branch holds other work since, in the same files"
        );
        let elsewhere = pull_request("", "fix", "https://GitHub.com/Me/App/pull/7");
        assert_eq!(of(&[&working], &elsewhere), known);
        let unrelated = pull_request("", "fix", "https://github.com/you/app/pull/7");
        assert_eq!(of(&[&working], &unrelated), None);
        let placeless = part(&elsewhere, ItemState::Waiting, None);
        assert_eq!(of(&[&placeless], &unrelated), None);

        let next = part(&fix, ItemState::Waiting, None);
        assert_eq!(of(&[&next], &fix), Some(Maker::Busy(None)));
        assert_eq!(of(&[&next, &working], &fix), known);
        assert_eq!(of(&[&working, &next], &fix), known);
        for over in [back, ItemState::Unfinished] {
            assert_eq!(of(&[&part(&fix, over, Some(session(1)))], &fix), None);
        }
    }
}
