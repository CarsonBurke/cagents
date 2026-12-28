//! Which prompts the automations answering them are deciding, and which they
//! are done with. Pure bookkeeping: the service feeds it what the sessions
//! show and acts on what it returns, so the races it settles are tested here
//! without a provider.
//!
//! Each prompt has one owner, the automation it was routed to when first
//! seen, and each owner has at most one turn, a firing, at a time. What is
//! settled is settled for every owner: no prompt is decided twice.

use std::collections::{BTreeMap, BTreeSet};

use uuid::Uuid;

use super::written::Shown;
use crate::{
    automations::prompts::{self as shared, MAX_DETAILS_BYTES, MAX_PROMPTS_PER_TURN, PromptRef},
    chat::{self, runtime::names_one_prompt},
    host::model::automation_prompts::{RequestDigest, SettledRequest},
    model::TerminalId,
};

/// A prompt, by the session it stopped and its provider's request ID.
pub(super) type Key = (TerminalId, String);

/// How long a prompt no automation will take up is remembered once no
/// session shows it, in case it reappears, as across a handover or a
/// restart. One still shown is remembered for as long as it waits.
pub(in crate::host::automations) const SETTLED_RETENTION_MS: u64 = 24 * 60 * 60 * 1000;

/// How long what was settled under the ID it had before an update goes on
/// serving once one such prompt was shown under another. A session shows those
/// it waits on one after another, and two can be in the same words.
const RENAMED_FOR_MS: u64 = 5 * 60 * 1000;

/// How long prompts wait after each failed run before their next, and the last
/// for every one after.
const RETRY_AFTER_MS: [u64; 3] = [60 * 1000, 5 * 60 * 1000, 25 * 60 * 1000];

/// How many runs may fail on a prompt right after one on others worked before
/// it is left for the person. Only those are held against it, so an outage
/// however long costs no prompt its answer.
const MAX_OWN_FAILURES: usize = 3;

#[derive(Debug, Clone)]
struct Tracked {
    owner: Uuid,
    request: chat::Request,
    seen_ms: u64,
    reviewing: bool,
    /// How many turns deciding it hung, failed or could not be started.
    failures: usize,
    /// When the last of them was.
    failed_ms: u64,
    /// How many of them followed a turn that worked, and so are likely the
    /// prompt's own doing.
    own_failures: usize,
    /// Whether a turn has worked since the last of them.
    others_decided: bool,
    /// How often its session couldn't be read to begin one.
    unread: usize,
    /// Whether it was already given back by [`Ledger::decide_anew`], for
    /// each [`Why`].
    decided_anew: BTreeSet<Why>,
    /// What its automation was shown before it first was.
    shown: Option<Shown>,
}

impl Tracked {
    fn new(owner: Uuid, request: chat::Request, seen_ms: u64) -> Self {
        Self {
            owner,
            request,
            seen_ms,
            reviewing: false,
            failures: 0,
            failed_ms: 0,
            own_failures: 0,
            others_decided: false,
            unread: 0,
            decided_anew: BTreeSet::new(),
            shown: None,
        }
    }
}

/// Why a prompt is decided again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Why {
    /// The person wrote or took a message back, or the session couldn't be
    /// read to tell.
    Person,
    /// Someone else wrote, or nobody known to be the person.
    Other,
}

/// One firing deciding some of its automation's prompts.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Turn {
    pub(super) firing: Uuid,
    /// Each prompt with how the reply names it, as it was when the turn
    /// started.
    pub(super) prompts: Vec<(String, Key, chat::Request)>,
    /// What each prompt's session had said by then.
    pub(super) shown: BTreeMap<Key, Shown>,
}

/// Whether an automation may still answer a prompt it was asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Claim {
    /// It still waits, unchanged.
    Current,
    /// The person, or the provider, settled or replaced it first.
    Gone,
    /// It was settled before, and stays the person's.
    Settled,
}

/// A prompt waiting in a session, with the automation it goes to.
pub(super) type Routed = (Uuid, TerminalId, chat::Request);

/// How a settled prompt is remembered in memory.
#[derive(Debug, PartialEq)]
enum Kept {
    /// Restored from `automation_prompt_settled` or settled while running.
    Settled(SettledRequest),
    /// Seeded on startup from `automation_prompt_decisions` so a restarted
    /// daemon never re-reviews or re-answers an already-decided prompt.
    Decided { prompt: String, summary: String },
}

