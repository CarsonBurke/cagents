//! Reads a page of a session's conversation from its provider's own saved
//! history, whether or not the provider is still running.
//!
//! The history is located from the session's launch alone: its provider,
//! conversation ID, working directory and account home. A caller names a
//! session, never a file. Reading confers no control, like listing.

use super::{SharedHost, directory};
use crate::host::file_revision::{FileRevision, modified_unix_ms};
use crate::{
    agent::Provider,
    agent_execution::{
        Agent, Authority, HostedSession, Lineage, Origin, Placement, ResultSummary, State, Surface,
        directory::{
            Delegation, Entry as DirectoryEntry, Member, Owner, Relation, Scope,
            Surface as DirectorySurface,
        },
        transcript::{
            Builder, Entry, MAX_LIMIT, NO_SESSION, Page, Query, matches_cursor,
            search::{self, Finder, Found, MAX_CONTEXT, Outcome, Wanted},
        },
    },
    chat::{
        self, Item, ItemContent, Launch, Phase, Role,
        protocol::codex::rollout::{After, Batch, CursorHints, Ending, IdHint, IdHints, Rollout},
        run_again::Given,
    },
    host::model::{Holds, Told, UNNAMED_CODEX_TURN},
    model::{MIN_ID_PREFIX, TerminalId},
    update::in_flight::ResumePoint,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex, atomic::AtomicBool},
};

mod antigravity;
mod json_lines;
mod last_mode;
mod muse;
mod opencode;

pub(super) use last_mode::last_mode;
pub(in crate::host) use last_mode::{LastModel, last_model};

/// The Codex turn a run key names.
enum CodexTurn<'a> {
    /// The one that a message with this ID began.
    AskedAs(&'a str),
    /// The one asked for then, by a service that ended later, both in Unix
    /// milliseconds.
    AskedAt {
        asked_ms: u64,
        service_ended_ms: u64,
    },
}

impl<'a> CodexTurn<'a> {
    fn of(key: &'a str) -> Option<Self> {
        if let Some(times) = key.strip_prefix(UNNAMED_CODEX_TURN) {
            let (asked, service_ended) = times.split_once(':')?;
            Some(Self::AskedAt {
                asked_ms: asked.parse().ok()?,
                service_ended_ms: service_ended.parse().ok()?,
            })
        } else {
            key.strip_prefix("codex:").map(Self::AskedAs)
        }
    }
}

/// Provider history pages read for one reply before it stops with a cursor.
const MAX_PAGES: usize = 4_096;

pub(super) fn read(host: &SharedHost, authority: &Authority, query: Query) -> Result<Page, String> {
    if query.limit == 0 || query.limit > MAX_LIMIT {
        return Err(format!("A page holds between 1 and {MAX_LIMIT} messages"));
    }
    let conversation = locate(host, authority, &query.session)?;
    let (modified, (entries, earlier)) =
        conversation
            .source
            .page(host.rollouts(), &query, |item| conversation.recognize(item))?;
    Ok(Page {
        session: conversation.read(modified),
        entries,
        earlier,
    })
}

/// A session's conversation, found but not read yet.
pub(in crate::host) struct Located {
    session: Member,
    source: Source,
    recognizer: Option<Arc<crate::agent_execution::mailbox::Recognizer>>,
}

impl Located {
    /// `item` as it is told, if that is not as the provider saved it.
    fn recognize(&self, item: &Item) -> Option<Item> {
        chat::internal_prompt(item)
            .map(|content| Item {
                content,
                ..item.clone()
            })
            .or_else(|| {
                self.recognizer
                    .as_ref()
                    .and_then(|seal| seal.recognized(item))
            })
    }

    /// The session, once its conversation was read as last `modified` then.
    fn read(mut self, modified: Option<u64>) -> Member {
        self.session.active_at = modified;
        self.source.head(&mut self.session);
        self.session
    }

    /// Reads the part of it that `wanted` asks for.
    pub(in crate::host) fn find(self, host: &SharedHost, wanted: &Wanted) -> Result<Found, String> {
        if wanted.limit == 0 || wanted.limit > MAX_LIMIT {
            return Err(format!("A page holds between 1 and {MAX_LIMIT} messages"));
        }
        if wanted.context > MAX_CONTEXT {
            return Err(format!(
                "A match shows at most {MAX_CONTEXT} messages on each side"
            ));
        }
        let pattern = wanted.find.as_ref().map(compiled).transpose()?;
        let (modified, found) =
            self.source
                .find(host.rollouts(), wanted, pattern.as_ref(), |item| {
                    self.recognize(item)
                })?;
        Ok(Found {
            page: Page {
                session: self.read(modified),
                entries: found.entries,
                earlier: found.earlier,
            },
            marks: found.marks,
            later: found.later,
            out_of_time: found.out_of_time,
            reached: found.reached,
        })
    }
}

fn compiled(pattern: &search::Pattern) -> Result<regex::Regex, String> {
    if pattern.text.is_empty() {
        return Err("Give the text to look for".into());
    }
    let expression = if pattern.regex {
        pattern.text.clone()
    } else {
        regex::escape(&pattern.text)
    };
    regex::RegexBuilder::new(&expression)
        .case_insensitive(true)
        .multi_line(true)
        .build()
        .map_err(|error| format!("Cannot search for {:?}: {error}", pattern.text))
}

/// Finds the conversation of the session named `handle`, or of the one that
/// took its place.
pub(in crate::host) fn locate(
    host: &SharedHost,
    authority: &Authority,
    handle: &str,
) -> Result<Located, String> {
    let refused = match locate_current(host, authority, handle) {
        Err(refused) if refused.starts_with(NO_SESSION) => refused,
        located => return located,
    };
    let registry = super::registry(host)?;
    for id in super::resume::successors(&registry, handle)? {
        match locate_current(host, authority, &id.to_string()) {
            Err(refused) if refused.starts_with(NO_SESSION) => {}
            located => return located,
        }
    }
    Err(refused)
}

/// Finds the conversation of a session listed now.
fn locate_current(
    host: &SharedHost,
    authority: &Authority,
    handle: &str,
) -> Result<Located, String> {
    let mut listing = directory::list(
        host,
        authority,
        directory::Wanted::Scope(Scope::All),
        true,
        true,
    )?;
    let durable_consoles = add_saved_consoles(host, authority, &mut listing, handle)?;
    add_exited_terminals(host, &mut listing)?;
    // A conversation is also named by its provider's own ID, as the
    // provider's files and resume commands show it.
    let mut conversations: HashMap<TerminalId, String> = listing
        .saved
        .iter()
        .filter_map(|(id, launch)| Some((*id, launch.session_id.clone()?)))
        .collect();
    let bound_consoles: HashSet<_> = listing
        .members()
        .filter(|member| member.session.surface == DirectorySurface::Terminal)
        .map(|member| member.session.id)
        .filter(|id| durable_consoles.contains(id))
        .collect();
    for (id, conversation) in host.chat_presentation().conversation_ids(&bound_consoles) {
        conversations.insert(id, conversation);
    }
    // A terminal's agent is named by the conversation it was last seen in.
    for (id, hint) in host.presentation().last_agent_hints() {
        if let Some((_, conversation)) = hinted_conversation(&hint) {
            conversations.entry(id).or_insert(conversation);
        }
    }
    let origin = super::checked_caller(host, authority)
        .ok()
        .map(|(origin, _)| origin);
    let named = named_agents(host, handle)?;
    let session = resolve(
        &listing,
        &conversations,
        &durable_consoles,
        &named,
        origin.as_ref(),
        handle,
    )?;
    let id = session.session.id;
    let saved = listing.saved.get(&id);
    let source = match saved.filter(|_| session.session.surface == DirectorySurface::Terminal) {
        // The durable binding selected this launch, even if the daemon
        // attaches a runtime while the read is in progress.
        Some(launch) => Source {
            launch: launch.clone(),
            agent_seen: None,
        },
        None => source(host, id, true, saved)?,
    };
    Ok(Located {
        recognizer: super::mailbox::recognizer(host, id),
        session,
        source,
    })
}

/// Capture the newest visible transcript position without listing sessions.
/// A terminal cagents sees no agent in has none: its last conversation is not
/// that of whatever is running there now.
pub(super) fn latest_item(host: &SharedHost, id: TerminalId) -> Option<String> {
    let source = source(host, id, true, None).ok()?;
    if source.agent_seen == Some(false) {
        return None;
    }
    // Its chat names what OpenCode says as the stream does, and its database
    // names it otherwise, so nothing could be found by that name.
    if source.launch.provider == Provider::OpenCode {
        return None;
    }
    let rollouts = host.rollouts();
    let query = Query {
        session: id.to_string(),
        before: None,
        limit: 1,
        tools: true,
        full: false,
    };
    let (_, (mut entries, _)) = source.page(rollouts, &query, |_| None).ok()?;
    entries.pop().map(|entry| entry.id)
}

/// What the turn of `chat`'s conversation that the run key `key` names said
/// and used, as its provider saved it. `None` where the provider doesn't save
/// which prompt a run sent, or never had this one.
///
/// Codex counts what its whole conversation used, and goes on counting there
/// when it is opened again, so only Claude's tokens are read. No transcript
/// says what a turn cost.
pub(super) fn turn(
    host: &SharedHost,
    chat: &chat::Session,
    key: &str,
) -> Result<Option<SavedTurn>, String> {
    source(host, chat.id, false, Some(&chat.launch))?.turn(key)
}

/// Whether `chat`'s conversation certainly has the prompt of the turn that the
/// run key `key` names, as its provider saved it. An error where that can't be
/// read, and `None` where this provider's never tells.
pub(super) fn has_prompt(
    host: &SharedHost,
    chat: &chat::Session,
    key: &str,
) -> Result<Option<bool>, String> {
    source(host, chat.id, false, Some(&chat.launch))?.has_prompt(key)
}

/// Which instructions of the automation whose chat it is a conversation has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Instructions {
    /// Word for word those of the next run, with none given after them.
    Same,
    /// Others were given last.
    Others,
    /// Maybe some, which can't be told any more: what came before was
    /// summarized, or taken back.
    Unclear,
    /// None.
    Missing,
}

/// What `chat`'s conversation, as its provider saved it, still has of what
/// `told` says it was given. An error where that can't be read. It takes a
/// while for a long conversation, so the caller holds no lock on the registry.
pub(super) fn instructions(
    host: &SharedHost,
    chat: &chat::Session,
    told: &Told,
) -> Result<Instructions, String> {
    source(host, chat.id, false, Some(&chat.launch))?.instructions(host.rollouts(), told)
}

pub(super) struct SavedTurn {
    pub(super) did: ResultSummary,
    /// How its run ends with it, where the provider saved that. Only Codex
    /// does, for a turn it completed with an answer, and for one it stopped if
    /// nothing else tells whether it was asked to.
    pub(super) ended: Option<State>,
}

/// `items`, oldest first, as the reply they make: what the agent said without
/// its reasoning and its notes on the way, as a live turn reports it.
fn reply<'a>(items: impl Iterator<Item = &'a Item>) -> String {
    let mut reply = String::new();
    for item in items {
        if let ItemContent::Text {
            text,
            thinking: false,
            phase: Phase::Final,
        } = &item.content
            && item.role == Role::Assistant
        {
            if !reply.is_empty() {
                reply.push_str("\n\n");
            }
            reply.push_str(text);
        }
    }
    reply
}

/// What `chat`'s agent said once the turn of the run key `key` was over, as it
/// was told what the subagents it had left at work found, before what its run
/// `said` until then; see [`later_reply`]. Only Claude tells its agent in turns
/// of their own.
pub(super) fn after_turn(
    host: &SharedHost,
    chat: &chat::Session,
    key: &str,
    said: &str,
) -> Result<Option<String>, String> {
    let Some(prompt) = key.strip_prefix("claude:") else {
        return Ok(None);
    };
    let source = source(host, chat.id, false, Some(&chat.launch))?;
    let Some(items) = source.read_claude(|history| after_prompt(history, prompt))? else {
        return Ok(None);
    };
    let recognizer = super::mailbox::recognizer(host, chat.id);
    Ok(later_reply(&items, said, |item| {
        // A person's prompt that it was given again is still theirs.
        matches!(
            crate::chat::internal_prompt(item),
            Some(crate::chat::ItemContent::Delivery { .. })
        ) || recognizer
            .as_ref()
            .is_some_and(|seal| seal.recognized(item).is_some())
    }))
}

/// The replies in `items`, which follow the last prompt of a run that `said`
/// something by the end of its own turn, as one text: the last reply, then the
/// earlier ones, newest first, then what the run said. The last may only add to
/// a fuller report before it, so none is left out. A reply ends where something
/// was `delivered` to the agent.
///
/// `None` if the agent said nothing after the run's own turn, or a person wrote
/// to it, whom it may have answered instead.
fn later_reply(items: &[Item], said: &str, delivered: impl Fn(&Item) -> bool) -> Option<String> {
    let mut turns = vec![Vec::new()];
    // System items tell only the reader something, such as that the context was
    // compacted or a request failed.
    for item in items.iter().filter(|item| item.role != Role::System) {
        if matches!(item.content, ItemContent::Delivery { .. }) || delivered(item) {
            turns.push(Vec::new());
        } else if item.role == Role::User
            && matches!(
                item.content,
                ItemContent::Text { .. } | ItemContent::Image { .. }
            )
        {
            return None;
        } else if let Some(turn) = turns.last_mut() {
            turn.push(item);
        }
    }
    let replies: Vec<_> = turns
        .into_iter()
        .map(|items| reply(items.into_iter()))
        .collect();
    // Something delivered during the run's own turn parts here what it said as
    // one text.
    let said = said.trim_end();
    let mut own = 1;
    let mut joined = String::new();
    for (at, reply) in replies.iter().enumerate() {
        if !joined.is_empty() && !reply.is_empty() {
            joined.push_str("\n\n");
        }
        joined.push_str(reply);
        if said.ends_with(joined.trim_end()) {
            own = at + 1;
        }
    }
    let mut later = replies
        .into_iter()
        .skip(own)
        .filter(|reply| !reply.trim().is_empty() && !says_only_a_limit(reply))
        .rev();
    let mut text = later.next()?;
    let said = (!said.is_empty()).then(|| said.to_owned());
    for (at, earlier) in later.chain(said).enumerate() {
        text.push_str(if at == 0 { "\n\nEarlier:\n\n" } else { "\n\n" });
        text.push_str(&earlier);
    }
    Some(text)
}

/// Whether `reply` is only Claude's word that a usage limit stopped it, where
/// that wasn't saved as the failure it is.
fn says_only_a_limit(reply: &str) -> bool {
    use crate::chat::failure::{Failure, FailureKind};
    let reply = reply.trim();
    reply.starts_with("You've hit your ")
        && !reply.contains('\n')
        && Failure::parse(Provider::Claude, reply)
            .is_some_and(|failure| failure.kind == FailureKind::AccountLimit)
}

/// The items after the message `prompt` of a Claude conversation, oldest
/// first, or `None` if it isn't there.
fn after_prompt(history: &mut dyn History, prompt: &str) -> Result<Option<Vec<Item>>, String> {
    let mut after = Vec::new();
    let mut seen = HashSet::new();
    let (mut items, mut earlier) = history.newest()?;
    for _ in 0..MAX_PAGES {
        for item in items.iter().rev() {
            // Each block of a message is an item under the message's ID.
            if item.role == Role::User
                && item.id.split_once(':').is_some_and(|(id, _)| id == prompt)
            {
                after.reverse();
                return Ok(Some(after));
            }
            if seen.insert(item.id.clone()) {
                after.push(item.clone());
            }
        }
        if !earlier {
            return Ok(None);
        }
        (items, earlier) = history.earlier()?;
    }
    Ok(None)
}

/// See [`instructions`]. With the ID of the item that gave them, where they are
/// the same.
fn last_instructions(
    history: &mut dyn History,
    told: &Told,
) -> Result<(Instructions, Option<String>), String> {
    let (mut items, mut earlier) = history.newest()?;
    let mut answered = false;
    for _ in 0..MAX_PAGES {
        if let Some((found, item)) = last_given(&items, told, &mut answered) {
            let same = found == Instructions::Same;
            return Ok((found, same.then(|| item.id.clone())));
        }
        if !earlier {
            return Ok((Instructions::Missing, None));
        }
        (items, earlier) = history.earlier()?;
    }
    Ok((Instructions::Unclear, None))
}

/// What the last of `items` that says anything of instructions says of them.
/// Only the last that were given count, as an automation that was changed and
/// changed back says something else in between.
///
/// `answered` is whether the agent did something after `items`, and then
/// whether it did in them: a provider can take back a message whose turn was
/// stopped before that.
fn last_given<'a>(
    items: &'a [Item],
    told: &Told,
    answered: &mut bool,
) -> Option<(Instructions, &'a Item)> {
    items.iter().rev().find_map(|item| {
        *answered |= item.role == Role::Assistant;
        if chat::is_compacted_notice(&item.content) || item.is_unread() {
            return Some((Instructions::Unclear, item));
        }
        let ItemContent::Text { text, .. } = &item.content else {
            return None;
        };
        if item.role != Role::User {
            return None;
        }
        let given = Given::of(text);
        let found = match told.holds(given.prompt) {
            Some(Holds::Same) if *answered => Instructions::Same,
            Some(Holds::Same) => Instructions::Unclear,
            Some(Holds::Others) => Instructions::Others,
            // It says itself that it holds instructions.
            None if given.replaces => Instructions::Others,
            None => return None,
        };
        Some((found, item))
    })
}

/// The conversation a resume hint names, with its provider.
fn hinted_conversation(hint: &str) -> Option<(Provider, String)> {
    let recipe = crate::model::agent_recovery::recipe_from_hint(hint)?;
    let provider = Provider::recognize_launch(&recipe)?;
    let conversation = provider.resume_id(&recipe.arguments)?.to_owned();
    Some((provider, conversation))
}

type Entries = (Vec<Entry>, Option<String>);

/// What takes items offered newest first until it needs no more.
trait Reader {
    /// The entry it skips to, until it is reached.
    fn seeks(&self) -> Option<&str>;
    /// Returns false once it needs no older item.
    fn push(&mut self, item: &Item) -> bool;
    /// Returns false if the page of history just offered was the last needed.
    fn end_page(&mut self) -> bool;
}

struct Paged<'a> {
    builder: Builder,
    before: Option<&'a str>,
}

impl Reader for Paged<'_> {
    fn seeks(&self) -> Option<&str> {
        self.before.filter(|_| !self.builder.found_cursor())
    }

    fn push(&mut self, item: &Item) -> bool {
        self.builder.push(item)
    }

    fn end_page(&mut self) -> bool {
        true
    }
}

impl Reader for Finder<'_> {
    fn seeks(&self) -> Option<&str> {
        Finder::seeks(self)
    }

    fn push(&mut self, item: &Item) -> bool {
        Finder::push(self, item)
    }

    fn end_page(&mut self) -> bool {
        Finder::end_page(self)
    }
}

fn page(
    history: &mut dyn History,
    query: &Query,
    recognize: impl Fn(&Item) -> Option<Item>,
) -> Result<Entries, String> {
    let mut reader = Paged {
        builder: Builder::new(query),
        before: query.before.as_deref(),
    };
    let exhausted = offer(history, &mut reader, recognize)?;
    reader.builder.finish(exhausted)
}

/// Offers the history to `reader`, newest first, for as long as it needs
/// more. Returns whether that was all of it.
fn offer(
    history: &mut dyn History,
    reader: &mut impl Reader,
    recognize: impl Fn(&Item) -> Option<Item>,
) -> Result<bool, String> {
    let mut seen = HashSet::new();
    let mut pages = 0;
    // What the item after this one says of a turn stopped before it.
    let mut stopped_by = None;
    loop {
        let skipped = match reader.seeks() {
            Some(before) => history.skip_before(before, &mut seen)?,
            None => None,
        };
        let earlier = if let Some(earlier) = skipped {
            earlier
        } else {
            let (items, earlier) = if pages == 0 {
                history.newest()?
            } else {
                history.earlier()?
            };
            for item in items.iter().rev() {
                if reader.seeks().is_none() {
                    history.account_for_skipped(&item.id, &mut seen)?;
                }
                // The newest occurrence of each provider ID wins.
                if !seen.insert(item.id.clone()) {
                    continue;
                }
                let mut recognized = recognize(item);
                if let Some(notice) = stopped_by
                    && crate::chat::is_stopped_notice(&item.content)
                {
                    crate::chat::explain_stop(
                        recognized.get_or_insert_with(|| item.clone()),
                        notice,
                    );
                    stopped_by = None;
                } else if item.role != crate::chat::Role::System {
                    stopped_by = crate::chat::stop_explained_by(item);
                }
                if !reader.push(recognized.as_ref().unwrap_or(item)) {
                    return Ok(false);
                }
            }
            earlier
        };
        pages += 1;
        if !earlier {
            return Ok(true);
        }
        if !reader.end_page() {
            return Ok(false);
        }
        if pages == MAX_PAGES {
            return if reader.seeks().is_some() {
                Err("The cursor is too far back to reach in one read".into())
            } else {
                Ok(false)
            };
        }
    }
}

fn named_agents(host: &SharedHost, handle: &str) -> Result<Vec<Agent>, String> {
    if handle.trim() == "parent" {
        return Ok(Vec::new());
    }
    super::named_agent::lookup_in_host(host, handle)
}

/// The one session `handle` names, as `cagents send` resolves a recipient:
/// `parent`, an open agent's `--name` handle, or a prefix of a session ID,
/// lineage or delegated agent ID; or a prefix of the provider's ID for its
/// conversation, from `conversations`.
fn resolve(
    listing: &directory::Listing,
    conversations: &HashMap<TerminalId, String>,
    durable_consoles: &HashSet<TerminalId>,
    named_agents: &[Agent],
    origin: Option<&Origin>,
    handle: &str,
) -> Result<Member, String> {
    if handle.trim() == "parent" {
        // A parent relaunched in its card leaves the exited original listed
        // beside it; the live one is the parent now.
        let parents: Vec<&Member> = listing
            .members()
            .filter(|member| member.session.relation == Relation::Parent)
            .collect();
        let live: Vec<&Member> = parents
            .iter()
            .copied()
            .filter(|member| !member.exited)
            .collect();
        let chosen = if live.is_empty() { parents } else { live };
        let mut parents = chosen.into_iter();
        return match (parents.next(), parents.next()) {
            (Some(parent), None) => Ok(parent.clone()),
            (None, _) if listing.caller.is_none() => {
                Err("Not running inside a cagents session, so there is no parent".into())
            }
            (None, _) => Err("This session has no parent session".into()),
            (Some(_), Some(_)) => Err("The parent lineage has more than one session".into()),
        };
    }
    let handle = handle.trim().to_ascii_lowercase();
    let named_agent = super::named_agent::resolve(named_agents, origin, &handle)?;
    if named_agent.is_none() && handle.len() < MIN_ID_PREFIX {
        return Err(format!(
            "Name the session by at least {MIN_ID_PREFIX} characters of its ID"
        ));
    }
    let matches = |id: &dyn std::fmt::Display| {
        handle.len() >= MIN_ID_PREFIX && id.to_string().starts_with(&handle)
    };
    let matches_id = |member: &Member| {
        let entry = &member.session;
        matches(&entry.id)
            || matches(&entry.lineage)
            || (handle.len() >= MIN_ID_PREFIX
                && conversations
                    .get(&entry.id)
                    .and_then(|conversation| conversation.get(..handle.len()))
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(&handle)))
            || entry
                .delegation
                .as_ref()
                .is_some_and(|delegation| matches(&delegation.agent))
    };
    let found: Vec<&Member> = if let Some(agent) = named_agent {
        let own_session = agent.session.as_ref().map(HostedSession::id);
        let own: Vec<&Member> = listing
            .members()
            .filter(|member| member.session.provider.is_some())
            .filter(|member| {
                own_session == Some(member.session.id)
                    || member
                        .session
                        .delegation
                        .as_ref()
                        .is_some_and(|delegation| delegation.agent == agent.id)
            })
            .collect();
        let own_lineages: HashSet<Lineage> =
            own.iter().map(|member| member.session.lineage).collect();
        if let Some(other) = listing
            .members()
            .filter(|member| member.session.provider.is_some())
            .filter(|member| {
                !own_lineages.contains(&member.session.lineage)
                    && own_session != Some(member.session.id)
                    && member
                        .session
                        .delegation
                        .as_ref()
                        .is_none_or(|delegation| delegation.agent != agent.id)
            })
            .find(|member| matches_id(member))
        {
            return Err(format!(
                "{handle:?} matches agent {} by name and session {} by ID; use a full ID",
                agent.id, other.session.id
            ));
        }
        if own.is_empty() && agent.session.is_none() {
            return Err(format!(
                "Agent {handle:?} ({}) has no conversation yet",
                agent.id
            ));
        }
        own
    } else {
        listing
            .members()
            .filter(|member| member.session.provider.is_some())
            .filter(|member| matches_id(member))
            .collect()
    };
    // A relaunched session shares its lineage with the exited one it
    // replaced, and a conversation left in one terminal may go on in another
    // session; a session ID names one exactly, otherwise the live one wins.
    // A session prefix must not hide a stopped console whose agent shares
    // that prefix. A full session ID still names that session directly.
    let includes_durable_console = found
        .iter()
        .any(|member| durable_consoles.contains(&member.session.id));
    let by_id: Vec<&Member> = found
        .iter()
        .copied()
        .filter(|member| {
            if includes_durable_console {
                member.session.id.to_string() == handle
            } else {
                matches(&member.session.id)
            }
        })
        .collect();
    let live: Vec<&Member> = found
        .iter()
        .copied()
        .filter(|member| !member.exited)
        .collect();
    // Whether every match is on one conversation, whichever sessions it was in.
    let one_conversation = found
        .iter()
        .map(|member| conversations.get(&member.session.id))
        .reduce(|first, other| first.filter(|_| first == other))
        .flatten()
        .is_some();
    match (found.as_slice(), by_id.as_slice(), live.as_slice()) {
        ([only], _, _) | (_, [only], _) => Ok((*only).clone()),
        // Naming more of it could not tell them apart, and each reads alike.
        ([first, ..], _, []) if one_conversation => Ok((*first).clone()),
        (many, _, [only])
            if one_conversation
                || many
                    .iter()
                    .all(|member| member.session.lineage == only.session.lineage) =>
        {
            Ok((**only).clone())
        }
        ([], _, _) => Err(format!(
            "{NO_SESSION} {handle}; list them with `cagents ls --channel` or `cagents ls --all`"
        )),
        (many, _, _) => Err(format!(
            "{} sessions match {handle}; give more of the ID",
            many.len()
        )),
    }
}

/// Add stopped consoles, unshown stopped chats, and their aliases from the
/// durable bindings so a stopped agent's saved transcript can still be read by
/// its name or ID.
fn add_saved_consoles(
    host: &SharedHost,
    authority: &Authority,
    listing: &mut directory::Listing,
    handle: &str,
) -> Result<HashSet<TerminalId>, String> {
    let mut durable_consoles = HashSet::new();
    let trimmed = handle.trim();
    if trimmed.is_empty() || trimmed == "parent" {
        return Ok(durable_consoles);
    }
    let prefix = trimmed.to_ascii_lowercase();
    let (origin, _) = match super::checked_caller(host, authority) {
        Ok(caller) => caller,
        // The regular directory can still answer using its usual rules.
        Err(crate::host::model::AuthorityError::Denied(_)) => return Ok(durable_consoles),
        Err(error) => return Err(error.to_string()),
    };
    let asker = super::resume::Asker::of(host, authority, origin);
    let registry = super::registry(host)?;
    let store = registry.lock().unwrap_or_else(|p| p.into_inner());
    let mut bindings = Vec::new();
    if prefix.len() >= MIN_ID_PREFIX {
        bindings.extend(store.open_agent_console_bindings_with_provider_prefix(&prefix)?);
        if prefix.len() <= 36
            && prefix
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        {
            bindings.extend(store.open_agent_bindings_with_id_prefix(&prefix)?);
        }
    }
    for agent in super::named_agent::lookup(&store, &prefix)? {
        if let Some(session) = &agent.session {
            let id = session.id();
            let lineage = store.session_lineage(id)?.unwrap_or(Lineage(id));
            bindings.push((id, lineage));
        }
    }
    bindings.sort_unstable();
    bindings.dedup();
    let mut added = Vec::new();
    for (id, lineage) in bindings {
        let Some(agent) = store.agent_for_session(id)? else {
            continue;
        };
        let Some(HostedSession::Chat(session)) = &agent.session else {
            continue;
        };
        let is_console = match agent.spec.surface {
            Surface::Terminal => {
                let Some(console) = &agent.console else {
                    continue;
                };
                if console.id != id
                    || crate::agent_execution::console_agent(&console.launch) != Some(agent.id)
                {
                    continue;
                }
                true
            }
            Surface::Chat => false,
        };
        if !asker.may_resume(Some(&agent))
            || session.launch.provider != agent.spec.provider
            || session.id != id
            || session.launch.session_id.is_none()
        {
            continue;
        }
        let matches_agent = agent.id.to_string().starts_with(&prefix)
            || agent.name.as_deref() == Some(prefix.as_str());
        let listed = listing
            .caller
            .iter_mut()
            .chain(&mut listing.sessions)
            .find(|member| member.session.id == id);
        if let Some(member) = listed {
            if !member.exited
                || member.session.surface != DirectorySurface::Chat
                || member.session.provider != Some(session.launch.provider)
                || member.session.lineage != lineage
                || member.session.delegation.is_some()
                || !matches_agent
            {
                continue;
            }
            // The bounded directory can omit the agent for an existing chat.
            // Keep the chat's launch and presentation when restoring its alias.
            let run = store.latest_agent_run(agent.id)?;
            member.session.delegation = Some(Delegation {
                agent: agent.id,
                owner: Owner::from(&agent.origin),
                run: Some(run.id),
                run_state: Some(run.state),
            });
            if is_console {
                durable_consoles.insert(id);
            }
            continue;
        }
        let run = store.latest_agent_run(agent.id)?;
        let delegation = Delegation {
            agent: agent.id,
            owner: Owner::from(&agent.origin),
            run: Some(run.id),
            run_state: Some(run.state),
        };
        let channel = agent.channel();
        let worktree = match &agent.placement {
            Placement::Worktree { path, .. } => Some(path.clone()),
            Placement::Channel(_) => None,
        };
        let member = Member {
            session: DirectoryEntry {
                id: session.id,
                surface: if is_console {
                    DirectorySurface::Terminal
                } else {
                    DirectorySurface::Chat
                },
                provider: Some(session.launch.provider),
                title: agent.name,
                channel,
                view_scope: Some(agent.placement),
                // The channel's own project, which a moved agent's is not.
                channel_repository: match channel {
                    Some(id) => store.channel(id)?.map(|channel| channel.repository),
                    None => None,
                },
                lineage_channel: None,
                state: crate::agent::ActivityState::Idle,
                directory: Some(session.launch.recipe.working_directory.clone()),
                worktree,
                project: Some(agent.spec.target.repository),
                project_name: None,
                delegation: Some(delegation),
                relation: if agent.origin == asker.origin {
                    Relation::Child
                } else {
                    Relation::Peer
                },
                lineage,
            },
            exited: true,
            failure: None,
            active_at: None,
            limit: None,
            account: None,
            cache: None,
            context: None,
            request: None,
            background: None,
            standing: None,
        };
        added.push((member, session.launch.clone(), is_console));
    }
    drop(store);
    if !added.is_empty() {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        for (member, launch, is_console) in added {
            let id = member.session.id;
            if !state.is_live(&id) {
                listing.saved.insert(id, launch);
                listing.sessions.push(member);
                if is_console {
                    durable_consoles.insert(id);
                }
            }
        }
    }
    Ok(durable_consoles)
}

/// Add the terminals whose agent has exited, which the directory leaves out
/// though the panes still show them, each named by the conversation its
/// agent was last seen in, as an exited chat is by its own. The agent may have
/// been the terminal's own program, or typed into a shell that is still there.
fn add_exited_terminals(host: &SharedHost, listing: &mut directory::Listing) -> Result<(), String> {
    let chat_ids = host.chat_presentation().chat_ids();
    let exited: Vec<_> = host
        .presentation()
        .terminals_with_last_agent(&chat_ids)
        .into_iter()
        .filter(|last| last.handle.is_completed() || last.handle.agent_activity().is_none())
        .filter_map(|last| {
            let (provider, _) = hinted_conversation(&last.hint)?;
            Some((last.id, provider, last.title, last.directory))
        })
        .collect();
    if exited.is_empty() {
        return Ok(());
    }
    // A relaunch shares its lineage, so a handle that names both settles on
    // the live one.
    let lineages = super::registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .session_lineages(exited.iter().map(|(id, ..)| *id))?;
    for (id, provider, title, directory) in exited {
        let listed = listing
            .caller
            .iter_mut()
            .chain(&mut listing.sessions)
            .find(|member| member.session.id == id);
        if let Some(member) = listed {
            // The directory lists a shell without an agent as the caller, or
            // as the owner of a listed one.
            if member.session.provider.is_none() {
                member.session.provider = Some(provider);
                member.exited = true;
            }
            continue;
        }
        listing.sessions.push(Member {
            session: DirectoryEntry {
                id,
                surface: DirectorySurface::Terminal,
                provider: Some(provider),
                title,
                channel: None,
                view_scope: None,
                channel_repository: None,
                lineage_channel: None,
                state: crate::agent::ActivityState::Idle,
                directory: Some(directory),
                worktree: None,
                project: None,
                project_name: None,
                delegation: None,
                relation: Relation::Peer,
                lineage: lineages
                    .get(&id)
                    .copied()
                    .unwrap_or(crate::agent_execution::Lineage(id)),
            },
            exited: true,
            failure: None,
            active_at: None,
            limit: None,
            account: None,
            cache: None,
            context: None,
            request: None,
            background: None,
            standing: None,
        });
    }
    Ok(())
}

/// A session's conversation with its provider, and the file it is saved in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host) struct Conversation {
    pub provider: Provider,
    /// The provider's ID for it.
    pub id: String,
    pub transcript: PathBuf,
    /// The provider's directory, which holds all its transcripts.
    pub home: PathBuf,
    /// Where its agent was started.
    pub directory: PathBuf,
}

/// The conversation `id` is in now, for a provider that saves it in a
/// transcript file: Claude and Codex. `saved` locates a chat that only a
/// saved pane holds, as in [`source`].
pub(in crate::host) fn conversation(
    host: &SharedHost,
    id: TerminalId,
    saved: Option<&Launch>,
) -> Result<Conversation, String> {
    let source = source(host, id, true, saved)?;
    let transcript = source.path()?;
    let Launch {
        provider,
        recipe,
        session_id,
        ..
    } = source.launch;
    Ok(Conversation {
        provider,
        id: session_id.unwrap_or_default(),
        transcript,
        home: provider
            .session_root(&recipe)
            .ok_or("Cannot locate the provider's history")?,
        directory: recipe.working_directory,
    })
}

/// The provider's ID for the conversation `id` was last seen in. Unlike
/// [`conversation`], it asks neither a terminal nor the file system.
pub(in crate::host) fn conversation_id(
    host: &SharedHost,
    id: TerminalId,
    saved: Option<&Launch>,
) -> Option<String> {
    source(host, id, false, saved).ok()?.launch.session_id
}

/// Every session with an agent, including chats that only a saved pane holds
/// and terminals whose agent has exited, with those chats' launches.
/// `standing` adds usage limits and prompt caches.
pub(in crate::host) fn sessions(
    host: &SharedHost,
    standing: bool,
) -> Result<(Vec<Member>, HashMap<TerminalId, Launch>), String> {
    let mut listing = directory::list(
        host,
        &Authority::default(),
        directory::Wanted::Scope(Scope::All),
        true,
        standing,
    )?;
    add_exited_terminals(host, &mut listing)?;
    let directory::Listing {
        caller,
        mut sessions,
        saved,
        ..
    } = listing;
    sessions.extend(caller);
    Ok((sessions, saved))
}

/// What locates a session's saved provider history.
pub(super) struct Source {
    launch: Launch,
    /// Whether an agent was just seen running in the terminal; `None` for a
    /// chat, or where no look was taken or answered.
    agent_seen: Option<bool>,
}