#[derive(Debug, Default)]
pub(super) struct Ledger {
    prompts: BTreeMap<Key, Tracked>,
    /// Prompts no automation will take up, and when they were settled. Kept
    /// whether or not the session shows it, until [`SETTLED_RETENTION_MS`].
    settled: BTreeMap<Key, (Kept, u64)>,
    /// Those kept under an ID an update changed that a prompt shown under
    /// another was found to be, and when the first was.
    renamed: BTreeMap<Key, u64>,
    turns: BTreeMap<Uuid, Turn>,
    /// When the prompts of each automation's failed turns are, or were, ready
    /// to be tried again.
    retries: BTreeMap<Uuid, u64>,
}

fn keyed((session, request): (TerminalId, chat::Request)) -> (Key, chat::Request) {
    ((session, request.id.clone()), request)
}

/// Whether `shown` is the prompt remembered as `kept` under the ID it has now.
fn is_kept(kept: &Kept, shown: &chat::Request) -> bool {
    match kept {
        Kept::Settled(request) => is_settled(request, shown),
        Kept::Decided { prompt, summary } => {
            names_one_prompt(&shown.id)
                || (shared::title(shown) == *prompt
                    && (summary.is_empty() || shared::summary(shown) == *summary))
        }
    }
}

/// Whether `shown` is the prompt that was settled as `kept` under the ID it
/// has now.
pub(super) fn is_settled(kept: &SettledRequest, shown: &chat::Request) -> bool {
    // Such an ID is made from the whole request. What is shown of a large one
    // may be cut shorter, by how much else waits.
    if names_one_prompt(&shown.id) {
        return true;
    }
    match kept {
        // Another version may word the same prompt otherwise, which a digest
        // can't tell from another prompt: either is left to the person.
        SettledRequest::Digest(kept) => {
            !kept.is_of_this_version() || *kept == RequestDigest::of(shown)
        }
        SettledRequest::Whole(kept) => same_prompt(kept, shown),
    }
}

/// Whether `shown` is the prompt kept as `kept` under `id`, for a reader that
/// keeps no ledger. One that another version kept may be shown under another ID
/// since, so any it may be stays settled.
pub(super) fn stays_settled(id: &str, kept: &SettledRequest, shown: &chat::Request) -> bool {
    if id == shown.id {
        return is_settled(kept, shown);
    }
    let older = match kept {
        SettledRequest::Digest(kept) => !kept.is_of_this_version(),
        SettledRequest::Whole(_) => true,
    };
    older && may_be_settled(id, kept, shown)
}

/// Whether `shown` may be the prompt that was settled as `kept` under `id`,
/// though an update shows it under another. A provider's own IDs were shown
/// before; an ID made here changes with the words a version puts it in.
fn may_be_settled(id: &str, kept: &SettledRequest, shown: &chat::Request) -> bool {
    match kept {
        SettledRequest::Digest(kept) => {
            !(names_one_prompt(id) && kept.is_of_this_version()) && kept.may_be_of(shown)
        }
        SettledRequest::Whole(kept) => same_prompt(kept, shown),
    }
}

/// Whether `shown` is the prompt kept as `kept`, though an update or a
/// restart changed how cagents words it. A provider reuses IDs, so the ID
/// both have says too little; what the agent itself said has to match.
fn same_prompt(kept: &chat::Request, shown: &chat::Request) -> bool {
    if kept == shown {
        return true;
    }
    // The names and terms of the answers may change, and answers be added.
    let offered = |kept: &chat::Choice| shown.actions.iter().any(|now| now.id == kept.id);
    if is_tool_approval_before_it_said_so(kept, shown) {
        return kept.actions.iter().all(offered);
    }
    if kept.kind != shown.kind
        || kept.title != shown.title
        || kept.fields != shown.fields
        || !kept.actions.iter().all(offered)
    {
        return false;
    }
    match (&kept.subject, &shown.subject) {
        // Each daemon writes a change too large to carry to a file anew.
        (Some(before), Some(now)) => {
            kept.actions == shown.actions
                && kept.description == shown.description
                && **before
                    == chat::Subject {
                        whole: before.whole.clone(),
                        ..(**now).clone()
                    }
        }
        // Kept before requests had a subject. What is no command, such as a
        // change of an unknown kind, wasn't in the description then.
        (None, Some(now)) => {
            let command = now.changes.is_empty() && now.unshown.is_empty();
            kept.description.contains(&now.reason)
                && (!command || kept.description.contains(&now.literal))
        }
        // A line may have been added, such as which server asks.
        (None, None) => shown
            .description
            .strip_prefix(&kept.description)
            .is_some_and(|added| added.is_empty() || added.starts_with('\n')),
        (Some(_), None) => false,
    }
}

/// Whether `kept` is Codex's request to use an MCP tool as 0.2.19 and earlier
/// worded it, by its message alone, and `shown` the same one, which now says
/// which tool it is.
fn is_tool_approval_before_it_said_so(kept: &chat::Request, shown: &chat::Request) -> bool {
    const CHILD: &str = "Child agent · ";
    kept.kind == chat::RequestKind::Consent
        && shown.kind == chat::RequestKind::Approval
        && kept.title.trim_start_matches(CHILD) == "MCP server request"
        && kept.title.starts_with(CHILD) == shown.title.starts_with(CHILD)
        && kept.fields.is_empty()
        && shown.fields.is_empty()
        && shown
            .subject
            .as_ref()
            .is_some_and(|now| now.reason.trim() == kept.description.trim())
}

impl Ledger {
    /// Starts from prompts settled before, as the store kept them. Nothing
    /// kept them fresh while the daemon was down, so each has a while from
    /// `now_ms` for its session to show it again.
    pub(super) fn restore(
        &mut self,
        settled: impl IntoIterator<Item = (Key, SettledRequest, u64)>,
        now_ms: u64,
    ) {
        for (key, request, at_ms) in settled {
            let at_ms = at_ms.max(now_ms.saturating_sub(SETTLED_RETENTION_MS / 2));
            self.settled.insert(key, (Kept::Settled(request), at_ms));
        }
    }

    /// Seeds prompts that already have a committed decision before startup so
    /// a restarted daemon never re-reviews or re-answers them, without
    /// overwriting a full settled record from `automation_prompt_settled`.
    pub(super) fn restore_decided(
        &mut self,
        decided: impl IntoIterator<Item = (Key, String, String, u64)>,
        now_ms: u64,
    ) {
        for (key, prompt, summary, at_ms) in decided {
            if self.settled.contains_key(&key) {
                continue;
            }
            let at_ms = at_ms.max(now_ms.saturating_sub(SETTLED_RETENTION_MS / 2));
            self.settled
                .insert(key, (Kept::Decided { prompt, summary }, at_ms));
        }
    }

    /// Adopts prompts settled in the store outside the ledger (for example,
    /// when an automation is enabled/disabled or a session is opted back in),
    /// without resetting the age of prompts already known or disturbing a
    /// differently-worded prompt reusing the same ID.
    pub(super) fn adopt_settled(
        &mut self,
        settled: impl IntoIterator<Item = (Key, SettledRequest, u64)>,
    ) {
        for (key, request, at_ms) in settled {
            if let Some(tracked) = self.prompts.get(&key) {
                if !is_settled(&request, &tracked.request) {
                    continue;
                }
                self.prompts.remove(&key);
            }
            let incoming = Kept::Settled(request);
            let keep_existing = self
                .settled
                .get(&key)
                .is_some_and(|(existing, existing_at)| {
                    matches!(existing, Kept::Settled(_))
                        && (*existing_at > at_ms
                            || (*existing == incoming && *existing_at >= at_ms))
                });
            if !keep_existing {
                self.settled.insert(key, (incoming, at_ms));
            }
        }
    }