/// The history of `id`, located from its launch. A terminal's provider
/// conversation is observed afresh when `observe` is set, which waits on its
/// PTY owner and, for a live Antigravity CLI, reads the lock it holds;
/// otherwise its last recorded resume hint is used. A chat this
/// daemon is not hosting is located from `saved`, its pane's saved launch.
pub(super) fn source(
    host: &SharedHost,
    id: TerminalId,
    observe: bool,
    saved: Option<&Launch>,
) -> Result<Source, String> {
    enum Found {
        Chat(Launch, Option<String>),
        Terminal(crate::terminal::TerminalHandle, Option<String>),
    }
    let found = if let Some((launch, confirmed)) = host.chat_presentation().transcript_source(id) {
        Some(Found::Chat(launch, confirmed))
    } else {
        host.presentation()
            .transcript_source(id)
            .map(|(handle, resume_hint)| Found::Terminal(handle, resume_hint))
    };
    let found = match found {
        Some(found) => found,
        // A pane saved before a restart keeps the launch that located its
        // conversation, though no window has reopened it here.
        None => Found::Chat(
            saved.cloned().ok_or("The session is no longer hosted")?,
            None,
        ),
    };
    let mut agent_seen = None;
    let mut launch = match found {
        Found::Chat(mut launch, confirmed) => {
            // The provider may have moved to another conversation, as after
            // a clear; the identity it confirmed is the current one.
            if confirmed.is_some() {
                launch.session_id = confirmed;
            }
            launch
        }
        Found::Terminal(handle, recorded) => {
            let hint = if observe {
                match handle.observe_conversation() {
                    Ok(observation) => {
                        agent_seen = Some(observation.agent.is_some());
                        // What was recorded before this look can be another
                        // agent's.
                        let last = host
                            .presentation()
                            .transcript_source(id)
                            .and_then(|(_, last)| last)
                            .filter(|hint| hinted_conversation(hint).is_some());
                        // Once the agent has left, only the conversation it
                        // was last seen in is still here to read.
                        if observation.agent.is_none() {
                            last.or(observation.hint)
                        } else {
                            observation.hint.or(last)
                        }
                    }
                    Err(_) => recorded,
                }
            } else {
                recorded
            };
            terminal_launch(&handle, hint.as_deref(), observe)?
        }
    };
    if launch.session_id.is_none() {
        return Err("The conversation has no saved history yet".into());
    }
    // A terminal's recipe can leave HOME to the environment it inherited.
    if !launch.recipe.environment.contains_key("HOME")
        && (!launch.provider.speaks_acp() || !launch.recipe.unset_environment.contains("HOME"))
        && let Some(home) = std::env::var_os("HOME").and_then(|home| home.into_string().ok())
    {
        launch.recipe.environment.insert("HOME".into(), home);
    }
    Ok(Source { launch, agent_seen })
}

/// The launch that locates the conversation of the agent in `terminal`,
/// whose last observation was `hint`, or why there is none, said so its
/// person knows what to do next. Only when `observe` is set is a live
/// Antigravity CLI's lock read, which scans its open files.
fn terminal_launch(
    terminal: &crate::terminal::TerminalHandle,
    hint: Option<&str>,
    observe: bool,
) -> Result<Launch, String> {
    use crate::model::agent_recovery::{observed_launch_from_hint, recipe_from_hint};
    let launch = |recipe: crate::model::LaunchRecipe,
                  session_id: Option<String>|
     -> Result<Launch, String> {
        let provider = Provider::recognize_launch(&recipe)
            .ok_or("cagents doesn't recognize the agent in this terminal, so it can't read its conversation.")?;
        let session_id =
            session_id.or_else(|| provider.resume_id(&recipe.arguments).map(str::to_owned));
        Ok(Launch {
            provider,
            recipe,
            session_id,
            draft_model: None,
        })
    };
    if let Some(recipe) = hint.and_then(recipe_from_hint) {
        return launch(recipe, None);
    }
    let Some((provider, recipe)) = hint
        .and_then(observed_launch_from_hint)
        .and_then(|recipe| Some((Provider::recognize_launch(&recipe)?, recipe)))
    else {
        return Err(match terminal.cached_agent_process() {
            Some(process) => unidentified(process.provider),
            None => "No agent is running in this terminal now, so it has no conversation to read. \
                Try again while its agent is in the foreground."
                .into(),
        });
    };
    if observe
        && provider == Provider::Antigravity
        && let Some(process) = terminal
            .cached_agent_process()
            .filter(|process| process.provider == provider)
    {
        // Its held presence lock names its conversation even when its launch
        // carries an option a resume could not replay.
        return match crate::agent::observe::exact_session(&process)? {
            Some(id) => launch(recipe, Some(id)),
            None => Err(
                "Antigravity in this terminal has not started a conversation yet. \
                Send it a message, then retry."
                    .into(),
            ),
        };
    }
    Err(unidentified(provider))
}

fn unidentified(provider: Provider) -> String {
    format!(
        "cagents can't tell which {} conversation this terminal is in. If it hasn't had \
        a message yet, send it one, then retry.",
        provider.label()
    )
}

/// The file the provider of `launch` saves its conversation in.
fn saved_path(launch: &Launch) -> Result<PathBuf, String> {
    let id = launch.session_id.as_deref().unwrap_or_default();
    let root = launch
        .provider
        .session_root(&launch.recipe)
        .ok_or("Cannot locate the provider's history")?;
    match launch.provider {
        Provider::Claude => {
            let cwd = launch
                .recipe
                .working_directory
                .canonicalize()
                .unwrap_or_else(|_| launch.recipe.working_directory.clone());
            crate::agent::claude_transcript(&root, &cwd, id)
        }
        // An archived thread keeps its rollout outside the dated tree.
        Provider::Codex => crate::agent::codex_rollout(&root, id)
            .or_else(|error| crate::agent::codex_archived_rollout(&root, id).map_err(|_| error)),
        Provider::Antigravity | Provider::Muse | Provider::Omp | Provider::OpenCode => {
            Err("This provider's history isn't read from one file".into())
        }
        Provider::Vibe => Err(unreadable(launch.provider)),
    }
}

/// Why a conversation of `provider` is not read back; see
/// [`Provider::conversation_can_be_read`].
fn unreadable(provider: Provider) -> String {
    format!(
        "cagents can't read {} conversations back yet",
        provider.label()
    )
}

impl Source {
    /// Heads the conversation as that of the agent just seen running it. The
    /// listing goes by the agent last observed, and one may have started since.
    fn head(&self, session: &mut Member) {
        if self.agent_seen == Some(true) {
            session.session.provider = Some(self.launch.provider);
            session.exited = false;
        }
    }

    fn path(&self) -> Result<PathBuf, String> {
        saved_path(&self.launch)
    }

    /// See [`turn`].
    fn turn(&self, key: &str) -> Result<Option<SavedTurn>, String> {
        let (text, usage, ended) = if let Some(prompt) = key.strip_prefix("claude:") {
            let Some(items) = self.read_claude(|history| after_prompt(history, prompt))? else {
                return Ok(None);
            };
            let usage = cagents_conversation_history::usage::read::claude_turn(
                &self.path()?,
                prompt,
                &AtomicBool::new(false),
            );
            (reply(items.iter()), usage.unwrap_or_default(), None)
        } else if let Some(turn) = CodexTurn::of(key) {
            let unnamed = matches!(turn, CodexTurn::AskedAt { .. });
            let Some(after) = self.read_codex(turn)? else {
                return Ok(None);
            };
            let text = reply(after.items.iter());
            let ended = if after.answered {
                Some(State::Succeeded)
            } else {
                (unnamed && after.stopped).then_some(State::Cancelled)
            };
            (text, after.usage, ended)
        } else {
            return Ok(None);
        };
        let mut did = ResultSummary {
            text,
            usage,
            ..Default::default()
        };
        did.bound();
        Ok(Some(SavedTurn { did, ended }))
    }

    /// See [`has_prompt`].
    fn has_prompt(&self, key: &str) -> Result<Option<bool>, String> {
        if let Some(prompt) = key.strip_prefix("claude:") {
            let saved = ResumePoint::of_turn(&self.launch, prompt)
                .and_then(|point| point.is_saved(&self.launch));
            Ok(Some(saved.unwrap_or(false)))
        } else if let Some(turn) = CodexTurn::of(key) {
            Ok(Some(self.read_codex(turn)?.is_some()))
        } else {
            Ok(None)
        }
    }

    /// See [`instructions`].
    fn instructions(&self, rollouts: &Rollouts, told: &Told) -> Result<Instructions, String> {
        // Of the others, nothing that cagents reads says that the agent
        // summarized its conversation.
        if !matches!(
            self.launch.provider,
            Provider::Claude | Provider::Codex | Provider::Muse
        ) {
            return Ok(Instructions::Unclear);
        }
        let (_, (found, message)) =
            self.read(rollouts, false, |history| last_instructions(history, told))?;
        // A provider can take turns back, which the items still show.
        let kept = match (found, self.launch.provider) {
            (Instructions::Same, Provider::Codex) => Rollout::open(&self.path()?)?
                .since_turns_were_taken_back()
                .map_err(|error| error.to_string())?
                .is_none_or(|items| {
                    last_given(&items, told, &mut false)
                        .is_some_and(|(found, _)| found == Instructions::Same)
                }),
            (Instructions::Same, Provider::Claude) => {
                let record = message.as_deref().and_then(|id| id.split(':').next());
                match record {
                    Some(record) => self.claude_goes_on_from(record)?,
                    None => false,
                }
            }
            _ => true,
        };
        Ok(if kept { found } else { Instructions::Unclear })
    }

    /// Whether Claude's newest message follows from the one whose record is
    /// `uuid`. One that it went back from stays in the file, on a branch of its
    /// own.
    fn claude_goes_on_from(&self, uuid: &str) -> Result<bool, String> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Record {
            uuid: Option<String>,
            parent_uuid: Option<String>,
            r#type: Option<String>,
            #[serde(default)]
            is_sidechain: bool,
        }
        let file = std::fs::File::open(self.path()?).map_err(|error| error.to_string())?;
        let metadata = file.metadata().map_err(|error| error.to_string())?;
        let mut lines = json_lines::Lines::new(file, &metadata)?;
        // Anything after the last newline may still be under construction.
        lines.line(false)?;
        let mut next = None::<String>;
        while lines.line(true)?.is_some() {
            let line = lines.record();
            // Few records are on the way, so only those are parsed.
            if let Some(next) = &next
                && memchr::memmem::find(line, next.as_bytes()).is_none()
            {
                continue;
            }
            let Ok(record) = serde_json::from_slice::<Record>(line) else {
                continue;
            };
            let on_the_way = match &next {
                Some(next) => record.uuid.as_ref() == Some(next),
                None => {
                    !record.is_sidechain
                        && matches!(record.r#type.as_deref(), Some("user" | "assistant"))
                }
            };
            if !on_the_way {
                continue;
            }
            if record.uuid.as_deref() == Some(uuid) {
                return Ok(true);
            }
            let Some(parent) = record.parent_uuid else {
                return Ok(false);
            };
            next = Some(parent);
        }
        Ok(false)
    }

    /// What the conversation has of `turn` after what began it.
    fn read_codex(&self, turn: CodexTurn<'_>) -> Result<Option<After>, String> {
        let rollout = Rollout::open(&self.path()?)?;
        match turn {
            CodexTurn::AskedAs(message) => rollout.after_message(message),
            CodexTurn::AskedAt {
                asked_ms,
                service_ended_ms,
            } => rollout.turn_asked_at(asked_ms, service_ended_ms),
        }
        .map_err(|error| error.to_string())
    }

    /// Reads a Claude conversation from its end, indexing more of it only
    /// when `read` needs what came before. The last read has all of it.
    fn read_claude<T>(
        &self,
        read: impl Fn(&mut SavedPages) -> Result<T, String>,
    ) -> Result<T, String> {
        let length = std::fs::metadata(self.path()?).map_or(0, |metadata| metadata.len());
        for bytes in chat::protocol::claude_history_endings(length) {
            let ending = chat::protocol::create_claude_history_pages(&self.launch, Some(bytes))
                .and_then(SavedPages::new)
                .and_then(|mut history| read(&mut history));
            match ending {
                Ok(found) => return Ok(found),
                Err(error) if error == search::FIRST_TOO_LONG => return Err(error),
                Err(error) => tracing::debug!(bytes, %error, "Reading more of a transcript"),
            }
        }
        read(&mut SavedPages::new(
            chat::protocol::create_claude_history_pages(&self.launch, None)?,
        )?)
    }

    /// When the provider last saved this conversation, in Unix milliseconds.
    pub(super) fn modified(&self) -> Option<u64> {
        modified_unix_ms(&std::fs::metadata(self.path().ok()?).ok()?)
    }

    fn acp_log(&self) -> Result<std::fs::File, String> {
        let id = self
            .launch
            .session_id
            .as_deref()
            .ok_or("The conversation has no saved history yet")?;
        let provider = self.launch.provider;
        let recipe = &self.launch.recipe;
        let directory = match provider {
            Provider::Muse => crate::agent::muse::data_root(recipe),
            _ => provider.session_root(recipe),
        }
        .ok_or("Cannot locate the provider's history")?;
        let directory = directory
            .canonicalize()
            .map_err(|error| error.to_string())?;
        let root = crate::fs_safety::Root::open(&directory).map_err(|error| error.to_string())?;
        match provider {
            Provider::Antigravity => antigravity::open(&root, id),
            Provider::Muse => crate::agent::muse::open_session_log(&root, id),
            provider => Err(unreadable(provider)),
        }
    }

    fn read_acp<T>(
        &self,
        read: impl Fn(&mut dyn History) -> Result<T, String>,
    ) -> Result<(Option<u64>, T), String> {
        // Antigravity can rewrite its log during compaction. Retry a read
        // if that writer changed the file we were reading. Muse appends,
        // so it can advance past our opening length without a retry.
        for _ in 0..2 {
            let file = self.acp_log()?;
            let metadata = file.metadata().map_err(|error| error.to_string())?;
            let decoder = match self.launch.provider {
                Provider::Antigravity => json_lines::Decoder::Antigravity,
                Provider::Muse => json_lines::Decoder::Muse(muse::Decoder::new(
                    self.launch.session_id.as_deref().unwrap_or_default(),
                )),
                provider => return Err(unreadable(provider)),
            };
            let mut history = json_lines::Log::new(file, &metadata, decoder)?;
            let found = read(&mut history);
            if self.launch.provider == Provider::Muse || history.has_revision(&metadata) {
                return Ok((modified_unix_ms(&metadata), found?));
            }
        }
        Err("Antigravity's saved transcript changed during the read. Try again.".into())
    }

    fn page(
        &self,
        rollouts: &Rollouts,
        query: &Query,
        recognize: impl Fn(&Item) -> Option<Item>,
    ) -> Result<(Option<u64>, Entries), String> {
        self.read(rollouts, query.before.is_some(), |history| {
            page(history, query, &recognize)
        })
    }

    /// Reads what `wanted` asks for; `pattern` is what it looks for.
    fn find(
        &self,
        rollouts: &Rollouts,
        wanted: &Wanted,
        pattern: Option<&regex::Regex>,
        recognize: impl Fn(&Item) -> Option<Item>,
    ) -> Result<(Option<u64>, Outcome), String> {
        let find =
            pattern.map(|pattern| move |text: &str| pattern.find(text).map(|found| found.range()));
        let find = find.as_ref().map(|find| find as search::Find<'_>);
        let seeks = Finder::new(wanted, None, search::PATIENCE)
            .seeks()
            .is_some();
        let deadline = std::time::Instant::now() + search::PATIENCE;
        self.read(rollouts, seeks, |history| {
            let mut finder = Finder::new(wanted, find, search::PATIENCE).with_deadline(deadline);
            let exhausted = offer(history, &mut finder, &recognize)?;
            finder.finish(exhausted)
        })
    }

    /// Has `read` read the saved history, again where it changed meanwhile.
    /// `seeks` is whether it looks for an entry by its ID. Also returns when
    /// the history was last saved, in Unix milliseconds.
    fn read<T>(
        &self,
        rollouts: &Rollouts,
        seeks: bool,
        read: impl Fn(&mut dyn History) -> Result<T, String>,
    ) -> Result<(Option<u64>, T), String> {
        if self.launch.provider == Provider::Claude {
            let at = self.modified();
            return Ok((at, self.read_claude(|history| read(history))?));
        }
        if matches!(self.launch.provider, Provider::Antigravity | Provider::Muse) {
            return self.read_acp(read);
        }
        if self.launch.provider == Provider::Omp {
            let pages = chat::protocol::create_omp_history_pages(&self.launch)?;
            let at = crate::agent::unflushed_history_path(&self.launch)
                .and_then(|path| modified_unix_ms(&std::fs::metadata(path).ok()?));
            return Ok((at, read(&mut SavedPages::new(pages)?)?));
        }
        if self.launch.provider == Provider::OpenCode {
            let mut saved = opencode::Saved::open(&self.launch)?;
            return Ok((saved.active_at(), read(&mut saved)?));
        }
        let rollout = Rollout::open(&self.path()?)?;
        let at = modified_unix_ms(rollout.metadata());
        match rollouts.open(rollout, seeks) {
            Ok(mut history) => {
                let result = read(&mut *history);
                if history.still_current() {
                    return Ok((at, result?));
                }
            }
            Err(error) if error.kind() != std::io::ErrorKind::UnexpectedEof => {
                return Err(error.to_string());
            }
            Err(_) => {}
        }
        // A writer changed the descriptor between indexing and replay. Use a
        // single forward read of a freshly opened revision.
        let rollout = Rollout::open(&self.path()?)?;
        let at = modified_unix_ms(rollout.metadata());
        Ok((at, read(&mut Whole(Arc::new(rollout.read().0)))?))
    }
}

/// The recent rollout snapshots requested by the daemon. Lookups still
/// resolve the thread and securely open its file before consulting the cache.
#[derive(Default)]
pub(in crate::host) struct Rollouts(Mutex<VecDeque<Arc<CachedRollout>>>);

struct CachedRollout {
    revision: FileRevision,
    /// The same file as it was last read, until its index is carried over.
    earlier: Mutex<Option<Arc<CachedRollout>>>,
    /// Same-revision readers share the index and recent small batches.
    snapshot: Mutex<Option<Snapshot>>,
}

impl CachedRollout {
    fn index(&self) -> Option<Arc<Index>> {
        match &*self.snapshot.lock().unwrap_or_else(|p| p.into_inner()) {
            Some(Snapshot::Indexed(index)) => Some(index.clone()),
            _ => None,
        }
    }
}

const BATCH_BYTES: u64 = 256 * 1024;
const MAX_EXACT_ID_HINTS: usize = 64 * 1024;

type Items = Arc<Vec<Item>>;
type BatchCache = Mutex<Option<Items>>;

enum Snapshot {
    Whole(Items),
    Indexed(Arc<Index>),
}

impl Snapshot {
    fn history(&self, rollout: Rollout, revision: FileRevision) -> Box<dyn History> {
        match self {
            Self::Whole(items) => Box::new(Whole(items.clone())),
            Self::Indexed(index) => Box::new(Codex {
                remaining: index.batches.len(),
                skipped: Vec::new(),
                cursor_hints: None,
                index: index.clone(),
                rollout,
                revision,
            }),
        }
    }
}

struct Index {
    batches: Vec<Batch>,
    ending: Ending,
    hints: Mutex<HintIndex>,
    replayed: Replayed,
}

impl Index {
    fn new(rollout: &Rollout, capture_ids: bool) -> std::io::Result<Self> {
        Ok(Self {
            ending: rollout.ending()?,
            batches: rollout.batches(BATCH_BYTES, capture_ids)?,
            hints: Mutex::default(),
            replayed: Replayed::default(),
        })
    }