    /// Takes in every prompt the sessions wait on now: those an automation
    /// may answer in `pending`, with the automation each goes to, and those
    /// none may in `withheld`, such as a session answering is turned off
    /// for, which are settled at once. A prompt no longer shown is
    /// forgotten; one that reappears, as across a session's handover, is
    /// decided afresh. Returns the prompts the store should keep settled:
    /// the withheld ones, and those settled before that it should keep
    /// longer.
    pub(super) fn observe(
        &mut self,
        pending: impl IntoIterator<Item = Routed>,
        withheld: impl IntoIterator<Item = (TerminalId, chat::Request)>,
        now_ms: u64,
    ) -> Vec<(Key, chat::Request)> {
        let pending: BTreeMap<Key, (Uuid, chat::Request)> = pending
            .into_iter()
            .map(|(owner, session, request)| {
                let (key, request) = keyed((session, request));
                (key, (owner, request))
            })
            .collect();
        let withheld: BTreeMap<Key, chat::Request> = withheld.into_iter().map(keyed).collect();
        let mut newly_settled = self.take_renamed(
            pending
                .iter()
                .map(|(key, (_, request))| (key, request))
                .chain(&withheld),
            now_ms,
        );
        // A provider may reuse an ID for a later request, as a restarted
        // adapter can; that is a new prompt, so only the same request stays
        // what it was, in the words it has now. One still shown stays settled
        // however long it waits; only one gone is forgotten, after a while.
        let shown = |key: &Key| {
            pending
                .get(key)
                .map(|(_, request)| request)
                .or_else(|| withheld.get(key))
        };
        self.settled
            .retain(|key, (request, at_ms)| match shown(key) {
                Some(current) if is_kept(request, current) => {
                    // Kept fresh in the store too, which forgets by age and
                    // needs only this version's digest of what is shown again.
                    let as_kept_now = matches!(
                        request,
                        Kept::Settled(SettledRequest::Digest(kept)) if kept.is_of_this_version()
                    );
                    if !as_kept_now || now_ms.saturating_sub(*at_ms) >= SETTLED_RETENTION_MS / 2 {
                        *request = Kept::Settled(SettledRequest::of(current));
                        *at_ms = now_ms;
                        newly_settled.push((key.clone(), current.clone()));
                    }
                    true
                }
                Some(_) => false,
                None => now_ms.saturating_sub(*at_ms) < SETTLED_RETENTION_MS,
            });
        self.prompts
            .retain(|key, tracked| shown(key) == Some(&tracked.request));
        for (key, request) in withheld {
            if self.settled.contains_key(&key) {
                continue;
            }
            self.prompts.remove(&key);
            self.settled.insert(
                key.clone(),
                (Kept::Settled(SettledRequest::of(&request)), now_ms),
            );
            newly_settled.push((key, request));
        }
        for (key, (owner, request)) in pending {
            if self.settled.contains_key(&key) {
                continue;
            }
            // A prompt keeps the automation it went to first.
            self.prompts
                .entry(key)
                .or_insert_with(|| Tracked::new(owner, request, now_ms));
        }
        newly_settled
    }