    /// The index of the same file once it has grown, reading only what is
    /// new. `None` if the file is not a continuation of what was indexed.
    fn grown(&self, rollout: &Rollout, capture_ids: bool) -> std::io::Result<Option<Self>> {
        // Changed at the same length, it was rewritten rather than continued.
        if rollout.bytes() <= self.ending.end() || !rollout.continues(&self.ending) {
            return Ok(None);
        }
        let ending = rollout.ending()?;
        let batches = rollout.grown_batches(&self.batches, BATCH_BYTES, capture_ids)?;
        // The last batch was read again; those before it are as they were.
        let kept = self.batches.len().saturating_sub(1);
        let hints = {
            let hints = self.hints.lock().unwrap_or_else(|p| p.into_inner());
            let batches: HashMap<_, _> = hints
                .batches
                .iter()
                .filter(|(index, _)| **index < kept)
                .map(|(index, hints)| (*index, hints.clone()))
                .collect();
            HintIndex {
                count: batches
                    .values()
                    .map(|hints| hints.cached_hint_count())
                    .sum(),
                batches,
            }
        };
        let replayed = Replayed::default();
        {
            let mut visited = replayed.visited.lock().unwrap_or_else(|p| p.into_inner());
            let known = self
                .replayed
                .visited
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for (index, ids) in known.ids.iter().filter(|(index, _)| **index < kept) {
                visited.bytes += Visited::bytes(ids.iter());
                visited.ids.insert(*index, ids.clone());
            }
        }
        for (distance, slot) in replayed.recent.iter().enumerate() {
            let known = batches
                .len()
                .checked_sub(distance + 1)
                .filter(|index| *index < kept)
                .and_then(|index| self.replayed.recent.get(self.batches.len() - 1 - index));
            if let Some(known) = known {
                *slot.lock().unwrap_or_else(|p| p.into_inner()) =
                    known.lock().unwrap_or_else(|p| p.into_inner()).clone();
            }
        }
        Ok(Some(Self {
            batches,
            ending,
            hints: Mutex::new(hints),
            replayed,
        }))
    }
}

#[derive(Default)]
struct HintIndex {
    count: usize,
    batches: HashMap<usize, Arc<IdHints>>,
}

impl HintIndex {
    fn for_batch(
        &mut self,
        rollout: &Rollout,
        batch: &Batch,
        index: usize,
    ) -> std::io::Result<Arc<IdHints>> {
        Ok(match self.batches.entry(index) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.get().clone(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let hints = rollout.id_hints(batch, MAX_EXACT_ID_HINTS - self.count)?;
                self.count += hints.cached_hint_count();
                entry.insert(Arc::new(hints)).clone()
            }
        })
    }
}

#[derive(Default)]
struct Replayed {
    /// Recent payloads have a separate bound from the size of the file.
    recent: [BatchCache; 2],
    /// Earlier batches already visited for a cursor need only their IDs
    /// when a later request searches through them again.
    visited: Mutex<Visited>,
}

#[derive(Default)]
struct Visited {
    bytes: usize,
    ids: HashMap<usize, Box<[String]>>,
}

impl Visited {
    fn bytes<'a>(ids: impl Iterator<Item = &'a String>) -> usize {
        ids.fold(std::mem::size_of::<usize>(), |bytes, id| {
            bytes + std::mem::size_of::<String>() + id.len()
        })
    }

    fn remember(&mut self, batch: usize, items: &[Item]) {
        const MAX_BYTES: usize = 1024 * 1024;
        if self.ids.contains_key(&batch) {
            return;
        }
        let bytes = Self::bytes(items.iter().map(|item| &item.id));
        if bytes <= MAX_BYTES - self.bytes {
            self.ids
                .insert(batch, items.iter().map(|item| item.id.clone()).collect());
            self.bytes += bytes;
        }
    }
}

impl Rollouts {
    fn open(&self, rollout: Rollout, capture_ids: bool) -> std::io::Result<Box<dyn History>> {
        const MAX_ENTRIES: usize = 4;

        let Some(revision) =
            FileRevision::of(rollout.metadata()).filter(|_| rollout.supports_revision_cache())
        else {
            return Ok(Box::new(Whole(Arc::new(rollout.read().0))));
        };
        let entry = {
            let mut entries = self.0.lock().unwrap_or_else(|p| p.into_inner());
            let known = entries.iter().position(|entry| entry.revision == revision);
            let entry = known
                .and_then(|index| entries.remove(index))
                .unwrap_or_else(|| {
                    let earlier = entries
                        .iter()
                        .position(|entry| entry.revision.same_file(revision))
                        .and_then(|index| entries.remove(index));
                    Arc::new(CachedRollout {
                        revision,
                        earlier: Mutex::new(earlier),
                        snapshot: Mutex::new(None),
                    })
                });
            entries.push_front(entry.clone());
            entries.truncate(MAX_ENTRIES);
            entry
        };
        let mut cached = entry.snapshot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(snapshot) = cached.as_ref() {
            return Ok(snapshot.history(rollout, revision));
        }
        let earlier = entry
            .earlier
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if rollout.bytes() <= BATCH_BYTES {
            let (items, closing) = rollout.read();
            let items = Arc::new(items);
            if closing.as_ref().and_then(FileRevision::of) == Some(revision) && cacheable(&items) {
                *cached = Some(Snapshot::Whole(items.clone()));
            }
            return Ok(Box::new(Whole(items)));
        }
        let index = match earlier
            .as_ref()
            .and_then(|earlier| earlier.index())
            .map(|index| index.grown(&rollout, capture_ids))
            .transpose()?
            .flatten()
        {
            Some(index) => index,
            None => Index::new(&rollout, capture_ids)?,
        };
        let snapshot = Snapshot::Indexed(Arc::new(index));
        let history = snapshot.history(rollout, revision);
        if !history.still_current() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "The Codex rollout changed during a read",
            ));
        }
        *cached = Some(snapshot);
        Ok(history)
    }
}

struct Codex {
    rollout: Rollout,
    revision: FileRevision,
    index: Arc<Index>,
    remaining: usize,
    cursor_hints: Option<(String, CursorHints)>,
    // Batches skipped on a candidate index alone still need to be
    // consulted if an older item could share one of their IDs.
    skipped: Vec<(usize, Arc<IdHints>)>,
}

impl Codex {
    fn remember(&self, index: usize, items: &[Item]) {
        self.index
            .replayed
            .visited
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remember(index, items);
    }

    fn load(&self, index: usize) -> Result<Items, String> {
        let batch = &self.index.batches[index];
        let replay = || {
            self.rollout
                .replay(batch)
                .map(Arc::new)
                .map_err(|err| err.to_string())
        };
        let distance = self.index.batches.len() - 1 - index;
        let items = if let Some(slot) = self.index.replayed.recent.get(distance) {
            let mut slot = slot.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(items) = slot.as_ref() {
                items.clone()
            } else {
                let items = replay()?;
                if self.still_current() {
                    if cacheable(&items) {
                        *slot = Some(items.clone());
                    } else {
                        self.remember(index, &items);
                    }
                }
                items
            }
        } else {
            let items = replay()?;
            if self.still_current() {
                self.remember(index, &items);
            }
            items
        };
        Ok(items)
    }
}

impl History for Codex {
    fn newest(&mut self) -> Result<HistoryPage, String> {
        self.earlier()
    }

    fn earlier(&mut self) -> Result<HistoryPage, String> {
        let Some(index) = self.remaining.checked_sub(1) else {
            return Ok(HistoryPage::default());
        };
        let items = self.load(index)?;
        self.remaining = index;
        Ok((items, index != 0))
    }

    fn skip_before(
        &mut self,
        before: &str,
        seen: &mut HashSet<String>,
    ) -> Result<Option<bool>, String> {
        let Some(index) = self.remaining.checked_sub(1) else {
            return Ok(None);
        };
        let distance = self.index.batches.len() - 1 - index;
        if self
            .index
            .replayed
            .recent
            .get(distance)
            .is_some_and(|slot| slot.lock().unwrap_or_else(|p| p.into_inner()).is_some())
        {
            return Ok(None);
        }
        let visited = self
            .index
            .replayed
            .visited
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(ids) = visited.ids.get(&index) {
            if ids.iter().any(|id| matches_cursor(before, id)) {
                return Ok(None);
            }
            seen.extend(ids.iter().cloned());
        } else {
            drop(visited);
            let cursor = match &self.cursor_hints {
                Some((cached, hints)) if cached == before => *hints,
                _ => {
                    let hints = CursorHints::new(before);
                    self.cursor_hints = Some((before.to_owned(), hints));
                    hints
                }
            };
            let batch = self
                .index
                .hints
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .for_batch(&self.rollout, &self.index.batches[index], index)
                .map_err(|error| error.to_string())?;
            if batch.may_match_cursor(cursor) {
                return Ok(None);
            }
            self.skipped.push((index, batch));
        }
        self.remaining = index;
        Ok(Some(index != 0))
    }

    fn account_for_skipped(&mut self, id: &str, seen: &mut HashSet<String>) -> Result<(), String> {
        if self.skipped.is_empty() || seen.contains(id) {
            return Ok(());
        }
        let hint = IdHint::new(id);
        while let Some(slot) = self
            .skipped
            .iter()
            .position(|(_, hints)| hints.may_have_id(hint, id))
        {
            // Confirm suspected duplicates with the normal projection.
            // Matching a hint alone could hide a real entry.
            let (index, _) = self.skipped.swap_remove(slot);
            let visited = self
                .index
                .replayed
                .visited
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(ids) = visited.ids.get(&index) {
                seen.extend(ids.iter().cloned());
            } else {
                drop(visited);
                seen.extend(self.load(index)?.iter().map(|item| item.id.clone()));
            }
            if seen.contains(id) {
                break;
            }
        }
        Ok(())
    }

    /// A conversation at work grows during a read, which leaves what was
    /// indexed as it was.
    fn still_current(&self) -> bool {
        self.rollout
            .current_metadata()
            .ok()
            .as_ref()
            .and_then(FileRevision::of)
            .is_some_and(|now| {
                now == self.revision
                    || (now.len > self.revision.len && self.rollout.continues(&self.index.ending))
            })
    }
}

/// A large source turn can project to a small batch after clipping tool
/// output. Charge retained payloads, including vector storage for short rows.
fn cacheable(items: &Vec<Item>) -> bool {
    const MAX_BYTES: usize = 1024 * 1024;
    let bytes = items.iter().fold(
        items.capacity() * std::mem::size_of::<Item>(),
        |total, item| {
            total
                + item.id.capacity()
                + item.content.byte_len()
                + match &item.content {
                    ItemContent::Changes { changes, .. } => {
                        changes.capacity() * std::mem::size_of::<chat::FileChange>()
                    }
                    ItemContent::WebSearch { results, .. } => {
                        results.capacity() * std::mem::size_of::<chat::SearchResult>()
                    }
                    _ => 0,
                }
        },
    );
    bytes <= MAX_BYTES
}

type HistoryPage = (Items, bool);

/// Saved history read newest page first. Each page is oldest first and says
/// whether earlier pages remain.
trait History {
    fn newest(&mut self) -> Result<HistoryPage, String>;
    fn earlier(&mut self) -> Result<HistoryPage, String>;

    fn skip_before(
        &mut self,
        _before: &str,
        _seen: &mut HashSet<String>,
    ) -> Result<Option<bool>, String> {
        Ok(None)
    }

    fn account_for_skipped(
        &mut self,
        _id: &str,
        _seen: &mut HashSet<String>,
    ) -> Result<(), String> {
        Ok(())
    }

    fn still_current(&self) -> bool {
        true
    }
}

struct Whole(Items);

impl History for Whole {
    fn newest(&mut self) -> Result<HistoryPage, String> {
        Ok((self.0.clone(), false))
    }

    fn earlier(&mut self) -> Result<HistoryPage, String> {
        Ok(HistoryPage::default())
    }
}

/// A read-only history reader that shows a conversation as its chat does. It
/// opens the exact transcript and never starts the provider.
struct SavedPages(Box<dyn chat::protocol::Adapter>);

impl SavedPages {
    fn new(
        (spec, adapter): (
            chat::protocol::ProcessSpec,
            Box<dyn chat::protocol::Adapter>,
        ),
    ) -> Result<Self, String> {
        if !matches!(spec.transport, chat::protocol::TransportSpec::History) {
            return Err("This history cannot be read without starting its agent".into());
        }
        Ok(Self(adapter))
    }

    fn page(step: chat::protocol::Step) -> Result<HistoryPage, String> {
        if !step.writes.is_empty() {
            return Err("Reading saved history attempted a provider write".into());
        }
        let mut page = None;
        for event in step.events {
            match event {
                chat::Event::History {
                    items, has_earlier, ..
                } => {
                    page = Some((Arc::new(items), has_earlier));
                }
                chat::Event::HistoryError(error) => return Err(error),
                _ => {}
            }
        }
        Ok(page.unwrap_or_default())
    }
}

impl History for SavedPages {
    fn newest(&mut self) -> Result<HistoryPage, String> {
        Self::page(self.0.initialize()?)
    }

    fn earlier(&mut self) -> Result<HistoryPage, String> {
        Self::page(self.0.command(chat::Command::LoadEarlier)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_execution::{
        directory::{Entry, Surface},
        transcript::Content,
    };

    fn codex_source(root: &std::path::Path) -> (Source, PathBuf) {
        let id = "01a1b0ba-e200-7000-8000-000000000002";
        let day = root.join("sessions/2026/11/06");
        std::fs::create_dir_all(&day).unwrap();
        let path = day.join(format!("rollout-2026-11-06T12-00-00-{id}.jsonl"));
        let launch = Launch {
            provider: Provider::Codex,
            session_id: Some(id.into()),
            recipe: crate::model::LaunchRecipe {
                program: "codex".into(),
                arguments: Vec::new(),
                working_directory: root.into(),
                environment: [
                    ("HOME".into(), root.display().to_string()),
                    ("CODEX_HOME".into(), root.display().to_string()),
                ]
                .into(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        };
        (
            Source {
                launch,
                agent_seen: None,
            },
            path,
        )
    }

    /// The turn a run was in when it was cut off is read by the message that
    /// began it, never as the latest one.
    #[test]
    fn a_codex_turn_is_what_followed_the_runs_own_message() {
        let root = tempfile::tempdir().unwrap();
        let (source, path) = codex_source(root.path());
        let asked = |id: &str| {
            let item = serde_json::json!({"type":"event_msg","payload":{"type":"item_completed",
                "item":{"type":"UserMessage","id":"item","client_id":id,"content":[]}}});
            format!("{item}\n")
        };
        let note = saved_message("n", "Looking.").replace(
            "\"role\":\"assistant\"",
            "\"role\":\"assistant\",\"phase\":\"commentary\"",
        );
        let saved = [
            TURN,
            &asked("first"),
            &saved_message("a", "Before."),
            TURN,
            &asked("second"),
            &saved_message("b", "Half."),
            &note,
            &saved_message("c", "More."),
        ]
        .concat();
        std::fs::write(path, saved).unwrap();
        let turn = |key: &str| source.turn(key).unwrap().map(|turn| turn.did.text);
        assert_eq!(turn("codex:second").as_deref(), Some("Half.\n\nMore."));
        assert_eq!(turn("codex:never-saved"), None);
        assert_eq!(source.has_prompt("codex:second"), Ok(Some(true)));
        assert_eq!(source.has_prompt("codex:never-saved"), Ok(Some(false)));
        assert_eq!(source.has_prompt("codex-request:cagents-3"), Ok(None));
        // As an older version named it.
        assert_eq!(turn("codex-request:cagents-3"), None);
    }

    /// An older version told Codex nothing to know a turn by later, so the run
    /// is known by when it was asked for and when the service that asked ended.
    #[test]
    fn a_codex_turn_without_a_name_is_known_by_when_it_was_asked_for() {
        let root = tempfile::tempdir().unwrap();
        let (source, path) = codex_source(root.path());
        let event = |second: u32, payload: serde_json::Value| {
            let at = format!("2026-11-06T12:00:{second:02}.000Z");
            let row = serde_json::json!({"timestamp": at, "type": "event_msg", "payload": payload});
            format!("{row}\n")
        };
        let turn = |began: u32, said: &str| {
            let started = event(began, serde_json::json!({"type": "task_started"}));
            started + &saved_message(said, said)
        };
        let completed = |at: u32, answer: &str| {
            let payload =
                serde_json::json!({"type": "task_complete", "last_agent_message": answer});
            event(at, payload)
        };
        let aborted = |at| {
            event(
                at,
                serde_json::json!({"type": "turn_aborted", "reason": "interrupted"}),
            )
        };
        // Asked for at 10, by a service that ended at 20.
        let start = "2026-11-06T12:00:00Z".parse::<jiff::Timestamp>().unwrap();
        let start_ms = start.as_millisecond();
        let key = format!(
            "{UNNAMED_CODEX_TURN}{}:{}",
            start_ms + 10_000,
            start_ms + 20_000
        );
        let read = |rows: &[String]| {
            std::fs::write(&path, rows.concat()).unwrap();
            let turn = source.turn(&key).unwrap();
            assert_eq!(source.has_prompt(&key), Ok(Some(turn.is_some())));
            turn.map(|turn| (turn.did.text, turn.ended))
        };
        let before = turn(1, "Before.") + &completed(9, "Before.");
        let own = turn(11, "Done.");
        let done = |ended| Some(("Done.".to_owned(), ended));
        assert_eq!(read(&[before.clone(), own.clone()]), done(None));
        // It is over after the service, and Codex begins the next one alone.
        let later = turn(23, "Later.") + &completed(24, "Later.");
        let whole = [
            before.clone(),
            own.clone(),
            completed(22, "Done."),
            later.clone(),
        ];
        assert_eq!(read(&whole), done(Some(State::Succeeded)));
        // Somebody stopped it, which nothing else says.
        let stopped = [before.clone(), own, aborted(22), later.clone()];
        assert_eq!(read(&stopped), done(Some(State::Cancelled)));
        // Codex has yet to begin it, and begins it after the service ended.
        assert_eq!(read(std::slice::from_ref(&before)), None);
        let late = turn(21, "Done.") + &completed(22, "Done.");
        let late = [before.clone(), late, later];
        assert_eq!(read(&late), done(Some(State::Succeeded)));
        // A turn that doesn't say when it began could be either.
        assert_eq!(read(&[before, TURN.into()]), None);
    }

    /// Only the provider's own record that it completed the turn with an
    /// answer says that it did, and what came later isn't part of it.
    #[test]
    fn a_codex_turn_is_answered_only_where_its_record_says_so() {
        let root = tempfile::tempdir().unwrap();
        let (source, path) = codex_source(root.path());
        let event = |payload: serde_json::Value| {
            format!(
                "{}\n",
                serde_json::json!({"type":"event_msg","payload":payload})
            )
        };
        let asked = event(serde_json::json!({"type":"item_completed",
            "item":{"type":"UserMessage","id":"item","client_id":"run","content":[]}}));
        let complete = |answer: Option<&str>| {
            event(serde_json::json!({"type":"task_complete","last_agent_message":answer}))
        };
        let used = |input: u64, output: u64| {
            event(serde_json::json!({"type":"token_count","info":{
                "total_token_usage":{"input_tokens":input,"output_tokens":output},
                "last_token_usage":{"total_tokens":500},
                "model_context_window":200_000}}))
        };
        let later = [
            TURN,
            &saved_message("z", "Later."),
            &used(1_900, 90),
            &complete(Some("Later.")),
        ]
        .concat();
        let read = |ending: &str| {
            let answer = saved_message("a", "Done.");
            let saved = [TURN, &asked, &answer, &used(900, 40), ending, &later].concat();
            std::fs::write(&path, saved).unwrap();
            let turn = source.turn("codex:run").unwrap().unwrap();
            assert_eq!(turn.did.text, "Done.", "{ending}");
            assert_eq!(
                (turn.did.usage.input_tokens, turn.did.usage.output_tokens),
                (900, 40)
            );
            assert_eq!(turn.did.usage.context_tokens, 500);
            turn.ended
        };
        assert_eq!(read(&complete(Some("Done."))), Some(State::Succeeded));
        for ending in [
            String::new(),
            complete(None),
            event(serde_json::json!({"type":"turn_aborted","reason":"interrupted"})),
            event(serde_json::json!({"type":"error","message":"stream lost"}))
                + &complete(Some("Done.")),
            event(
                serde_json::json!({"type":"task_complete","last_agent_message":"Done.",
                "error":{"message":"stream lost"}}),
            ),
        ] {
            assert_eq!(read(&ending), None, "{ending}");
        }
    }

    #[test]
    fn a_claude_turn_is_what_followed_the_runs_own_prompt() {
        let text = |id: &str, role, thinking, text: &str| Item {
            id: id.into(),
            role,
            content: ItemContent::Text {
                text: text.into(),
                thinking,
                phase: Phase::Final,
            },
            started_at: None,
            at: None,
        };
        let mut history = Whole(Arc::new(vec![
            text("first:0", Role::User, false, "Do it"),
            text("m1:0", Role::Assistant, false, "Before."),
            text("second:0", Role::User, false, "Go on"),
            text("m2:0", Role::Assistant, true, "Hm."),
            text("m2:1", Role::Assistant, false, "Half."),
            text("steer:0", Role::User, false, "Also this"),
            text("m3:0", Role::Assistant, false, "More."),
        ]));
        let mut turn = |prompt| {
            after_prompt(&mut history, prompt)
                .unwrap()
                .map(|items| reply(items.iter()))
        };
        assert_eq!(turn("second").as_deref(), Some("Half.\n\nMore."));
        assert_eq!(turn("secon"), None);
    }

    /// Writes what Claude saves of `messages`, in order, over what it had.
    fn saved_claude(root: &std::path::Path, messages: &[serde_json::Value]) -> Source {
        let source = long_claude(root, 0);
        let mut parent = None::<String>;
        let mut saved = String::new();
        for (at, message) in messages.iter().enumerate() {
            let uuid = uuid::Uuid::from_u128(at as u128 + 1).to_string();
            let mut record = serde_json::json!({
                "uuid":uuid,"parentUuid":parent,
                "sessionId":source.launch.session_id,
                "timestamp":jiff::Timestamp::from_second(at as i64).unwrap().to_string()
            });
            record
                .as_object_mut()
                .unwrap()
                .extend(message.as_object().unwrap().clone());
            saved.push_str(&format!("{record}\n"));
            parent = Some(uuid);
        }
        std::fs::write(source.path().unwrap(), saved).unwrap();
        source
    }

    #[test]
    fn an_oh_my_pi_conversation_is_read_from_its_session_file() {
        let root = tempfile::tempdir().unwrap();
        let mut source = long_claude(root.path(), 0);
        source.launch.provider = Provider::Omp;
        let id = source.launch.session_id.clone().unwrap();
        let recipe = &mut source.launch.recipe;
        recipe
            .environment
            .insert("HOME".into(), root.path().to_string_lossy().into_owned());
        let folder = root.path().join(".omp/agent/sessions/project");
        std::fs::create_dir_all(&folder).unwrap();
        let message = |id: &str, parent: Option<&str>, role: &str, text: &str| {
            serde_json::json!({"type":"message","id":id,"parentId":parent,
                "timestamp":"2027-01-01T00:00:00.000Z",
                "message":{"role":role,"timestamp":1,"content":text}})
        };
        let lines = [
            serde_json::json!({"type":"session","id":id}),
            message("a", None, "user", "Look"),
            message("b", Some("a"), "assistant", "Found it"),
        ];
        std::fs::write(
            folder.join(format!("2027-01-01T00-00-00-000Z_{id}.jsonl")),
            lines.map(|line| format!("{line}\n")).concat(),
        )
        .unwrap();
        let (saved, (entries, _)) = source
            .page(&Rollouts::default(), &query(None), |_| None)
            .unwrap();
        assert!(saved.is_some());
        let said: Vec<_> = entries
            .iter()
            .filter_map(|entry| match &entry.content {
                Content::User(text) | Content::Assistant { text, .. } => Some(text.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(said, ["Look", "Found it"]);

        source.launch.provider = Provider::Vibe;
        let refused = source
            .page(&Rollouts::default(), &query(None), |_| None)
            .unwrap_err();
        assert_eq!(
            refused,
            "cagents can't read Mistral Vibe conversations back yet"
        );
    }

    /// A chat is told only what is new where its provider's own record has the
    /// instructions, whole and last, and nothing was put in their place.
    #[test]
    fn a_chat_has_its_instructions_only_where_its_provider_saved_them() {
        use crate::chat::run_again;
        const RULES: &str = "Look at the release\n\nv1";
        let user = |text: &str| serde_json::json!({"type":"user","message":{"role":"user","content":text}});
        let said = serde_json::json!({"type":"assistant","message":{"role":"assistant","id":"m",
            "content":[{"type":"text","text":RULES}]}});
        let mut compacted = user("This session goes on from one that ran out of context.");
        compacted["isCompactSummary"] = true.into();
        let told = Told::fixture(RULES, &[("Only report", Holds::Others)]);
        let short = run_again::of(uuid::Uuid::nil(), None);
        let again = chat::ask_again(RULES, chat::CONTINUE_AFTER_CUT);
        // As instructions with an image are saved.
        let pictured = serde_json::json!({"type":"user","message":{"role":"user","content":[
            {"type":"text","text":RULES},
            {"type":"text","text":"[Image 1]"},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgo="}}
        ]}});
        let others = run_again::replacing("Forgotten since");
        let replaced = run_again::replacing(RULES);
        for (messages, has) in [
            (vec![], Instructions::Missing),
            (vec![user("Hello")], Instructions::Missing),
            (vec![user(RULES), said.clone()], Instructions::Same),
            (vec![pictured, said.clone()], Instructions::Same),
            // One that it was stopped on before it did anything may be taken back.
            (vec![user(RULES)], Instructions::Unclear),
            (vec![user(&again), said.clone()], Instructions::Same),
            (
                vec![user(RULES), said.clone(), user(&short), user("And?")],
                Instructions::Same,
            ),
            // What others quote of them, or the agent says, isn't them.
            (vec![said.clone()], Instructions::Missing),
            (vec![user(&format!("> {RULES}"))], Instructions::Missing),
            (vec![user(&short)], Instructions::Missing),
            (vec![user(RULES), compacted.clone()], Instructions::Unclear),
            (
                vec![user(RULES), compacted, user(RULES), said.clone()],
                Instructions::Same,
            ),
            (vec![user(RULES), user("Only report")], Instructions::Others),
            (
                vec![user(RULES), user("Only report"), user(&short)],
                Instructions::Others,
            ),
            (
                vec![user("Only report"), user(&replaced), said.clone()],
                Instructions::Same,
            ),
            (vec![user(RULES), user(&others)], Instructions::Others),
        ] {
            let root = tempfile::tempdir().unwrap();
            let source = saved_claude(root.path(), &messages);
            assert_eq!(
                source.instructions(&Rollouts::default(), &told).unwrap(),
                has,
                "{messages:?}"
            );
        }
        // Claude's record keeps what it went back from, on another branch.
        let after = |parent: Option<u128>, mut message: serde_json::Value| {
            message["parentUuid"] = parent
                .map(|parent| uuid::Uuid::from_u128(parent).to_string())
                .into();
            message
        };
        let hello = || user("Hello");
        let mut aside = after(None, hello());
        aside["isSidechain"] = true.into();
        for (messages, has) in [
            (
                vec![user(RULES), said.clone(), after(None, hello())],
                Instructions::Unclear,
            ),
            (
                vec![hello(), user(RULES), said.clone(), after(Some(1), hello())],
                Instructions::Unclear,
            ),
            (
                vec![user(RULES), said.clone(), hello(), after(Some(2), hello())],
                Instructions::Same,
            ),
            (vec![user(RULES), said.clone(), aside], Instructions::Same),
        ] {
            let root = tempfile::tempdir().unwrap();
            let source = saved_claude(root.path(), &messages);
            assert_eq!(
                source.instructions(&Rollouts::default(), &told).unwrap(),
                has,
                "{messages:?}"
            );
        }
        let root = tempfile::tempdir().unwrap();
        let source = saved_claude(root.path(), &[user(RULES)]);
        std::fs::remove_file(source.path().unwrap()).unwrap();
        assert!(source.instructions(&Rollouts::default(), &told).is_err());
    }

    /// Codex says in a record of its own that it took turns back, and its
    /// conversation still shows them.
    #[test]
    fn a_codex_chat_that_took_turns_back_may_lack_its_instructions() {
        let told = Told::fixture("Look at the release", &[]);
        let event = |payload: serde_json::Value| {
            format!(
                "{}\n",
                serde_json::json!({"type":"event_msg","payload":payload})
            )
        };
        let asked = |text: &str| {
            let message = serde_json::json!({"type":"response_item","payload":{
                "type":"message","role":"user","content":[{"type":"input_text","text":text}]}});
            format!("{TURN}{message}\n{}", saved_message("m", "Done"))
        };
        let compacted = format!(
            "{}\n",
            serde_json::json!({"type":"compacted","payload":{"message":"So far"}})
        );
        let back = r#""type":"thread_rolled_back""#;
        for (saved, has) in [
            (asked("Look at the release"), Instructions::Same),
            (
                asked("Look at the release") + &asked(back),
                Instructions::Same,
            ),
            (
                asked("Look at the release")
                    + &event(serde_json::json!({"type":"thread_rolled_back","num_turns":1})),
                Instructions::Unclear,
            ),
            (
                asked("Look at the release")
                    + &event(serde_json::json!({"type":"thread_rolled_back","num_turns":1}))
                    + &asked("Look at the release"),
                Instructions::Same,
            ),
            (
                asked("Look at the release") + &compacted,
                Instructions::Unclear,
            ),
            (asked("Look at it"), Instructions::Missing),
        ] {
            let root = tempfile::tempdir().unwrap();
            let (source, path) = codex_source(root.path());
            std::fs::write(path, &saved).unwrap();
            assert_eq!(
                source.instructions(&Rollouts::default(), &told).unwrap(),
                has,
                "{saved}"
            );
        }
    }

    #[test]
    fn what_followed_a_runs_turn_puts_the_last_reply_first() {
        let item = |id: &str, role, content| Item {
            id: id.into(),
            role,
            content,
            started_at: None,
            at: None,
        };
        let text = |id: &str, role, text: &str| {
            let content = ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: Phase::Final,
            };
            item(id, role, content)
        };
        let said = |id: &str, words: &str| text(id, Role::Assistant, words);
        let notice = |id: &str| {
            let content = ItemContent::Delivery {
                kind: chat::DeliveryKind::Notice,
                from: String::new(),
                sender: "task".into(),
                summary: "Agent \"Review\" finished".into(),
                body: String::new(),
            };
            item(id, Role::User, content)
        };
        let after = |run: &str, items: &[Item]| later_reply(items, run, |item| item.id == "mail");
        let later = |items: &[Item]| after("I started two agents.", items);
        let started = said("m1", "I started two agents.");

        assert_eq!(later(std::slice::from_ref(&started)), None);
        assert_eq!(later(&[started.clone(), notice("n1")]), None, "silent");
        assert_eq!(
            later(&[
                started.clone(),
                notice("n1"),
                said("m2", "Two bugs: A and B."),
                notice("n2"),
                said("m3", "The second agent agrees."),
                notice("n3"),
            ])
            .as_deref(),
            Some(
                "The second agent agrees.\n\nEarlier:\n\nTwo bugs: A and B.\n\nI started two agents."
            )
        );
        assert_eq!(
            later(&[
                started.clone(),
                text("mail", Role::User, "From another agent"),
                said("m2", "Noted."),
            ])
            .as_deref(),
            Some("Noted.\n\nEarlier:\n\nI started two agents.")
        );
        assert_eq!(
            later(&[
                started,
                notice("n1"),
                said("m2", "Two bugs."),
                text("theirs", Role::User, "Fix them"),
                said("m3", "Fixed."),
            ]),
            None,
            "a person's exchange isn't what the run said"
        );

        let started = said("m1", "I started two agents.");
        assert_eq!(
            after(
                "Read the code.\n\nI started two agents.",
                &[started.clone(), notice("n1"), said("m2", "Two bugs.")]
            )
            .as_deref(),
            Some("Two bugs.\n\nEarlier:\n\nRead the code.\n\nI started two agents."),
            "what it said before a limit stopped it stays"
        );
        let in_its_turn = [
            started.clone(),
            notice("n1"),
            said("m2", "One is done."),
            notice("n2"),
            said("m3", "Two bugs."),
        ];
        let own = "I started two agents.\n\nOne is done.";
        assert_eq!(after(own, &in_its_turn[..3]), None, "its own turn");
        assert_eq!(
            after(own, &in_its_turn).as_deref(),
            Some("Two bugs.\n\nEarlier:\n\nI started two agents.\n\nOne is done.")
        );
        assert_eq!(
            after("", &[notice("n1"), said("m2", "Two bugs.")]).as_deref(),
            Some("Two bugs.")
        );

        // Neither a failure nor what only its reader is told is a reply, or
        // parts one.
        let limit = "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)";
        let mut failed = said("m3", limit);
        assert!(chat::failure::mark_provider_error(
            Provider::Claude,
            &mut failed
        ));
        for limited in [failed, said("m3", limit)] {
            assert_eq!(
                later(&[
                    started.clone(),
                    notice("n1"),
                    said("m2", "Two bugs."),
                    notice("n2"),
                    limited,
                ])
                .as_deref(),
                Some("Two bugs.\n\nEarlier:\n\nI started two agents.")
            );
        }
        let mut compacted = notice("c1");
        compacted.role = Role::System;
        assert_eq!(
            later(&[
                started.clone(),
                compacted.clone(),
                said("m2", "Both still work."),
            ]),
            None
        );
        assert_eq!(
            later(&[
                started,
                notice("n1"),
                said("m2", "Two bugs:"),
                compacted,
                said("m3", "A and B."),
            ])
            .as_deref(),
            Some("Two bugs:\n\nA and B.\n\nEarlier:\n\nI started two agents.")
        );
    }

    fn saved_message(id: &str, text: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type":"response_item","payload":{
                "type":"message","id":id,"role":"assistant",
                "content":[{"type":"output_text","text":text}]
            }})
        )
    }

    const TURN: &str = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n";

    fn query(before: Option<String>) -> Query {
        Query {
            session: "fixture".into(),
            before,
            limit: 3,
            tools: true,
            full: false,
        }
    }

    /// A saved transcript reads as the window shows it: a turn an update
    /// stopped isn't the person's stop, and their own stop stays theirs.
    #[test]
    fn a_turn_an_update_stopped_is_not_read_as_the_persons_stop() {
        let asked = |id: &str, text: &str| Item {
            id: id.into(),
            role: chat::Role::User,
            content: ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: chat::Phase::default(),
            },
            started_at: None,
            at: None,
        };
        let items = Arc::new(vec![
            chat::stopped_notice("theirs".into()),
            asked("asked", "Try the other way"),
            chat::stopped_notice("updated".into()),
            asked("carried-on", chat::CONTINUE_AFTER_UPDATE),
        ]);
        let mut query = query(None);
        query.limit = 10;
        let (entries, _) = page(&mut Whole(items), &query, |_| None).unwrap();
        let summary = |id: &str| {
            entries
                .iter()
                .find(|entry| entry.id == id)
                .and_then(|entry| match &entry.content {
                    Content::Delivery { summary, .. } => Some(summary.as_str()),
                    _ => None,
                })
        };
        assert_eq!(summary("theirs"), Some(chat::STOPPED_UNATTRIBUTED_NOTICE));
        assert_eq!(summary("updated"), Some(chat::STOPPED_BY_UPDATE_NOTICE));
    }

    #[test]
    fn codex_batched_pages_match_whole_history_for_cold_and_warm_cursors() {
        use crate::agent_execution::transcript::cursor;
        use std::io::Write as _;

        let root = tempfile::tempdir().unwrap();
        let (source, path) = codex_source(root.path());
        let mut file = std::fs::File::create(&path).unwrap();
        let payload = "x".repeat(BATCH_BYTES as usize / 3);
        for turn in 0..24 {
            file.write_all(TURN.as_bytes()).unwrap();
            // The newer copy of this ID excludes the old one even when its
            // batch is skipped. An unprojected newer ID must leave the
            // older entry visible.
            let (id, text) = match turn {
                2 => ("hidden-duplicate".into(), format!("{turn} {payload}")),
                3 | 12 => ("duplicate".into(), format!("{turn} {payload}")),
                4 => (String::new(), format!("{turn} {payload}")),
                16 => ("hidden-duplicate".into(), String::new()),
                // This exact ID also names turn 5 as a short cursor.
                18 => (cursor("turn-5"), format!("{turn} {payload}")),
                _ => (format!("turn-{turn}"), format!("{turn} {payload}")),
            };
            file.write_all(saved_message(&id, &text).as_bytes())
                .unwrap();
        }
        drop(file);
        let whole = Arc::new(Rollout::open(&path).unwrap().read().0);
        let over_budget = Snapshot::Indexed(Arc::new(Index {
            hints: Mutex::new(HintIndex {
                count: MAX_EXACT_ID_HINTS,
                batches: HashMap::new(),
            }),
            ..Index::new(&Rollout::open(&path).unwrap(), true).unwrap()
        }));
        for before in [
            None,
            Some(cursor("line-9")),
            Some("line-9".into()),
            Some("turn-5".into()),
            Some(cursor("turn-5")),
            Some("missing".into()),
        ] {
            let rollouts = Rollouts::default();
            let query = query(before);
            let expected = page(&mut Whole(whole.clone()), &query, |_| None);
            let actual = || {
                source
                    .page(&rollouts, &query, |_| None)
                    .map(|(_, entries)| entries)
            };
            assert_eq!(actual(), expected);
            assert_eq!(actual(), expected);

            let overflow_page = || {
                let rollout = Rollout::open(&path).unwrap();
                let revision = FileRevision::of(rollout.metadata()).unwrap();
                let mut history = over_budget.history(rollout, revision);
                page(&mut *history, &query, |_| None)
            };
            assert_eq!(overflow_page(), expected);
            assert_eq!(overflow_page(), expected);
        }
    }

    #[test]
    fn codex_cold_cursor_leaves_unrelated_newer_batches_unread() {
        use std::{fs, io::Write as _};

        let root = tempfile::tempdir().unwrap();
        let (source, path) = codex_source(root.path());
        let mut file = fs::File::create(path).unwrap();
        let padding = "x".repeat(BATCH_BYTES as usize / 2);
        for turn in 0..8 {
            let id = if turn == 1 || turn == 5 {
                "duplicate".into()
            } else {
                format!("turn-{turn}")
            };
            write!(
                file,
                "{TURN}{}{}",
                saved_message("padding", &padding),
                saved_message(&id, &padding)
            )
            .unwrap();
        }
        drop(file);

        let rollouts = Rollouts::default();
        let (_, (entries, _)) = source
            .page(&rollouts, &query(Some("turn-2".into())), |_| None)
            .unwrap();
        assert!(entries.iter().all(|entry| entry.id != "duplicate"));
        let cache = rollouts.0.lock().unwrap();
        let snapshot = cache[0].snapshot.lock().unwrap();
        let Some(Snapshot::Indexed(index)) = snapshot.as_ref() else {
            panic!("expected batched history");
        };
        assert_eq!(index.batches.len(), 8);
        // The newest batch is needed to settle the repeated padding ID.
        // Neither its neighbor nor other intervening batches contain IDs
        // that can affect this page.
        assert!(index.replayed.recent[0].lock().unwrap().is_some());
        assert!(index.replayed.recent[1].lock().unwrap().is_none());
        let visited = index.replayed.visited.lock().unwrap();
        assert_eq!(visited.ids.len(), 4);
        for batch in [0, 1, 2, 5] {
            assert!(visited.ids.contains_key(&batch), "batch {batch}");
        }
    }

    #[test]
    fn codex_cold_near_tail_hints_stop_at_the_cursor_batch() {
        use crate::agent_execution::transcript::cursor;
        use std::io::Write as _;

        let root = tempfile::tempdir().unwrap();
        let (source, path) = codex_source(root.path());
        let mut file = std::fs::File::create(&path).unwrap();
        let padding = "x".repeat(BATCH_BYTES as usize / 2);
        for turn in 0..24 {
            let id = match turn {
                19 | 20 => String::new(),
                // Shadow turn 19's generated ID from a skipped newer batch.
                22 => "line-59".into(),
                _ => format!("reply-{turn}"),
            };
            write!(
                file,
                "{TURN}{}{}",
                saved_message(&format!("request-{turn}"), &padding),
                saved_message(&id, &padding)
            )
            .unwrap();
        }
        drop(file);

        let whole = Arc::new(Rollout::open(&path).unwrap().read().0);
        for before in ["line-62".into(), cursor("line-62")] {
            let rollouts = Rollouts::default();
            let query = query(Some(before));
            let expected = page(&mut Whole(whole.clone()), &query, |_| None).unwrap();
            let actual = source.page(&rollouts, &query, |_| None).unwrap().1;
            assert_eq!(actual, expected);
            assert!(actual.0.iter().all(|entry| entry.id != "line-59"));

            let cache = rollouts.0.lock().unwrap();
            let snapshot = cache[0].snapshot.lock().unwrap();
            let Some(Snapshot::Indexed(index)) = snapshot.as_ref() else {
                panic!("expected batched history");
            };
            assert_eq!(index.batches.len(), 24);
            let hints = index.hints.lock().unwrap();
            assert_eq!(hints.batches.len(), 4);
            for batch in 20..24 {
                assert!(hints.batches.contains_key(&batch), "batch {batch}");
            }
        }
    }

    #[test]
    fn codex_reuses_turn_index_when_cursor_hints_are_added() {
        use std::fs;

        let root = tempfile::tempdir().unwrap();
        let (source, path) = codex_source(root.path());
        let padding = "x".repeat(BATCH_BYTES as usize / 2);
        let records: String = (0..9)
            .map(|turn| {
                let reply = saved_message(&format!("reply-{turn}"), &padding);
                format!("{TURN}{reply}{reply}")
            })
            .collect();
        fs::write(&path, &records).unwrap();
        let rollouts = Rollouts::default();
        let read = |before: Option<&str>| {
            source
                .page(&rollouts, &query(before.map(str::to_owned)), |_| None)
                .map(|(_, page)| page)
        };
        let index = || {
            let cache = rollouts.0.lock().unwrap();
            let snapshot = cache[0].snapshot.lock().unwrap();
            let Some(Snapshot::Indexed(index)) = snapshot.as_ref() else {
                panic!("expected batched history");
            };
            index.clone()
        };
        let earlier = read(None).unwrap().1.unwrap();
        let turns = index();
        assert_eq!(earlier, "reply-6");
        read(Some("reply-8")).unwrap();
        assert!(Arc::ptr_eq(&turns, &index()));
        read(Some(&earlier)).unwrap();
        assert!(Arc::ptr_eq(&turns, &index()));
        let expected = read(Some("reply-1")).unwrap();
        let indexed = index();
        assert!(Arc::ptr_eq(&turns, &indexed));
        let hints = indexed.hints.lock().unwrap();
        assert!(hints.batches.contains_key(&1));
        assert!(!hints.batches.contains_key(&0));
        drop(hints);

        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, records.replace("reply-1", "updated")).unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_eq!(read(Some("updated")).unwrap(), expected);
        assert!(read(Some("reply-1")).is_err());
    }