    /// Keeps settled each of `shown` that was settled under another ID before
    /// an update, and returns them.
    fn take_renamed<'a>(
        &mut self,
        shown: impl IntoIterator<Item = (&'a Key, &'a chat::Request)>,
        now_ms: u64,
    ) -> Vec<(Key, chat::Request)> {
        let shown: BTreeMap<&Key, &chat::Request> = shown.into_iter().collect();
        let settled = &mut self.settled;
        self.renamed.retain(|key, since_ms| {
            // It was another prompt after all, and is still waiting itself.
            if let (Some(current), Some((kept, _))) = (shown.get(key), settled.get(key))
                && is_kept(kept, current)
            {
                return false;
            }
            let serves = now_ms.saturating_sub(*since_ms) < RENAMED_FOR_MS;
            if !serves {
                settled.remove(key);
            }
            serves
        });
        let mut newly_settled = Vec::new();
        for (&key, &request) in &shown {
            if !names_one_prompt(&key.1)
                || self.settled.contains_key(key)
                || self.prompts.contains_key(key)
            {
                continue;
            }
            let kept: Vec<Key> = self
                .settled
                .range((key.0, String::new())..)
                .take_while(|((session, _), _)| *session == key.0)
                .filter(|(kept_key, (kept, _))| {
                    let Kept::Settled(kept) = kept else {
                        return false;
                    };
                    !shown.contains_key(kept_key) && may_be_settled(&kept_key.1, kept, request)
                })
                .map(|(kept, _)| kept.clone())
                .collect();
            if kept.is_empty() {
                continue;
            }
            for kept in kept {
                // However old, it serves for that while.
                if let Some((_, at_ms)) = self.settled.get_mut(&kept) {
                    *at_ms = now_ms;
                }
                self.renamed.entry(kept).or_insert(now_ms);
            }
            self.settled.insert(
                key.clone(),
                (Kept::Settled(SettledRequest::of(request)), now_ms),
            );
            newly_settled.push((key.clone(), request.clone()));
        }
        newly_settled
    }

    /// Settles each of `shown` that no automation tracks or settled yet,
    /// without deciding it, as when an automation is turned on: what
    /// already waits is the person's.
    pub(super) fn settle_untracked(
        &mut self,
        shown: impl IntoIterator<Item = (TerminalId, chat::Request)>,
        now_ms: u64,
    ) -> Vec<(Key, chat::Request)> {
        let mut settled = Vec::new();
        for (key, request) in shown.into_iter().map(keyed) {
            // One settled before its ID was used again says nothing of this one.
            let known = self
                .settled
                .get(&key)
                .is_some_and(|(kept, _)| is_kept(kept, &request));
            if known || self.prompts.contains_key(&key) {
                continue;
            }
            self.settled.insert(
                key.clone(),
                (Kept::Settled(SettledRequest::of(&request)), now_ms),
            );
            settled.push((key, request));
        }
        settled
    }

    /// Gives `owner` each of `waiting` that was left for the person, and has it
    /// try those it failed on without waiting any longer, as the person asked.
    /// Returns those given back, which the store is to forget as settled.
    pub(super) fn take_back(
        &mut self,
        owner: Uuid,
        waiting: impl IntoIterator<Item = (TerminalId, chat::Request)>,
        now_ms: u64,
    ) -> Vec<Key> {
        if let Some(ready) = self.retries.get_mut(&owner) {
            *ready = (*ready).min(now_ms);
        }
        let mut given = Vec::new();
        for (key, request) in waiting.into_iter().map(keyed) {
            if self.settled.remove(&key).is_none() {
                continue;
            }
            self.prompts
                .insert(key.clone(), Tracked::new(owner, request, now_ms));
            given.push(key);
        }
        given
    }

    /// The prompts each automation's next turn should decide, oldest first:
    /// those not being decided already, for every automation without a turn.
    ///
    /// A prompt whose turn failed waits a while, then is decided alone:
    /// whichever made the turn fail takes no other with it. It takes its place
    /// among the new ones by when it became ready again, so the two take
    /// turns and neither starves the other. The one tried longest ago goes
    /// first.
    pub(super) fn due(&self, now_ms: u64) -> BTreeMap<Uuid, Vec<(Key, chat::Request)>> {
        let mut owners: BTreeMap<Uuid, Vec<(&Key, &Tracked)>> = BTreeMap::new();
        for (key, tracked) in &self.prompts {
            if !tracked.reviewing && !self.turns.contains_key(&tracked.owner) {
                owners
                    .entry(tracked.owner)
                    .or_default()
                    .push((key, tracked));
            }
        }
        owners
            .into_iter()
            .filter_map(|(owner, mut waiting)| {
                waiting.sort_by_key(|(key, tracked)| {
                    let failed = tracked.failures > 0;
                    (failed, tracked.failed_ms, tracked.seen_ms, *key)
                });
                let new = waiting.partition_point(|(_, tracked)| tracked.failures == 0);
                let ready = self.retries.get(&owner).copied().unwrap_or(0);
                let retries = new < waiting.len()
                    && ready <= now_ms
                    && waiting[..new]
                        .first()
                        .is_none_or(|(_, oldest)| ready < oldest.seen_ms);
                let due = if retries {
                    &waiting[new..=new]
                } else {
                    // The oldest always goes, however long it is.
                    let mut details = 0;
                    let fits = waiting[..new.min(MAX_PROMPTS_PER_TURN)]
                        .iter()
                        .take_while(|(_, tracked)| {
                            let first = details == 0;
                            details += tracked.request.description.len().max(1);
                            first || details <= MAX_DETAILS_BYTES
                        })
                        .count();
                    &waiting[..fits]
                };
                let due: Vec<_> = due
                    .iter()
                    .map(|(key, tracked)| ((*key).clone(), tracked.request.clone()))
                    .collect();
                (!due.is_empty()).then_some((owner, due))
            })
            .collect()
    }

    pub(super) fn turn(&self, owner: Uuid) -> Option<&Turn> {
        self.turns.get(&owner)
    }

    /// Every automation with a turn, and its turn.
    pub(super) fn turns(&self) -> Vec<(Uuid, Turn)> {
        self.turns
            .iter()
            .map(|(owner, turn)| (*owner, turn.clone()))
            .collect()
    }

    /// Records that `turn` now decides its prompts, for `owner`. One trying a
    /// prompt again puts the others to try behind the new ones waiting now.
    pub(super) fn begin(&mut self, owner: Uuid, turn: Turn, now_ms: u64) {
        debug_assert!(
            !self.turns.contains_key(&owner),
            "one turn at a time for each automation"
        );
        for (_, key, _) in &turn.prompts {
            if let Some(tracked) = self.prompts.get_mut(key) {
                tracked.reviewing = true;
                if tracked.failures > 0 {
                    self.retries.insert(owner, now_ms);
                }
            }
        }
        self.turns.insert(owner, turn);
    }

    /// Ends `owner`'s turn. The caller then claims or gives back each of its
    /// prompts; none is decided twice.
    pub(super) fn end_turn(&mut self, owner: Uuid) -> Option<Turn> {
        self.turns.remove(&owner)
    }

    /// Gives a prompt of a turn an update stopped back to its automation,
    /// which is no fault of the prompt's. False when it no longer waits on
    /// that turn.
    pub(super) fn give_back(&mut self, key: &Key, request: &chat::Request) -> bool {
        if !self.is_current(key, request) {
            return false;
        }
        self.prompts.get_mut(key).expect("current").reviewing = false;
        true
    }

    /// Gives a prompt back to its automation to decide on what its session
    /// says now, as when the person wrote there since the automation was
    /// `shown` it. Only once for each `why`, so that it doesn't go round while
    /// they keep writing: false after that, or when it no longer waits on a
    /// turn.
    pub(super) fn decide_anew(
        &mut self,
        key: &Key,
        request: &chat::Request,
        shown: Shown,
        why: Why,
    ) -> bool {
        if !self.is_current(key, request) {
            return false;
        }
        let tracked = self.prompts.get_mut(key).expect("current");
        if !tracked.decided_anew.insert(why) {
            return false;
        }
        tracked.shown.get_or_insert(shown);
        tracked.reviewing = false;
        true
    }

    /// What the automation was shown with a prompt it is to decide again,
    /// before it first was: the next turn has to hold what came since.
    pub(super) fn shown(&self, key: &Key) -> Option<Shown> {
        self.prompts.get(key)?.shown.clone()
    }

    /// As [`Self::retry`], for a prompt whose session couldn't be read. False
    /// too once it couldn't be after the longest wait: that rarely mends.
    pub(super) fn retry_unread(&mut self, key: &Key, request: &chat::Request, now_ms: u64) -> bool {
        if let Some(tracked) = self.prompts.get_mut(key) {
            tracked.unread += 1;
            if tracked.unread > RETRY_AFTER_MS.len() {
                return false;
            }
        }
        self.retry(key, request, now_ms)
    }

    /// Gives a prompt whose turn hung, failed or could not be started back to
    /// its automation, to decide alone after a while. False when it no longer
    /// waits, or reached [`MAX_OWN_FAILURES`].
    pub(super) fn retry(&mut self, key: &Key, request: &chat::Request, now_ms: u64) -> bool {
        let Some(tracked) = self
            .prompts
            .get_mut(key)
            .filter(|tracked| tracked.request == *request)
        else {
            return false;
        };
        let wait = RETRY_AFTER_MS[tracked.failures.min(RETRY_AFTER_MS.len() - 1)];
        let ready = self.retries.entry(tracked.owner).or_default();
        *ready = (*ready).max(now_ms.saturating_add(wait));
        tracked.failures += 1;
        tracked.failed_ms = now_ms;
        tracked.own_failures += usize::from(std::mem::take(&mut tracked.others_decided));
        let again = tracked.own_failures < MAX_OWN_FAILURES;
        tracked.reviewing &= !again;
        again
    }

    /// Takes up `owner`'s failed prompts without waiting any longer, one of
    /// its turns having worked.
    pub(super) fn recovered(&mut self, owner: Uuid, now_ms: u64) {
        if let Some(ready) = self.retries.get_mut(&owner) {
            *ready = (*ready).min(now_ms);
        }
        for tracked in self.prompts.values_mut() {
            if tracked.owner == owner {
                tracked.others_decided = true;
            }
        }
    }

    /// Whether any prompt `owner`'s turn decides can still be answered.
    pub(super) fn turn_is_live(&self, owner: Uuid) -> bool {
        self.turns.get(&owner).is_some_and(|turn| {
            turn.prompts
                .iter()
                .any(|(_, key, request)| self.is_current(key, request))
        })
    }

    /// Whether `request` still waits, unchanged, on a turn.
    pub(super) fn is_current(&self, key: &Key, request: &chat::Request) -> bool {
        self.prompts
            .get(key)
            .is_some_and(|tracked| tracked.reviewing && tracked.request == *request)
    }

    /// Whether its automation may answer `expected` now, its turn having
    /// ended. A current prompt is settled by this claim, whatever comes of
    /// the answer: no prompt is taken up twice.
    pub(super) fn claim(&mut self, key: &Key, expected: &chat::Request, now_ms: u64) -> Claim {
        if self.is_current(key, expected) {
            let tracked = self.prompts.remove(key).expect("current");
            self.settled.insert(
                key.clone(),
                (Kept::Settled(SettledRequest::of(&tracked.request)), now_ms),
            );
            Claim::Current
        } else if self
            .settled
            .get(key)
            .is_some_and(|(request, _)| is_kept(request, expected))
        {
            Claim::Settled
        } else {
            Claim::Gone
        }
    }

    /// Settles a prompt no turn could be started for, so that it is not
    /// taken up again. True when it was still waiting.
    pub(super) fn settle(&mut self, key: &Key, expected: &chat::Request, now_ms: u64) -> bool {
        let waiting = self
            .prompts
            .get(key)
            .is_some_and(|tracked| tracked.request == *expected);
        if waiting {
            self.prompts.remove(key);
            self.settled.insert(
                key.clone(),
                (Kept::Settled(SettledRequest::of(expected)), now_ms),
            );
        }
        waiting
    }

    /// Stops `owner` deciding anything, as when it is turned off or edited:
    /// the prompts that went to it stay the person's, and its turn, if any,
    /// is returned for its prompts to be recorded.
    pub(super) fn disarm(
        &mut self,
        owner: Uuid,
        now_ms: u64,
    ) -> (Option<Turn>, Vec<(Key, chat::Request)>) {
        let turn = self.turns.remove(&owner);
        self.retries.remove(&owner);
        let mut settled = Vec::new();
        self.prompts.retain(|key, tracked| {
            if tracked.owner != owner {
                return true;
            }
            settled.push((key.clone(), tracked.request.clone()));
            false
        });
        for (key, request) in &settled {
            self.settled.insert(
                key.clone(),
                (Kept::Settled(SettledRequest::of(request)), now_ms),
            );
        }
        (turn, settled)
    }

    /// Every prompt a turn is deciding now.
    pub(super) fn deciding(&self) -> Vec<PromptRef> {
        self.which(|tracked| tracked.reviewing)
    }

    /// Every prompt a failed turn gave back that waits to be tried again.
    pub(super) fn retrying(&self) -> Vec<PromptRef> {
        self.which(|tracked| !tracked.reviewing && tracked.failures > 0)
    }

    fn which(&self, which: impl Fn(&Tracked) -> bool) -> Vec<PromptRef> {
        self.prompts
            .iter()
            .filter(|(_, tracked)| which(tracked))
            .map(|((session, request), _)| PromptRef {
                session: *session,
                request_id: request.clone(),
            })
            .collect()
    }

    /// Whether a turn is under way or a prompt waits on its first.
    pub(super) fn is_active(&self) -> bool {
        !self.turns.is_empty() || self.prompts.values().any(|tracked| tracked.failures == 0)
    }
}

#[cfg(test)]
#[path = "ledger_tests.rs"]
mod tests;