    #[test]
    fn codex_batch_index_follows_appends_and_in_place_rewrites() {
        use std::{fs, io::Write as _};

        let root = tempfile::tempdir().unwrap();
        let (source, path) = codex_source(root.path());
        let old = saved_message("old", &"x".repeat(BATCH_BYTES as usize));
        let complete = saved_message("new", "finished");
        let split = complete.len() / 2;
        fs::write(&path, format!("{TURN}{old}{TURN}{}", &complete[..split])).unwrap();
        let rollouts = Rollouts::default();
        let query = query(None);
        let latest = || source.page(&rollouts, &query, |_| None).unwrap().1.0;
        assert_eq!(latest()[0].id, "old");
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&complete.as_bytes()[split..])
            .unwrap();
        assert_eq!(latest()[1].id, "new");

        // Growing in place can also rewrite previous records and introduce
        // new turn boundaries. No prefix inferred from length may survive.
        let corrected = saved_message("corrected", &"y".repeat(BATCH_BYTES as usize + 500));
        fs::write(&path, format!("{TURN}{corrected}{TURN}{complete}")).unwrap();
        let entries = latest();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "corrected");
        assert_eq!(entries[1].id, "new");

        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let edited = corrected.replace("corrected", "different");
        assert_eq!(corrected.len(), edited.len());
        fs::write(&path, format!("{TURN}{edited}{TURN}{complete}")).unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_eq!(latest()[0].id, "different");
    }

    #[test]
    fn codex_page_of_a_conversation_at_work_keeps_its_index() {
        use std::{cell::Cell, fs, io::Write as _};

        let root = tempfile::tempdir().unwrap();
        let (source, path) = codex_source(root.path());
        let older = saved_message("older", &"x".repeat(BATCH_BYTES as usize));
        let newer = saved_message("newer", "present at open");
        fs::write(&path, format!("{TURN}{older}{TURN}{newer}")).unwrap();
        let rollouts = Rollouts::default();
        let read = |grows: bool| {
            let grown = Cell::new(!grows);
            let (_, (entries, _)) = source
                .page(&rollouts, &query(None), |_| {
                    if !grown.replace(true) {
                        fs::OpenOptions::new()
                            .append(true)
                            .open(&path)
                            .unwrap()
                            .write_all(saved_message("next", "written meanwhile").as_bytes())
                            .unwrap();
                    }
                    None
                })
                .unwrap();
            entries.into_iter().map(|item| item.id).collect::<Vec<_>>()
        };
        // Starting over would have found the message written meanwhile.
        assert_eq!(read(true), ["older", "newer"]);
        assert_eq!(read(false), ["older", "newer", "next"]);
    }

    #[test]
    fn codex_archived_rewrite_during_page_resolves_the_session_again() {
        use std::{cell::Cell, fs};

        let root = tempfile::tempdir().unwrap();
        let (source, path) = codex_source(root.path());
        let older = saved_message("older", &"x".repeat(BATCH_BYTES as usize));
        let newer = saved_message("newer", "present at open");
        fs::write(&path, format!("{TURN}{older}{TURN}{newer}")).unwrap();

        let archive = root.path().join("archived_sessions");
        fs::create_dir(&archive).unwrap();
        let archived = archive.join(path.file_name().unwrap());
        let changed = Cell::new(false);
        let rollouts = Rollouts::default();
        let (_, (entries, _)) = source
            .page(&rollouts, &query(None), |_| {
                if !changed.replace(true) {
                    let replacement = saved_message("replacement", "present after rewrite");
                    fs::rename(&path, &archived).unwrap();
                    fs::write(&archived, replacement).unwrap();
                }
                None
            })
            .unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["replacement"]
        );
    }

    #[test]
    fn codex_caches_a_large_turn_when_its_projected_payload_is_small() {
        let root = tempfile::tempdir().unwrap();
        let (_source, path) = codex_source(root.path());
        let records = [
            serde_json::json!({"type":"response_item","payload":{
                "type":"function_call","call_id":"large","name":"exec_command","arguments":"run"
            }}),
            serde_json::json!({"type":"response_item","payload":{
                "type":"function_call_output","call_id":"large","output":"x".repeat(BATCH_BYTES as usize * 2)
            }}),
        ];
        let transcript = records
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, transcript).unwrap();
        let rollouts = Rollouts::default();
        let read = || {
            rollouts
                .open(Rollout::open(&path).unwrap(), false)
                .unwrap()
                .newest()
                .unwrap()
                .0
        };
        let first = read();
        assert_eq!(first.len(), 1);
        assert!(Arc::ptr_eq(&first, &read()));
    }

    fn open_codex(source: &Source, rollouts: &Rollouts) -> (Option<u64>, Box<dyn History>) {
        let rollout = Rollout::open(&source.path().unwrap()).unwrap();
        (
            modified_unix_ms(rollout.metadata()),
            rollouts.open(rollout, false).unwrap(),
        )
    }

    fn member(id: &str, lineage: &str, relation: Relation, exited: bool) -> Member {
        let session = Entry {
            id: id.parse().unwrap(),
            surface: Surface::Chat,
            provider: Some(Provider::Claude),
            title: None,
            channel: None,
            view_scope: None,
            channel_repository: None,
            lineage_channel: None,
            state: crate::agent::ActivityState::Idle,
            directory: None,
            worktree: None,
            project: None,
            project_name: None,
            delegation: None,
            relation,
            lineage: Lineage(lineage.parse().unwrap()),
        };
        Member {
            session,
            exited,
            failure: None,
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

    const ORIGINAL: &str = "11111111-0000-4000-8000-000000000001";
    const RELAUNCH: &str = "22222222-0000-4000-8000-000000000002";
    const OTHER: &str = "33333333-0000-4000-8000-000000000003";

    fn listing(sessions: Vec<Member>) -> directory::Listing {
        directory::Listing {
            caller: None,
            sessions,
            served: directory::Wanted::Scope(Scope::All),
            saved: Default::default(),
            placement: Default::default(),
        }
    }

    #[test]
    fn handles_name_one_session_and_a_relaunch_supersedes_its_exited_original() {
        let relaunched = listing(vec![
            member(ORIGINAL, ORIGINAL, Relation::Parent, true),
            member(RELAUNCH, ORIGINAL, Relation::Parent, false),
            member(OTHER, OTHER, Relation::Peer, false),
        ]);
        let id = |handle| {
            resolve(
                &relaunched,
                &HashMap::new(),
                &HashSet::new(),
                &[],
                None,
                handle,
            )
            .map(|member| member.session.id.to_string())
        };
        assert_eq!(id("parent").unwrap(), RELAUNCH);
        assert_eq!(id("2222").unwrap(), RELAUNCH);
        assert_eq!(id("3333").unwrap(), OTHER);
        // A session ID names that exact session, even an exited one.
        assert_eq!(id("1111").unwrap(), ORIGINAL);
        assert!(id("111").unwrap_err().contains("at least 4"));
        assert!(id("4444").unwrap_err().contains("cagents ls --channel"));

        let exited_only = listing(vec![member(ORIGINAL, ORIGINAL, Relation::Parent, true)]);
        assert_eq!(
            resolve(
                &exited_only,
                &HashMap::new(),
                &HashSet::new(),
                &[],
                None,
                "parent",
            )
            .unwrap()
            .session
            .id
            .to_string(),
            ORIGINAL,
            "an exited parent is still readable"
        );
        let twins = listing(vec![
            member(ORIGINAL, OTHER, Relation::Peer, false),
            member(RELAUNCH, OTHER, Relation::Peer, false),
        ]);
        assert!(
            resolve(&twins, &HashMap::new(), &HashSet::new(), &[], None, "3333")
                .unwrap_err()
                .contains("2 sessions match")
        );
    }

    #[test]
    fn a_conversation_left_in_one_terminal_is_read_where_it_goes_on() {
        let conversation = "abcd1234-0000-4000-8000-000000000004";
        let named = |ids: &[&str]| -> HashMap<TerminalId, String> {
            ids.iter()
                .map(|id| (id.parse().unwrap(), conversation.to_owned()))
                .collect()
        };
        let sessions = listing(vec![
            member(ORIGINAL, ORIGINAL, Relation::Peer, true),
            member(RELAUNCH, RELAUNCH, Relation::Peer, false),
        ]);
        let resolved = |conversations: &HashMap<TerminalId, String>, handle| {
            resolve(&sessions, conversations, &HashSet::new(), &[], None, handle)
                .map(|member| member.session.id.to_string())
        };
        // Left everywhere it was, it still reads, from any of them.
        let left = listing(vec![
            member(ORIGINAL, ORIGINAL, Relation::Peer, true),
            member(RELAUNCH, RELAUNCH, Relation::Peer, true),
        ]);
        assert!(
            resolve(
                &left,
                &named(&[ORIGINAL, RELAUNCH]),
                &HashSet::new(),
                &[],
                None,
                "abcd",
            )
            .is_ok()
        );
        let shared = named(&[ORIGINAL, RELAUNCH]);
        assert_eq!(resolved(&shared, "abcd").unwrap(), RELAUNCH);
        assert_eq!(resolved(&shared, "1111").unwrap(), ORIGINAL);
        // Another conversation that only starts alike is not the same one.
        let mut alike = shared;
        alike.insert(
            ORIGINAL.parse().unwrap(),
            "abcd5678-0000-4000-8000-000000000005".into(),
        );
        assert!(
            resolved(&alike, "abcd")
                .unwrap_err()
                .contains("2 sessions match")
        );
    }

    #[test]
    fn only_an_agent_seen_running_corrects_a_listing_that_says_it_exited() {
        let root = tempfile::tempdir().unwrap();
        let (mut source, _) = codex_source(root.path());
        let id = "11111111-1111-4111-8111-111111111111";
        let mut listed = member(id, id, Relation::Peer, true);
        listed.session.provider = Some(Provider::Claude);
        let mut headed = |agent_seen| {
            source.agent_seen = agent_seen;
            let mut session = listed.clone();
            source.head(&mut session);
            (session.exited, session.session.provider)
        };
        // One started since the listing was made, here of another provider.
        assert_eq!(headed(Some(true)), (false, Some(Provider::Codex)));
        // None was seen, or none was looked for: the listing stands.
        assert_eq!(headed(Some(false)), (true, Some(Provider::Claude)));
        assert_eq!(headed(None), (true, Some(Provider::Claude)));
    }

    fn named_agent_record(
        id: &str,
        name: Option<&str>,
        origin: Origin,
        session: Option<TerminalId>,
    ) -> Agent {
        let placement = Placement::Channel(crate::model::ChannelId::new());
        Agent {
            name: name.map(str::to_owned),
            id: id.parse().unwrap(),
            origin,
            spec: crate::agent_execution::Spec {
                provider: Provider::Claude,
                account: None,
                target: crate::agent_execution::Target {
                    repository: "/repo".into(),
                    directory: "/repo".into(),
                    placement: Some(placement.clone()),
                },
                surface: crate::agent_execution::Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            placement,
            session: session.map(|session_id| {
                HostedSession::Chat(chat::Session {
                    id: session_id,
                    proof: None,
                    terminal: None,
                    native_continuity: Default::default(),
                    owned_codex_listener: None,
                    launch: Launch {
                        provider: Provider::Claude,
                        recipe: crate::model::LaunchRecipe {
                            program: "claude".into(),
                            arguments: Vec::new(),
                            working_directory: "/repo".into(),
                            environment: Default::default(),
                            unset_environment: Default::default(),
                        },
                        session_id: Some("conversation".into()),
                        draft_model: None,
                    },
                })
            }),
            console: None,
            created_ms: 0,
            closed: false,
        }
    }

    /// An open agent's `--name` handle resolves to its session (even when
    /// short, uppercase, or renamed in its pane); a pane title alone never
    /// counts as a handle, duplicate names report every matching agent ID
    /// when ambiguous, and a name colliding with another session's ID prefix
    /// is refused rather than guessed.
    #[test]
    fn an_agents_name_handle_resolves_and_reports_ambiguity() {
        let first_agent_id = "33334444-0000-4000-8000-000000000004";
        let second_agent_id = "55556666-0000-4000-8000-000000000005";
        let first_session: TerminalId = ORIGINAL.parse().unwrap();
        let second_session: TerminalId = RELAUNCH.parse().unwrap();

        let mut first_member = member(ORIGINAL, ORIGINAL, Relation::Child, false);
        first_member.session.title = Some("Renamed pane title".into());
        first_member.session.delegation = Some(Delegation {
            agent: first_agent_id.parse().unwrap(),
            owner: Owner::User,
            run: None,
            run_state: None,
        });
        let mut second_member = member(RELAUNCH, RELAUNCH, Relation::Peer, false);
        second_member.session.title = Some("tests".into());
        second_member.session.delegation = Some(Delegation {
            agent: second_agent_id.parse().unwrap(),
            owner: Owner::Session(Lineage(OTHER.parse().unwrap())),
            run: None,
            run_state: None,
        });
        let listed = listing(vec![
            first_member,
            second_member,
            member(OTHER, OTHER, Relation::Peer, false),
        ]);

        // A pane title alone is not an agent name handle.
        let refused = resolve(
            &listed,
            &HashMap::new(),
            &HashSet::new(),
            &[],
            Some(&Origin::User),
            "tests",
        )
        .unwrap_err();
        assert!(
            refused.starts_with(&format!("{NO_SESSION} tests;")),
            "{refused}"
        );

        // Unique `--name` resolves (including trimmed/uppercase and < 4 chars).
        let writer = named_agent_record(
            first_agent_id,
            Some("writer2"),
            Origin::User,
            Some(first_session),
        );
        assert_eq!(
            resolve(
                &listed,
                &HashMap::new(),
                &HashSet::new(),
                std::slice::from_ref(&writer),
                Some(&Origin::User),
                " Writer2 ",
            )
            .unwrap()
            .session
            .id,
            first_session
        );
        let short = named_agent_record(
            first_agent_id,
            Some("qa"),
            Origin::User,
            Some(first_session),
        );
        assert_eq!(
            resolve(
                &listed,
                &HashMap::new(),
                &HashSet::new(),
                std::slice::from_ref(&short),
                Some(&Origin::User),
                "qa",
            )
            .unwrap()
            .session
            .id,
            first_session
        );

        // Two open agents with the same name: ambiguous for a caller that owns
        // neither, listing both agent IDs; disambiguated for an owner.
        let parent_a = Origin::Child {
            parent: Lineage(first_session),
        };
        let parent_b = Origin::Child {
            parent: Lineage(second_session),
        };
        let dup_a = named_agent_record(
            first_agent_id,
            Some("reviewer"),
            parent_a.clone(),
            Some(first_session),
        );
        let dup_b = named_agent_record(
            second_agent_id,
            Some("reviewer"),
            parent_b,
            Some(second_session),
        );
        let ambiguous = resolve(
            &listed,
            &HashMap::new(),
            &HashSet::new(),
            &[dup_a.clone(), dup_b.clone()],
            Some(&Origin::User),
            "reviewer",
        )
        .unwrap_err();
        assert!(ambiguous.contains("ambiguous"), "{ambiguous}");
        assert!(ambiguous.contains(first_agent_id), "{ambiguous}");
        assert!(ambiguous.contains(second_agent_id), "{ambiguous}");
        assert_eq!(
            resolve(
                &listed,
                &HashMap::new(),
                &HashSet::new(),
                &[dup_a, dup_b],
                Some(&parent_a),
                "reviewer",
            )
            .unwrap()
            .session
            .id,
            first_session
        );

        // Two open agents with the same name owned by the caller are also
        // ambiguous rather than resolved to whichever came first.
        let owned_dup_a = named_agent_record(
            first_agent_id,
            Some("reviewer"),
            parent_a.clone(),
            Some(first_session),
        );
        let owned_dup_b = named_agent_record(
            second_agent_id,
            Some("reviewer"),
            parent_a.clone(),
            Some(second_session),
        );
        let owned_ambiguous = resolve(
            &listed,
            &HashMap::new(),
            &HashSet::new(),
            &[owned_dup_a, owned_dup_b],
            Some(&parent_a),
            "reviewer",
        )
        .unwrap_err();
        assert!(owned_ambiguous.contains("ambiguous"), "{owned_ambiguous}");
        assert!(
            owned_ambiguous.contains(first_agent_id),
            "{owned_ambiguous}"
        );
        assert!(
            owned_ambiguous.contains(second_agent_id),
            "{owned_ambiguous}"
        );

        // An agent name matching another session's ID prefix is refused.
        let colliding = named_agent_record(
            first_agent_id,
            Some("33333333"),
            Origin::User,
            Some(first_session),
        );
        let conflict = resolve(
            &listed,
            &HashMap::new(),
            &HashSet::new(),
            &[colliding],
            Some(&Origin::User),
            "33333333",
        )
        .unwrap_err();
        assert!(
            conflict.contains("by name") && conflict.contains("by ID"),
            "{conflict}"
        );
        assert!(conflict.contains(first_agent_id), "{conflict}");
        assert!(conflict.contains(OTHER), "{conflict}");

        // Exact lowercase `parent` keeps its reserved meaning, while `PARENT`
        // resolves an open agent named `parent` consistently across lookup and
        // resolution.
        let named_parent = named_agent_record(
            first_agent_id,
            Some("parent"),
            Origin::User,
            Some(first_session),
        );
        assert_eq!(
            resolve(
                &listed,
                &HashMap::new(),
                &HashSet::new(),
                &[named_parent],
                Some(&Origin::User),
                "PARENT",
            )
            .unwrap()
            .session
            .id,
            first_session
        );
    }

    #[test]
    fn a_stopped_unshown_chat_agent_resolves_by_name_handle() {
        use crate::agent_execution::Destination;
        use crate::model::LaunchRecipe;

        let name = "host::agent_execution::transcript::tests::a_stopped_unshown_chat_agent_resolves_by_name_handle";
        if super::super::tests::isolated(name).is_some() {
            return;
        }
        let (host, mut request, path) = super::super::tests::fixture();
        request.name = Some("writer2".into());
        let Destination::New(spec) = &mut request.destination else {
            unreachable!();
        };
        spec.surface = crate::agent_execution::Surface::Chat;
        let id: TerminalId = ORIGINAL.parse().unwrap();
        let recipe = LaunchRecipe::shell(path.with_file_name("project")).unwrap();
        let launch = Launch {
            provider: Provider::Claude,
            recipe,
            session_id: Some(OTHER.into()),
            draft_model: None,
        };
        let session = HostedSession::Chat(chat::Session {
            id,
            proof: None,
            terminal: None,
            native_continuity: Default::default(),
            owned_codex_listener: None,
            launch: launch.clone(),
        });
        let agent_id = {
            let store = super::super::registry(&host).unwrap();
            let mut store = store.lock().unwrap();
            let agent_id = store
                .submit_agent(&Origin::User, &request, 1)
                .unwrap()
                .agent
                .id;
            store.bind_agent(agent_id, None, session).unwrap();
            agent_id
        };

        let mut listed = listing(Vec::new());
        let unregistered = Authority::session(uuid::Uuid::new_v4().to_string());
        assert!(
            add_saved_consoles(&host, &unregistered, &mut listed, "writer2")
                .unwrap()
                .is_empty()
        );
        assert!(listed.sessions.is_empty());

        let consoles =
            add_saved_consoles(&host, &Authority::default(), &mut listed, "writer2").unwrap();
        assert!(consoles.is_empty());
        assert_eq!(listed.sessions.len(), 1);
        assert_eq!(listed.saved.get(&id), Some(&launch));
        assert!(named_agents(&host, "parent").unwrap().is_empty());
        assert!(
            named_agents(&host, &agent_id.to_string())
                .unwrap()
                .is_empty()
        );
        let named = named_agents(&host, "writer2").unwrap();
        let found = resolve(
            &listed,
            &HashMap::new(),
            &consoles,
            &named,
            Some(&Origin::User),
            "writer2",
        )
        .unwrap();
        assert_eq!(found.session.id, id);
        assert_eq!(found.session.delegation.unwrap().agent, agent_id);
        assert!(found.exited);
    }

    #[test]
    fn a_saved_console_agent_prefix_can_collide_with_a_live_session_prefix() {
        let mut console = member(ORIGINAL, ORIGINAL, Relation::Child, true);
        console.session.surface = Surface::Terminal;
        console.session.delegation = Some(Delegation {
            agent: "33334444-0000-4000-8000-000000000004".parse().unwrap(),
            owner: Owner::User,
            run: None,
            run_state: None,
        });
        let console_id = console.session.id;
        let listed = listing(vec![console, member(OTHER, OTHER, Relation::Peer, false)]);
        let consoles = HashSet::from([console_id]);
        let conversations = HashMap::new();
        assert!(
            resolve(&listed, &conversations, &consoles, &[], None, "3333")
                .unwrap_err()
                .contains("2 sessions match")
        );
        assert_eq!(
            resolve(&listed, &conversations, &consoles, &[], None, "33334")
                .unwrap()
                .session
                .id,
            console_id
        );
        assert_eq!(
            resolve(&listed, &conversations, &consoles, &[], None, OTHER)
                .unwrap()
                .session
                .id
                .to_string(),
            OTHER
        );
    }

    #[test]
    fn a_listed_stopped_console_recovers_its_agent_alias_without_replacing_the_chat() {
        use crate::agent_execution::Destination;
        use crate::model::{LaunchRecipe, TerminalContinuity, TerminalExit, TerminalSession};

        let name = "host::agent_execution::transcript::tests::a_listed_stopped_console_recovers_its_agent_alias_without_replacing_the_chat";
        if super::super::tests::isolated(name).is_some() {
            return;
        }
        let (host, mut request, path) = super::super::tests::fixture();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!();
        };
        spec.surface = crate::agent_execution::Surface::Terminal;
        let id = ORIGINAL.parse().unwrap();
        let recipe = LaunchRecipe::shell(path.with_file_name("project")).unwrap();
        let launch = Launch {
            provider: Provider::Claude,
            recipe: recipe.clone(),
            session_id: Some(OTHER.into()),
            draft_model: None,
        };
        let session = HostedSession::Chat(chat::Session {
            id,
            proof: None,
            terminal: None,
            native_continuity: Default::default(),
            owned_codex_listener: None,
            launch: launch.clone(),
        });
        let agent = {
            let store = super::super::registry(&host).unwrap();
            let mut store = store.lock().unwrap();
            let agent = store
                .submit_agent(&Origin::User, &request, 1)
                .unwrap()
                .agent
                .id;
            store.bind_agent(agent, None, session.clone()).unwrap();
            store
                .bind_agent_console(
                    agent,
                    &session,
                    TerminalSession {
                        id,
                        launch: LaunchRecipe {
                            program: "cagents".into(),
                            arguments: vec!["agent".into(), "console".into(), agent.to_string()],
                            ..recipe
                        },
                        owned_codex_listener: None,
                        recovery_origin: None,
                        predecessor: None,
                        transcript_path: None,
                        resume_hint: None,
                        continuity: TerminalContinuity::Exited {
                            last_exit: TerminalExit {
                                code: Some(0),
                                signal: None,
                                occurred_at_unix_ms: 1,
                            },
                        },
                    },
                )
                .unwrap();
            agent
        };

        let mut stopped = member(ORIGINAL, ORIGINAL, Relation::Peer, true);
        stopped.session.title = Some("Saved pane title".into());
        // Simulate the bounded directory retaining the pane but omitting
        // its older agent. Keep a distinct launch to detect replacement.
        let mut pane_launch = launch;
        pane_launch.session_id = Some(RELAUNCH.into());
        let handle = agent.to_string();
        let prefix = &handle[..4];
        let other_id = format!("{prefix}0000-0000-4000-8000-000000000004");
        let mut listed = listing(vec![
            stopped.clone(),
            member(&other_id, &other_id, Relation::Peer, false),
        ]);
        listed.saved.insert(id, pane_launch.clone());

        let unregistered = Authority::session(uuid::Uuid::new_v4().to_string());
        assert!(
            add_saved_consoles(&host, &unregistered, &mut listed, &handle)
                .unwrap()
                .is_empty()
        );
        assert_eq!(listed.sessions[0], stopped);

        let consoles =
            add_saved_consoles(&host, &Authority::default(), &mut listed, prefix).unwrap();
        assert_eq!(consoles, HashSet::from([id]));
        assert_eq!(listed.sessions.len(), 2);
        assert_eq!(listed.saved.get(&id), Some(&pane_launch));
        let conversations = HashMap::new();
        assert!(
            resolve(&listed, &conversations, &consoles, &[], None, prefix)
                .unwrap_err()
                .contains("2 sessions match")
        );
        let mut found = resolve(&listed, &conversations, &consoles, &[], None, &handle).unwrap();
        assert_eq!(found.session.delegation.take().unwrap().agent, agent);
        assert_eq!(found, stopped);
    }

    #[test]
    fn codex_running_command_remains_after_an_earlier_command_completes() {
        let home = tempfile::tempdir().unwrap();
        let id = "01a1b0ba-e200-7000-8000-000000000002";
        let day = home.path().join("codex/sessions/2026/11/06");
        std::fs::create_dir_all(&day).unwrap();
        let records = [
            serde_json::json!({"type":"event_msg","payload":{"type":"task_started"}}),
            serde_json::json!({"type":"response_item","payload":{"type":"function_call","call_id":"call-first","name":"exec_command","arguments":"{\"cmd\":\"git status --short\"}"}}),
            serde_json::json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"call-first","command":"git status --short","status":"completed","exit_code":0,"aggregated_output":""}}}),
            serde_json::json!({"type":"response_item","payload":{"type":"function_call","call_id":"call-second","name":"exec_command","arguments":"{\"cmd\":\"./migrate-production\"}"}}),
        ];
        std::fs::write(
            day.join(format!("rollout-2026-11-06T12-00-00-{id}.jsonl")),
            records
                .iter()
                .map(serde_json::Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let source = Source {
            launch: Launch {
                provider: Provider::Codex,
                session_id: Some(id.into()),
                recipe: crate::model::LaunchRecipe {
                    program: "codex".into(),
                    arguments: Vec::new(),
                    working_directory: home.path().into(),
                    environment: [
                        ("HOME".to_owned(), home.path().display().to_string()),
                        ("CODEX_HOME".to_owned(), "codex".to_owned()),
                    ]
                    .into(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
            agent_seen: None,
        };
        let rollouts = Rollouts::default();
        for tools in [true, false] {
            let (_, mut history) = open_codex(&source, &rollouts);
            let (items, earlier) = history.newest().unwrap();
            assert!(!earlier);
            let query = Query {
                session: id.into(),
                before: None,
                limit: 10,
                tools,
                full: false,
            };
            let mut builder = Builder::new(&query);
            for item in items.iter().rev() {
                assert!(builder.push(item));
            }
            let (entries, earlier) = builder.finish(true).unwrap();
            assert_eq!(earlier, None);
            if tools {
                assert!(
                    entries.iter().any(|entry| matches!(
                        &entry.content,
                        Content::Tool(tool) if tool.summary.contains("./migrate-production")
                    )),
                    "active command is missing: {entries:#?}"
                );
                assert_eq!(entries.len(), 2, "the completed call is listed only once");
            } else {
                assert!(
                    matches!(
                        entries.as_slice(),
                        [entry] if matches!(
                            &entry.content,
                            Content::Tools(run) if run.calls.iter().map(|call| call.count).sum::<u32>() == 2
                        )
                    ),
                    "both calls must count in the compact transcript: {entries:#?}"
                );
            }
        }
    }

    #[test]
    fn codex_history_is_read_from_the_sessions_own_rollout() {
        let home = tempfile::tempdir().unwrap();
        let id = "01a1b0ba-e200-7000-8000-000000000002";
        let day = home.path().join("codex/sessions/2026/11/06");
        std::fs::create_dir_all(&day).unwrap();
        let records = [
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Ship it"}]}}"#,
            r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"c1","command":"git push","status":"completed","exit_code":0,"aggregated_output":""}}}"#,
            r#"{"type":"response_item","payload":{"type":"message","id":"m1","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Pushed."}]}}"#,
        ];
        std::fs::write(
            day.join(format!("rollout-2026-11-06T12-00-00-{id}.jsonl")),
            records.join("\n"),
        )
        .unwrap();
        let source = Source {
            launch: Launch {
                provider: Provider::Codex,
                session_id: Some(id.into()),
                recipe: crate::model::LaunchRecipe {
                    program: "codex".into(),
                    arguments: Vec::new(),
                    working_directory: home.path().into(),
                    environment: [
                        ("HOME".to_owned(), home.path().display().to_string()),
                        ("CODEX_HOME".to_owned(), "codex".to_owned()),
                    ]
                    .into(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
            agent_seen: None,
        };
        let rollouts = Rollouts::default();
        let (modified, mut history) = open_codex(&source, &rollouts);
        assert!(modified.is_some());
        assert_eq!(modified, source.modified());
        let (items, earlier) = history.newest().unwrap();
        assert!(!earlier);
        let query = Query {
            session: id.into(),
            before: None,
            limit: 10,
            tools: false,
            full: false,
        };
        let mut builder = Builder::new(&query);
        for item in items.iter().rev() {
            assert!(builder.push(item));
        }
        let (entries, earlier) = builder.finish(true).unwrap();
        assert_eq!(earlier, None);
        assert!(matches!(&entries[0].content, Content::User(text) if text.text == "Ship it"));
        assert!(matches!(&entries[1].content, Content::Tools(run) if run.calls[0].name == "Run"));
        assert!(
            matches!(&entries[2].content, Content::Assistant { text, .. } if text.text == "Pushed.")
        );

        let mut moved = source;
        moved.launch.session_id = Some("01a1b0ba-e200-7000-8000-000000000009".into());
        assert!(moved.path().unwrap_err().contains("missing"));
    }

    #[test]
    fn codex_snapshot_reuses_unchanged_bytes_and_follows_file_changes() {
        use std::{fs, io::Write as _};

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("rollout.jsonl");
        let record = |text| {
            format!(
                "{}\n",
                serde_json::json!({"type":"response_item","payload":{
                    "type":"message","role":"assistant",
                    "content":[{"type":"output_text","text":text}]
                }})
            )
        };
        let rollouts = Rollouts::default();
        let read = || {
            rollouts
                .open(Rollout::open(&path).unwrap(), false)
                .unwrap()
                .newest()
                .unwrap()
                .0
        };
        fs::write(&path, record("first")).unwrap();
        let first = read();
        assert!(Arc::ptr_eq(&first, &read()));
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(record("added").as_bytes())
            .unwrap();
        let appended = read();
        assert_eq!(appended.len(), 2);
        assert_eq!(appended[0], first[0]);
        assert!(Arc::ptr_eq(&appended, &read()));

        // The old descriptor has a longer opening length than it can read.
        // A short read cannot populate the old revision's cache entry.
        let opened = Rollout::open(&path).unwrap();
        fs::write(&path, record("short")).unwrap();
        assert!(opened.read().1.is_none());
        let truncated = read();
        assert_eq!(truncated.len(), 1);
        assert_ne!(truncated[0], first[0]);

        let replacement = root.path().join("replacement");
        fs::write(&replacement, record("other")).unwrap();
        fs::File::open(&replacement)
            .unwrap()
            .set_modified(fs::metadata(&path).unwrap().modified().unwrap())
            .unwrap();
        fs::rename(replacement, &path).unwrap();
        let replaced = read();
        assert_ne!(replaced[0], truncated[0]);
        assert!(Arc::ptr_eq(&replaced, &read()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "opt-in transcript measurement"]
    fn measure_rollout_page() {
        use crate::digest::sha256_hex;
        use std::{fs, io::Write as _, path::Path, time::Instant};

        fn metric(path: &str, key: &str) -> u64 {
            fs::read_to_string(path)
                .unwrap()
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap()
        }

        let root = std::env::var("CAGENTS_TRANSCRIPT_FIXTURE").unwrap();
        let root = Path::new(&root);
        let dir = tempfile::tempdir().unwrap();
        let (source, path) = codex_source(dir.path());
        fs::copy(root.join("rollout.jsonl"), &path).unwrap();
        crate::instance::install_tracing("transcript benchmark", "off");
        let scenario = std::env::var("CAGENTS_TRANSCRIPT_SCENARIO").unwrap();
        let mut query = query(None);
        query.limit = 20;
        let rollouts = Rollouts::default();
        let read = |query: &Query| source.page(&rollouts, query, |_| None).unwrap().1;
        match scenario.as_str() {
            "append" => {
                read(&query);
                fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .unwrap()
                    .write_all(&fs::read(root.join("append.jsonl")).unwrap())
                    .unwrap();
            }
            "deep" | "warm-deep" => {
                query.before = Some(crate::agent_execution::transcript::cursor("reply-60"));
                if scenario == "warm-deep" {
                    read(&query);
                }
            }
            "near-tail" => {
                query.before = Some(crate::agent_execution::transcript::cursor("reply-890"));
            }
            "latest" => {}
            _ => panic!("unknown transcript benchmark scenario"),
        }
        if crate::diagnostics::local_debug() {
            eprintln!("measuring {scenario}");
        }
        let io_before = metric("/proc/self/io", "rchar:");
        let start = Instant::now();
        let result = read(&query);
        let took = start.elapsed();
        let read_bytes = metric("/proc/self/io", "rchar:") - io_before;
        let rss_kib = metric("/proc/self/status", "VmHWM:");
        let page_hash = sha256_hex(serde_json::to_vec(&result).unwrap());
        println!(
            "{scenario}: {took:?}, rchar delta {read_bytes}, peak RSS {rss_kib} KiB, page SHA-256 {page_hash}"
        );
    }

    /// A Claude conversation of `bytes`, whose messages begin with their
    /// number, come a minute apart and take turns between the person and the
    /// agent.
    fn long_claude(root: &std::path::Path, bytes: u64) -> Source {
        use std::io::Write as _;

        let cwd = root.canonicalize().unwrap();
        let (mut source, _) = codex_source(&cwd);
        source.launch.provider = Provider::Claude;
        let id = source.launch.session_id.clone().unwrap();
        source.launch.recipe.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            cwd.join("claude").display().to_string(),
        );
        let project = cwd
            .to_str()
            .unwrap()
            .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
        let directory = cwd.join("claude/projects").join(project);
        std::fs::create_dir_all(&directory).unwrap();
        let mut file = std::io::BufWriter::new(
            std::fs::File::create(directory.join(format!("{id}.jsonl"))).unwrap(),
        );
        let (mut written, mut parent, mut count) = (0, None::<String>, 0_u64);
        while written < bytes {
            let uuid = uuid::Uuid::from_u128(u128::from(count) + 1).to_string();
            let text = format!("{count} {}", "word ".repeat(800));
            let message = if count.is_multiple_of(2) {
                serde_json::json!({"role":"user","content":text})
            } else {
                serde_json::json!({"role":"assistant","id":format!("m{count}"),
                    "content":[{"type":"text","text":text}]})
            };
            let at = jiff::Timestamp::from_second(count as i64 * 60).unwrap();
            let record = serde_json::json!({"type":message["role"],"uuid":uuid,
                "parentUuid":parent,"sessionId":id,"timestamp":at.to_string(),
                "message":message});
            let line = format!("{record}\n");
            file.write_all(line.as_bytes()).unwrap();
            written += line.len() as u64;
            parent = Some(uuid);
            count += 1;
        }
        file.into_inner().unwrap().sync_all().unwrap();
        source
    }

    /// Longer than the ends of it that are tried first, it is still searched
    /// to its start.
    #[test]
    fn a_long_claude_conversation_is_searched_to_its_start() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let source = long_claude(root.path(), 18 * 1024 * 1024);
        let rollouts = Rollouts::default();
        let mut wanted = Wanted {
            find: Some(search::Pattern {
                text: "^[01] word".into(),
                regex: true,
            }),
            limit: 20,
            bytes: crate::agent_execution::transcript::MAX_PAGE_BYTES,
            ..Wanted::default()
        };
        let find = |wanted: &Wanted| {
            let pattern = wanted.find.as_ref().map(|find| compiled(find).unwrap());
            let found = source.find(&rollouts, wanted, pattern.as_ref(), |_| None);
            found.unwrap().1
        };
        let texts = |found: &Outcome| -> Vec<String> {
            let texts = found.entries.iter().map(|entry| match &entry.content {
                Content::User(text) | Content::Assistant { text, .. } => &text.text,
                other => panic!("a message, not {other:?}"),
            });
            texts
                .map(|text| text.split(' ').next().unwrap().to_owned())
                .collect()
        };
        let found = find(&wanted);
        assert_eq!(texts(&found), ["0", "1"]);
        assert_eq!(found.earlier, None);
        wanted.find = None;
        wanted.first = true;
        wanted.limit = 3;
        let found = find(&wanted);
        assert_eq!(texts(&found), ["0", "1", "2"]);
        let next_cursor = found.later.expect("newer messages remain");
        assert_ne!(next_cursor, found.entries[2].id);
        wanted.since = Some(search::Bound::Entry(next_cursor));
        let next = find(&wanted);
        assert_eq!(texts(&next), ["3", "4", "5"]);
    }

    /// Parts of a long Claude conversation: how long each takes, and how much
    /// it returns.
    #[test]
    #[ignore = "opt-in transcript measurement"]
    fn measure_finding() {
        let megabytes = std::env::var("CAGENTS_TRANSCRIPT_MEGABYTES").unwrap();
        let bytes = megabytes.parse::<u64>().unwrap() * 1024 * 1024;
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let source = long_claude(root.path(), bytes);
        let measure = |name: &str, wanted: Wanted| {
            let pattern = wanted.find.as_ref().map(|find| compiled(find).unwrap());
            let start = std::time::Instant::now();
            let found = source.find(&Rollouts::default(), &wanted, pattern.as_ref(), |_| None);
            let took = start.elapsed();
            let found = found.unwrap().1;
            println!(
                "{name}: {took:?}, {} entries, {} bytes, out of time {}, more {}",
                found.entries.len(),
                serde_json::to_vec(&found.entries).unwrap().len(),
                found.out_of_time,
                found.earlier.is_some() || found.later.is_some(),
            );
            found
        };
        let part = |limit| Wanted {
            limit,
            bytes: search::WINDOW_BYTES,
            ..Wanted::default()
        };
        let matching = |text: &str| Wanted {
            find: Some(search::Pattern {
                text: text.into(),
                regex: false,
            }),
            ..part(search::DEFAULT_MATCHES)
        };
        let newest = measure("the last message", part(1)).entries[0].at.unwrap();
        measure(
            "the person's last message",
            Wanted {
                from: Some(search::Sender::Person),
                ..part(1)
            },
        );
        measure(
            "the last 30 minutes",
            Wanted {
                since: Some(search::Bound::At(newest - 30 * 60 * 1000)),
                ..part(MAX_LIMIT)
            },
        );
        measure("the newest matches", matching("99 word"));
        measure("text that is nowhere", matching("nowhere"));
        measure(
            "its first messages",
            Wanted {
                first: true,
                ..part(3)
            },
        );
    }

    /// The newest page of a long Claude conversation, read from its end, then
    /// as a window opens it, which also looks for its title in the whole file,
    /// and then from an index of the whole file.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "opt-in transcript measurement"]
    fn measure_claude_page() {
        use std::time::Instant;

        let megabytes = std::env::var("CAGENTS_TRANSCRIPT_MEGABYTES").unwrap();
        let bytes = megabytes.parse::<u64>().unwrap() * 1024 * 1024;
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let source = long_claude(root.path(), bytes);
        let mut query = query(None);
        query.limit = 20;
        let measure = |name: &str, read: &dyn Fn() -> Entries| {
            let start = Instant::now();
            let entries = read();
            let took = start.elapsed();
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let peak = status.lines().find(|line| line.starts_with("VmHWM:"));
            println!("{name}, {megabytes} MiB: {took:?}, {}", peak.unwrap());
            serde_json::to_vec(&entries).unwrap()
        };
        let end = measure("from the end", &|| {
            source
                .page(&Rollouts::default(), &query, |_| None)
                .unwrap()
                .1
        });
        // A shorter one is read whole either way.
        if let Some(ending) = chat::protocol::claude_history_endings(bytes).next() {
            let titled = measure("from the end, and its title", &|| {
                let history =
                    chat::protocol::create_claude_history_page(&source.launch, ending).unwrap();
                page(&mut SavedPages::new(history).unwrap(), &query, |_| None).unwrap()
            });
            assert_eq!(end, titled);
        }
        let whole = measure("whole file", &|| {
            let history = chat::protocol::create_history(&source.launch).unwrap();
            page(&mut SavedPages::new(history).unwrap(), &query, |_| None).unwrap()
        });
        assert_eq!(end, whole);
    }

    #[test]
    fn transcript_source_does_not_block_on_host_mutex() {
        let host = crate::host::service::test_host();
        let chat_id = TerminalId::new();
        let session = crate::chat::Session {
            id: chat_id,
            launch: Launch {
                provider: crate::agent::Provider::Claude,
                recipe: crate::model::LaunchRecipe::shell("/tmp".into()).unwrap(),
                session_id: Some("session-lock-free".into()),
                draft_model: None,
            },
            proof: Some(host.proof().clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: crate::chat::NativeContinuity::ReconnectOnly,
        };
        let handle = crate::chat::runtime::Handle::fixture_waiting_remote();
        let execution_instance = uuid::Uuid::new_v4();
        let stream = crate::host::chat::presentation::ChatStream::shared(
            handle.clone(),
            execution_instance,
            &session,
            Default::default(),
            Default::default(),
        );
        let session_for_worker = session.clone();
        host.lock().unwrap().chats.insert(
            chat_id,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream,
            },
        );

        let _guard = host.lock().unwrap();
        let worker_host = std::sync::Arc::clone(&host);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let resolved = source(&worker_host, chat_id, false, None);
            let conversations = worker_host
                .chat_presentation()
                .conversation_ids(&std::collections::HashSet::new());
            let live_source = worker_host
                .chat_presentation()
                .has_live_chat_source(&session_for_worker);
            let ceiling_handle = worker_host
                .chat_presentation()
                .chat_handle_for_source(&session_for_worker)
                .is_some();
            let mut listing = directory::Listing {
                caller: None,
                sessions: Vec::new(),
                served: directory::Wanted::Channel(None),
                saved: HashMap::new(),
                placement: std::collections::BTreeMap::new(),
            };
            let exited = add_exited_terminals(&worker_host, &mut listing);
            let non_completed = worker_host
                .chat_presentation()
                .non_completed_chat(chat_id)
                .is_some();
            let owned_handle = worker_host
                .chat_presentation()
                .non_completed_handle_for_process(&session_for_worker)
                .is_some();
            let completed_instance = worker_host
                .chat_presentation()
                .completed_execution_instance_for_process(&session_for_worker)
                .is_none();
            let session_present = worker_host.chat_presentation().session(chat_id).is_some();
            let not_close_only = !worker_host.chat_presentation().is_close_only(chat_id);
            let other_provider = !worker_host
                .chat_presentation()
                .hosts_other_live_native_provider(
                    chat_id,
                    &crate::daemon::holder_registry::Process { pid: 1, start: 1 },
                );
            let agent_id = crate::model::AgentId::new();
            let startup_ctx =
                std::sync::Arc::new(crate::chat::protocol::ExecutionContext::new(None));
            worker_host.execution_startups().insert(
                agent_id,
                (
                    crate::agent_execution::HostedSession::Chat(session_for_worker.clone()),
                    startup_ctx,
                ),
            );
            let startup_roundtrip = worker_host.execution_startups().contains_key(&agent_id)
                && worker_host.execution_startups().get(&agent_id).is_some()
                && worker_host.execution_startups().remove(&agent_id).is_some()
                && !worker_host.execution_startups().contains_key(&agent_id);
            let snapshot_verified = worker_host
                .chat_presentation()
                .non_completed_handle_for_process(&session_for_worker)
                .is_some_and(|handle| {
                    worker_host
                        .chat_presentation()
                        .verify_snapshot_attachment(&session_for_worker, &handle, uuid::Uuid::nil())
                        .is_err()
                });
            let worker_handle_absent = worker_host
                .presentation()
                .live_worker_handle(chat_id)
                .is_none();
            let bindings_empty = worker_host.chat_bindings().is_empty()
                && worker_host
                    .chat_bindings()
                    .take_matching(chat_id, "missing")
                    .is_none();
            let _ = done_tx.send((
                resolved,
                conversations,
                live_source,
                ceiling_handle,
                exited,
                non_completed
                    && owned_handle
                    && completed_instance
                    && session_present
                    && not_close_only
                    && other_provider
                    && startup_roundtrip
                    && snapshot_verified
                    && worker_handle_absent
                    && bindings_empty,
            ));
        });
        let (resolved, conversations, live_source, ceiling_handle, exited, chat_reads_ok) = done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("transcript and authority helpers must not block on HostMutex");
        let resolved = resolved.expect("hosted chat source");
        assert_eq!(
            resolved.launch.session_id.as_deref(),
            Some("session-lock-free")
        );
        assert_eq!(
            conversations,
            vec![(chat_id, "session-lock-free".to_owned())]
        );
        assert!(live_source);
        assert!(ceiling_handle);
        assert!(chat_reads_ok);
        exited.expect("add_exited_terminals must succeed without HostMutex");
        worker.join().unwrap();
    }

    /// Seeking `--before <B> --until <U>` across multiple Codex rollout batches
    /// rebuilds `CursorHints` when the sought cursor switches from `<B>` to `<U>`.
    #[test]
    fn codex_find_rebuilds_cursor_hints_for_before_and_older_until() {
        let root = tempfile::tempdir().unwrap();
        let (source, path) = codex_source(root.path());
        let pad = "x".repeat(4096);
        let mut saved = String::new();
        // 200 turns * ~4 KiB > 800 KiB spans at least four 256 KiB Codex batches.
        for i in 0..200 {
            saved.push_str(TURN);
            saved.push_str(&saved_message(
                &format!("msg-{i:03}"),
                &format!("body-{i:03} {pad}"),
            ));
        }
        std::fs::write(&path, saved).unwrap();
        let rollouts = Rollouts::default();
        let wanted = Wanted {
            before: Some("msg-100".into()),
            until: Some(search::Bound::Entry("msg-020".into())),
            limit: 2,
            bytes: search::WINDOW_BYTES,
            ..Wanted::default()
        };
        let (_, outcome) = source
            .find(&rollouts, &wanted, None, |_| None)
            .expect("multi-batch --before + older --until must locate until");
        let ids: Vec<_> = outcome.entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["msg-019", "msg-020"]);
    }
}
