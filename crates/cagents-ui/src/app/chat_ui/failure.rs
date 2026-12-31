//! Presentation-only incidents. Sources remain in the original snapshot/history.
use super::*;
use cagents::digest::sha256_hex;
use cagents_ui_composer::history::message_key;
use chat::failure::{DeliveryOutcome, Failure, FailureKind};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Source {
    Item(String),
    ChildDetail(String),
    ChildItem(String, String),
    Note(usize),
    Local(Arc<str>),
    Snapshot,
}

/// Child originals are read only through their published owned-source proof.
/// Resident details remain an explicitly bounded diagnostic preview.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct CopyPlan {
    parts: Vec<(Source, Option<chat::TextCopySource>, String)>,
}

fn child_source<'a>(snapshot: &'a Snapshot, source: &Source) -> Option<&'a str> {
    match source {
        Source::ChildItem(child, id) => snapshot
            .subagents
            .iter()
            .find(|agent| &agent.id == child)?
            .items
            .iter()
            .find(|item| &item.id == id)
            .and_then(|item| match &item.content {
                ItemContent::Text { text, .. } => Some(text.as_str()),
                ItemContent::Delivery { body, .. } => Some(body.as_str()),
                ItemContent::Tool { output, .. } => Some(output.as_str()),
                _ => None,
            }),
        Source::ChildDetail(child) => snapshot
            .subagents
            .iter()
            .find(|agent| &agent.id == child)
            .map(|agent| agent.detail.as_str()),
        _ => None,
    }
}

fn child_copy_source(snapshot: &Snapshot, child: &str, id: &str) -> Option<chat::TextCopySource> {
    let index = snapshot
        .subagents
        .iter()
        .find(|agent| agent.id == child)?
        .items
        .iter()
        .position(|item| item.id == id)?;
    snapshot
        .text_copy_sources
        .children
        .get(child)?
        .get(index)?
        .clone()
        .filter(|source| source.scope == (chat::TextCopyScope::Subagent { id: child.into() }))
}

impl CopyPlan {
    /// Whether any part is read from a retained original rather than its
    /// resident text.
    #[cfg(test)]
    pub(super) fn reads_original(&self) -> bool {
        self.parts.iter().any(|(_, source, _)| source.is_some())
    }

    pub(super) fn is_current(&self, snapshot: &Snapshot) -> bool {
        self.parts
            .iter()
            .all(|(identity, source, text)| match (identity, source) {
                (Source::ChildItem(child, item), Some(source)) => {
                    child_copy_source(snapshot, child, item).as_ref() == Some(source)
                        && child_source(snapshot, identity) == Some(text.as_str())
                }
                (_, None) => child_source(snapshot, identity) == Some(text.as_str()),
                _ => false,
            })
    }

    pub(super) fn is_current_or_withdrawn(&self, snapshot: &Snapshot) -> bool {
        self.parts.iter().all(|(identity, source, preview)| {
            if child_source(snapshot, identity) != Some(preview.as_str()) {
                return false;
            }
            match (identity, source) {
                (Source::ChildItem(child, item), Some(captured)) => {
                    child_copy_source(snapshot, child, item)
                        .as_ref()
                        .is_none_or(|current| current == captured)
                }
                (_, None) => true,
                _ => false,
            }
        })
    }

    pub(super) fn read(
        &self,
        handle: &ClientHandle,
        current: impl Fn() -> bool,
    ) -> Result<String, String> {
        self.read_with(current, |source| handle.copy_text(source.clone()))
    }

    fn read_with(
        &self,
        current: impl Fn() -> bool,
        mut read: impl FnMut(&chat::TextCopySource) -> Result<String, String>,
    ) -> Result<String, String> {
        let mut originals = Vec::new();
        let mut bytes = 0usize;
        let started = Instant::now();
        for (_, source, literal) in &self.parts {
            // Do not keep admitting independent reads after the user has
            // copied something else, or accumulate per-source timeouts forever.
            // An in-flight read retains the client's existing bounded timeout.
            if !current() || started.elapsed() >= Duration::from_secs(30) {
                return Err("Diagnostic copy was superseded or exceeded its read window".into());
            }
            let text = match source {
                Some(source) => read(source)?,
                None => literal.clone(),
            };
            if !current() {
                return Err("Diagnostic copy was superseded".into());
            }
            if !originals.contains(&text) {
                bytes = bytes.saturating_add(text.len()).saturating_add(7);
                if bytes > chat::TEXT_COPY_LIMIT_BYTES {
                    return Err("Diagnostic originals exceed the clipboard limit".into());
                }
                originals.push(text);
            }
        }
        Ok(originals.join("\n\n---\n\n"))
    }
}

#[cfg(test)]
mod retained_original_tests {
    use super::*;

    #[test]
    fn worker_assembles_distinct_originals_and_stops_after_superseding_copy() {
        let first = format!(
            "first request-id\r\n{}\nTAIL λ",
            "猫 original A\n".repeat(20_000)
        );
        let second = "second request-id\nDistinct original B\n".to_owned();
        let cache = uuid::Uuid::new_v4();
        let plan = CopyPlan {
            parts: (1..=3)
                .map(|token| {
                    (
                        Source::ChildItem("child".into(), token.to_string()),
                        Some(chat::TextCopySource {
                            cache,
                            scope: chat::TextCopyScope::Subagent { id: "child".into() },
                            token,
                            revision: 1,
                            bytes: if token == 2 {
                                second.len()
                            } else {
                                first.len()
                            } as u64,
                        }),
                        "bounded preview".into(),
                    )
                })
                .collect(),
        };
        let mut reads = Vec::new();
        let actual = plan
            .read_with(
                || true,
                |source| {
                    reads.push(source.token);
                    Ok(if source.token == 2 {
                        second.clone()
                    } else {
                        first.clone()
                    })
                },
            )
            .unwrap();
        assert_eq!(reads, vec![1, 2, 3]);
        assert_eq!(actual, format!("{first}\n\n---\n\n{second}"));
        let current = std::cell::Cell::new(true);
        let mut reads = 0;
        let result = plan.read_with(
            || current.get(),
            |_| {
                reads += 1;
                current.set(false);
                Ok(first.clone())
            },
        );
        assert!(result.is_err());
        assert_eq!(
            reads, 1,
            "a superseded worker cannot keep reading every source"
        );
    }
}

/// A notice kept in the transcript after its live source has gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Note {
    /// The prompt message it concerns: its identity for deduplication,
    /// incident scope and sign-in recovery.
    pub message: Option<String>,
    /// The item whose group it is drawn after: the transcript's last when
    /// it was recorded on the latest page. That can lie past the message's
    /// own exchange, such as after work a delivery started. An item outlasts
    /// a group key, which paging can change.
    pub after: Option<String>,
    pub text: String,
}

pub(super) struct Incident {
    pub key: String,
    pub summary: String,
    pub guidance: &'static str,
    pub kind: Option<FailureKind>,
    /// The provider's own reason, shown beside the summary (see
    /// [`chat::failure::Failure::reason`]).
    pub reason: Option<String>,
    /// Whether the summary and guidance are the whole original, as with a
    /// [`DeliveryOutcome`], so technical details would only repeat them.
    pub explained: bool,
    sources: Vec<Source>,
    reset_sources: std::collections::BTreeSet<u64>,
    /// The chronological first transcript source owns the visible notice.
    pub first_item: Option<String>,
    /// The key of the exchange the notice is drawn in.
    pub anchor: Option<String>,
    /// The transcript item, by index, the notice happened at or after,
    /// within [`Self::anchor`]'s exchange: the notice is drawn after the row
    /// that item is drawn in, in order with the rest of the exchange.
    /// `None` draws it after the whole exchange.
    pub at: Option<usize>,
    pub child_scope: Option<String>,
    live_limit_children: std::collections::BTreeSet<String>,
    /// Whether the pane's own card above the composer speaks for it and
    /// discloses its details, so the transcript leaves it out.
    pub active_recovery: bool,
    /// How many prompts in a row failed this way (see [`Exchanges`]).
    pub attempts: usize,
}

impl Incident {
    /// Whether the failure still holds: the conversation reports it now,
    /// rather than only its transcript recording that it happened.
    pub(super) fn current(&self) -> bool {
        self.sources
            .iter()
            .any(|source| matches!(source, Source::Snapshot | Source::Local(_)))
    }

    /// Whether it is a usage limit.
    pub(super) fn limits(&self) -> bool {
        self.kind == Some(FailureKind::AccountLimit)
    }

    /// Whether the provider reports it as the conversation's state.
    pub(super) fn reported_by_provider(&self) -> bool {
        self.sources.contains(&Source::Snapshot)
    }

    /// Whether the transcript's item `id` reports it.
    pub(super) fn reported_in(&self, id: &str) -> bool {
        self.sources
            .iter()
            .any(|source| matches!(source, Source::Item(item) if item == id))
    }

    /// This failure as of its latest attempt, each of which is a reason to
    /// read the account again.
    fn occurrence(&self) -> (String, Option<String>) {
        (format!("{}\0{}", self.key, self.attempts), None)
    }

    /// What it is called beside its controls: a usage limit without the
    /// provider's words for its reset, which outlast the reset itself.
    fn name(&self) -> &str {
        if self.limits() {
            limit_wait::limit_name(&self.summary)
        } else {
            &self.summary
        }
    }

    /// What happened, and that it has happened to each message sent since.
    pub(super) fn headline(&self) -> String {
        if self.attempts > 1 {
            format!("{} · {} attempts", self.summary, self.attempts)
        } else {
            self.summary.clone()
        }
    }
}

/// What each prompt the reader typed came to, in order.
///
/// Sending a message again after it failed is one attempt more at the same
/// thing. Attempts that failed the same way with nothing done in between
/// share the first one's scope, so they read as one failure that still holds
/// rather than as a copy for each. Any work, or a different failure, starts
/// afresh. So does each refusal for a usage limit: whether a reset lifted one
/// is told from the refusals that came after it.
#[derive(Default)]
struct Exchanges {
    list: Vec<Exchange>,
    /// Where a scope is in `list`.
    places: HashMap<String, usize>,
}

struct Exchange {
    /// The scope of its own prompt.
    scope: String,
    /// The place of the attempt whose scope its failures are kept under.
    first: usize,
    failures: std::collections::BTreeSet<String>,
    /// What reported them.
    sources: Vec<Source>,
    /// Whether it can't be one attempt more at the same thing: the agent did
    /// something for it, or it met a usage limit.
    apart: bool,
}

impl Exchange {
    fn fail(&mut self, meta: Metadata) {
        self.apart |= meta.kind == Some(FailureKind::AccountLimit);
        self.failures.insert(meta.identity);
    }
}

impl Exchanges {
    fn collect(runtime: &Runtime, contexts: &HashMap<&str, String>, leading: Option<&str>) -> Self {
        let provider = runtime.session.launch.provider;
        let mut exchanges = Self::default();
        let mut failed = 0;
        for item in &runtime.snapshot.items {
            let Some(scope) = contexts.get(item.id.as_str()) else {
                continue;
            };
            let place = match exchanges.places.get(scope) {
                Some(place) => *place,
                None => {
                    exchanges.places.insert(scope.clone(), exchanges.list.len());
                    exchanges.list.push(Exchange {
                        scope: scope.clone(),
                        first: exchanges.list.len(),
                        failures: Default::default(),
                        sources: Vec::new(),
                        apart: false,
                    });
                    exchanges.list.len() - 1
                }
            };
            let exchange = &mut exchanges.list[place];
            if chat::failure::provider_error_text(provider, item).is_some() {
                let source = Source::Item(item.id.clone());
                if let Some(meta) = State::metadata_for_item(runtime, item, &source, scope) {
                    failed += usize::from(exchange.failures.is_empty());
                    exchange.fail(meta);
                    exchange.sources.push(source);
                }
            } else if (item.role != chat::Role::User
                || matches!(item.content, ItemContent::Delivery { .. }))
                && turn::renders(&item.content)
            {
                exchange.apart = true;
            }
        }
        let mut report = |scope: Option<&str>, text: &str, source: Option<Source>| {
            let place = match scope {
                Some(scope) => exchanges.places.get(scope).copied(),
                None => exchanges.list.len().checked_sub(1),
            };
            if let Some(exchange) = place.map(|place| &mut exchanges.list[place])
                && !runtime.expected_remote_close_error(text)
                && let Some(meta) = State::metadata(provider, text, false, "")
            {
                failed += usize::from(exchange.failures.is_empty());
                exchange.fail(meta);
                exchange.sources.extend(source);
            }
        };
        for (index, note) in runtime.failures.iter().enumerate() {
            if let Some(scope) = note_scope(provider, note, contexts, leading) {
                report(Some(&scope), &note.text, Some(Source::Note(index)));
            }
        }
        if !runtime.snapshot.has_later {
            for error in [runtime.snapshot.error.as_deref(), runtime.own_error()]
                .into_iter()
                .flatten()
            {
                report(None, error, None);
            }
        }
        if failed > 1 {
            for place in 1..exchanges.list.len() {
                let [previous, exchange] = &mut exchanges.list[place - 1..=place] else {
                    unreachable!("a window of two")
                };
                if !previous.apart
                    && !exchange.apart
                    && !exchange.failures.is_empty()
                    && previous.failures == exchange.failures
                {
                    exchange.first = previous.first;
                }
            }
        }
        exchanges
    }

    /// The scope failures in `scope` are kept under.
    fn shared<'a>(&'a self, scope: &'a str) -> &'a str {
        self.places
            .get(scope)
            .map_or(scope, |place| &self.list[self.list[*place].first].scope)
    }

    /// How many attempts `incident` gathered, and the item that reported the
    /// latest, when there was more than one.
    fn repeated(&self, incident: &Incident) -> Option<(usize, Option<String>)> {
        let mut attempts = self.list.iter().filter(|exchange| {
            exchange
                .sources
                .iter()
                .any(|source| incident.sources.contains(source))
        });
        let count = attempts.clone().count();
        let latest = attempts.next_back().filter(|_| count > 1)?;
        let item = latest.sources.iter().find_map(|source| match source {
            Source::Item(id) if incident.sources.contains(source) => Some(id.clone()),
            _ => None,
        });
        Some((count, item))
    }
}

#[derive(Clone)]
struct Metadata {
    key: String,
    /// The failure itself, whichever prompt it answered.
    identity: String,
    summary: String,
    guidance: &'static str,
    kind: Option<FailureKind>,
    reason: Option<String>,
    explained: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct LimitMarker {
    carrier: Option<String>,
    active: bool,
}

pub(super) type LimitEpisode = Vec<(String, Option<String>)>;

#[derive(Default)]
pub(super) struct State {
    pub incidents: Vec<Incident>,
    pub expanded: Revised<HashSet<String>>,
    pub revision: u64,
    pub(super) limit_occurrence: u64,
    limit_markers: std::collections::BTreeMap<String, LimitMarker>,
    pub local_error: Option<Arc<str>>,
    /// Whether the local error was left out because the pane's card speaks
    /// for it while the window rejoins the conversation (see
    /// `Runtime::own_error`).
    local_withheld: bool,
    /// Whether the pane's controls above the composer disclosed the local
    /// error (see `Runtime::pane_discloses_error`).
    local_disclosed: bool,
    /// The item that closed the transcript when the local error was first
    /// reported, with that error: where a local error that no note places
    /// happened. Kept while the error stands, so later work is drawn after
    /// it rather than the notice following the end of the conversation.
    local_after: Option<(Arc<str>, Option<String>)>,
    pub find_expanded: HashSet<String>,
    /// Written only through [`State::store_preview`] and
    /// [`State::prune_previews`], which keep `previews_stamp` current.
    previews: HashMap<String, Preview>,
    /// Moves whenever the text of a preview that may be exposed appears or
    /// changes. A preview rebuilt for a new Find query that reads the same
    /// keeps it, which is why this is not simply a [`Revised`] map: the query
    /// is bookkeeping.
    previews_stamp: revised::Stamp,
    item_metadata: HashMap<Source, (Arc<chat::Item>, String, Metadata)>,
}

/// The failure an item reports to the reader as a notice, rather than as a
/// step of the turn. A failed call is a step: it fails at its own place and
/// the turn goes on, so only a known provider failure carried by a failed
/// agent call, such as the account limit its agent hit, becomes a notice.
/// The runtime's record of a command stopped for memory is one too, drawn
/// where it happened.
fn provider_item_text(provider: Provider, item: &chat::Item) -> Option<&str> {
    if let Some(text) = chat::failure::provider_error_text(provider, item)
        .or_else(|| chat::failure::command_stop_text(item))
    {
        return Some(text);
    }
    match &item.content {
        ItemContent::Tool {
            name,
            output,
            status: chat::ToolStatus::Failed,
            ..
        } if match provider {
            Provider::Claude => matches!(name.as_str(), "Agent" | "Task"),
            Provider::Codex => matches!(name.as_str(), "spawnAgent" | "spawn_agent"),
            Provider::Omp | Provider::Antigravity | Provider::Muse => false,
        } && Failure::parse(provider, output).is_some() =>
        {
            Some(output)
        }
        _ => None,
    }
}

pub(super) fn diagnostic_item(provider: Provider, item: &chat::Item) -> bool {
    provider_item_text(provider, item).is_some()
}

fn fallback_summary(text: &str) -> String {
    Runtime::short_description(&chat::failure::headline(text), 160)
}

/// An incident's originals as a reader sees and copies them: each once, and
/// none that another already holds whole, as an adapter's report holds the
/// item it repeats.
fn distinct_originals<'a>(texts: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let mut originals: Vec<&str> = Vec::new();
    for text in texts {
        if !originals.contains(&text) {
            originals.push(text);
        }
    }
    originals
        .iter()
        .copied()
        .filter(|text| {
            !originals
                .iter()
                .any(|other| other != text && chat::failure::reported_text(other) == *text)
        })
        .collect()
}

/// A provider's reason as one bounded line beside the summary; the whole
/// of it stays in the details.
fn reason_line(reason: &str) -> String {
    const LIMIT: usize = 280;
    let line = reason.lines().next().unwrap_or_default().trim();
    let mut chars = line.chars();
    let mut bounded: String = chars.by_ref().take(LIMIT).collect();
    if chars.next().is_some() {
        bounded.pop();
        bounded.push('…');
    }
    bounded
}

/// What an original says beyond the summary the notice already shows: a
/// report that opens with that summary as its own paragraph shows only the
/// rest under Details. Copy details still copies the complete original.
fn beyond_summary<'a>(text: &'a str, summary: &str) -> &'a str {
    text.strip_prefix(summary)
        .and_then(|rest| rest.strip_prefix("\n\n"))
        .map(str::trim_start)
        .filter(|rest| !rest.is_empty())
        .unwrap_or(text)
}

fn diagnostic_key(text: &str) -> String {
    sha256_hex(text.as_bytes())
}

// Shared by the actual bounded preview widget and its transcript catalog.
// The incident key already includes scope/cause; raw diagnostics never enter
// this identity or the collapsed selection catalog.
pub(super) fn diagnostic_preview_identity(key: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = crate::fingerprint::hasher();
    ("failure-diagnostic-preview", key).hash(&mut hash);
    hash.finish()
}

// Notice identity follows a decoder message, while Turn keys remain display
// destinations. Paging can leave a later part of the same message visible.
pub(super) fn prompt_anchor(provider: Provider, items: &[Arc<chat::Item>]) -> Option<&str> {
    let last = items
        .iter()
        .rev()
        .find(|item| {
            item.role == chat::Role::User && !matches!(item.content, ItemContent::Delivery { .. })
        })
        .map(|item| item.id.as_str())?;
    let Some(carrier) = message_key(provider, last) else {
        return Some(last);
    };
    items
        .iter()
        .find(|item| {
            item.role == chat::Role::User
                && !matches!(item.content, ItemContent::Delivery { .. })
                && message_key(provider, &item.id) == Some(carrier)
        })
        .map(|item| item.id.as_str())
}

pub(super) fn same_prompt(provider: Provider, left: Option<&str>, right: Option<&str>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => {
            match (message_key(provider, left), message_key(provider, right)) {
                (Some(left), Some(right)) => left == right,
                _ => left == right,
            }
        }
        _ => left == right,
    }
}

/// Whether message `incoming` starts a group of its own after the typed
/// prompt `typed`: a notice retained for `typed` is drawn after that prompt's
/// group, so `incoming` would otherwise read as coming before it. Parts of
/// the same message still share their prompt.
pub(super) fn separates_prompt(
    provider: Provider,
    notes: &[Note],
    typed: &str,
    incoming: &str,
) -> bool {
    notes.iter().any(|note| {
        let message = note.message.as_deref();
        same_prompt(provider, message, Some(typed))
            && !same_prompt(provider, message, Some(incoming))
    })
}

/// The prompt items in `turn` that the reader typed, not deliveries.
fn typed_prompt<'a>(runtime: &'a Runtime, turn: &'a turn::Turn) -> impl Iterator<Item = &'a str> {
    turn.prompt.iter().filter_map(|index| {
        runtime
            .snapshot
            .items
            .get(*index)
            .filter(|item| {
                item.role == chat::Role::User
                    && !matches!(item.content, ItemContent::Delivery { .. })
            })
            .map(|item| item.id.as_str())
    })
}

/// The last item of the transcript's last group, where a notice recorded
/// now is drawn after. `None` while an earlier page is shown, whose end is
/// the middle of the conversation rather than its latest work.
pub(super) fn closing_item<'a>(snapshot: &'a Snapshot, turns: &[turn::Turn]) -> Option<&'a str> {
    if snapshot.has_later {
        return None;
    }
    let turn = turns.last()?;
    let last = turn
        .prompt
        .iter()
        .chain(
            turn.steps
                .iter()
                .chain(&turn.prose)
                .map(|placed| &placed.index),
        )
        .max()?;
    snapshot.items.get(*last).map(|item| item.id.as_str())
}

/// The failure scope of a prompt the reader typed: its decoder message, so
/// that text and images sent together are one scope. An opaque ID is its
/// own scope, which cannot collide with a message of the same spelling.
fn prompt_scope(provider: Provider, id: &str) -> String {
    match message_key(provider, id) {
        Some(carrier) => format!("message\0{carrier}"),
        None => format!("item\0{id}"),
    }
}

/// The scope of the loaded items ahead of the first loaded prompt: that of a
/// note recorded after one of them, whose message is no longer loaded. So the
/// failure a long turn ended on is one, whether an item or the note tells it.
fn leading_scope(runtime: &Runtime) -> Option<String> {
    let provider = runtime.session.launch.provider;
    if runtime.failures.is_empty() || !runtime.snapshot.has_earlier {
        return None;
    }
    let leading: HashSet<&str> = runtime
        .snapshot
        .items
        .iter()
        .take_while(|item| !is_prompt(item))
        .map(|item| item.id.as_str())
        .collect();
    runtime
        .failures
        .iter()
        .find(|note| {
            note.after
                .as_deref()
                .is_some_and(|after| leading.contains(after))
        })
        .and_then(|note| note.message.as_deref())
        .map(|message| prompt_scope(provider, message))
}

/// Whether the reader wrote `item`, so that a failure scope begins there.
fn is_prompt(item: &chat::Item) -> bool {
    item.role == chat::Role::User && !matches!(item.content, ItemContent::Delivery { .. })
}

/// The scope a note's failure is kept under: its message's while that is
/// loaded, else that of the item it follows if no other prompt stands ahead
/// of it, as `leading` says, else what its message's was.
fn note_scope(
    provider: Provider,
    note: &Note,
    contexts: &HashMap<&str, String>,
    leading: Option<&str>,
) -> Option<String> {
    let message = note.message.as_deref()?;
    let follows = || {
        let scope = contexts.get(note.after.as_deref()?)?;
        (Some(scope.as_str()) == leading).then(|| scope.clone())
    };
    Some(
        contexts
            .get(message)
            .cloned()
            .or_else(follows)
            .unwrap_or_else(|| prompt_scope(provider, message)),
    )
}

/// Where a retained note is drawn: after the item it was recorded after, in
/// that item's group, while that item is visible. Otherwise a visible part
/// of the note's message stands in, and the note goes after the last visible
/// group before the reader's next prompt. `None` when neither is visible, so
/// the note never borrows another exchange.
fn note_destination<'a>(
    runtime: &'a Runtime,
    note: &Note,
    item_groups: &HashMap<&str, (&'a str, usize)>,
    user_carriers: &HashMap<&str, String>,
) -> Option<(&'a str, Option<usize>)> {
    if let Some(&(group, index)) = note
        .after
        .as_deref()
        .and_then(|after| item_groups.get(after))
    {
        return Some((group, Some(index)));
    }
    let anchor = note.message.as_deref()?;
    let provider = runtime.session.launch.provider;
    let carrier =
        message_key(provider, anchor).filter(|carrier| user_carriers.contains_key(carrier));
    let start = runtime.turns.iter().position(|turn| {
        typed_prompt(runtime, turn).any(|id| {
            id == anchor
                || carrier.is_some_and(|carrier| message_key(provider, id) == Some(carrier))
        })
    })?;
    let replies = runtime.turns[start + 1..]
        .iter()
        .take_while(|turn| typed_prompt(runtime, turn).next().is_none())
        .count();
    Some((runtime.turns[start + replies].key.as_str(), None))
}

impl State {
    /// What `text` says, which cagents or a provider reported.
    fn metadata(
        provider: Provider,
        text: &str,
        known_only: bool,
        context: &str,
    ) -> Option<Metadata> {
        Self::read(provider, text, known_only, true, context)
    }

    /// What `text` says. Only where it `can_be_ours` is it taken for a report
    /// of cagents' own workings.
    fn read(
        provider: Provider,
        text: &str,
        known_only: bool,
        can_be_ours: bool,
        context: &str,
    ) -> Option<Metadata> {
        if text.trim().is_empty() {
            return None;
        }
        let (key, summary, guidance, kind, reason, explained) =
            if let Some(failure) = Failure::parse(provider, text) {
                (
                    diagnostic_key(failure.key.as_ref()),
                    failure.summary,
                    failure.action,
                    Some(failure.kind),
                    failure.reason.as_deref().map(reason_line),
                    false,
                )
            } else if let Some(outcome) = DeliveryOutcome::parse(text) {
                // The report already says what to do next, and is nothing
                // more than what the notice shows.
                (
                    diagnostic_key(text),
                    outcome.summary.to_owned(),
                    outcome.action,
                    None,
                    None,
                    true,
                )
            } else if known_only {
                return None;
            } else if let Some((summary, action)) = can_be_ours
                .then(|| chat::failure::internal_failure(provider, text))
                .flatten()
            {
                (diagnostic_key(text), summary, action, None, None, false)
            } else {
                // Nothing is known about what to do next, so the notice says
                // only what happened; its details hold the rest. An adapter's
                // report of the error is the same failure as the item it
                // repeats.
                (
                    diagnostic_key(chat::failure::reported_text(text)),
                    fallback_summary(text),
                    "",
                    None,
                    None,
                    false,
                )
            };
        let meta = Metadata {
            key: diagnostic_key(&format!("{context}\0{key}")),
            identity: key,
            summary,
            guidance,
            kind,
            reason,
            explained,
        };
        Some(meta)
    }

    fn push(
        &mut self,
        provider: Provider,
        text: &str,
        source: Source,
        known_only: bool,
        context: &str,
    ) -> Option<Metadata> {
        let meta = Self::metadata(provider, text, known_only, context)?;
        self.push_metadata(meta.clone(), source);
        Some(meta)
    }

    /// Records a failure whose next step the caller knows better than its
    /// wording does.
    fn push_guided(
        &mut self,
        provider: Provider,
        text: &str,
        source: Source,
        context: &str,
        guidance: &'static str,
    ) {
        if let Some(mut meta) = Self::metadata(provider, text, false, context) {
            meta.guidance = guidance;
            self.push_metadata(meta, source);
        }
    }

    fn push_metadata(&mut self, meta: Metadata, source: Source) {
        if let Some(incident) = self
            .incidents
            .iter_mut()
            .find(|incident| incident.key == meta.key)
        {
            if !incident.sources.contains(&source) {
                incident.sources.push(source);
            }
            // One failure reported twice, as an item and as its adapter's
            // report, reads as whichever says what it was: only the report
            // may carry the code that does. Where both say, as of refused
            // credentials, the code tells whose they were, and the latest
            // attempt how the login stands.
            let reported = incident.kind == meta.kind
                && (meta.kind == Some(FailureKind::Authentication)
                    || !matches!(incident.sources.last(), Some(Source::Item(_))));
            if meta.kind.is_some() && (incident.kind.is_none() || reported) {
                incident.summary = meta.summary;
                incident.guidance = meta.guidance;
                incident.kind = meta.kind;
                incident.reason = meta.reason;
                incident.explained = meta.explained;
            }
        } else {
            let first_item = match &source {
                Source::Item(id) => Some(id.clone()),
                _ => None,
            };
            self.incidents.push(Incident {
                key: meta.key,
                summary: meta.summary,
                guidance: meta.guidance,
                kind: meta.kind,
                reason: meta.reason,
                explained: meta.explained,
                sources: vec![source],
                reset_sources: Default::default(),
                first_item,
                anchor: None,
                at: None,
                child_scope: None,
                live_limit_children: Default::default(),
                active_recovery: false,
                attempts: 1,
            });
        }
    }

    fn metadata_for_item(
        runtime: &Runtime,
        item: &Arc<chat::Item>,
        source: &Source,
        context: &str,
    ) -> Option<Metadata> {
        if let Some((previous, old_context, meta)) = runtime.failure_ui.item_metadata.get(source)
            && Arc::ptr_eq(previous, item)
        {
            let mut meta = meta.clone();
            if old_context != context {
                meta.key = diagnostic_key(&format!("{context}\0{}", meta.identity));
            }
            return Some(meta);
        }
        // These are the provider's own words, whatever they are.
        let provider = runtime.session.launch.provider;
        let mut meta = Self::read(
            provider,
            provider_item_text(provider, item)?,
            false,
            false,
            context,
        )?;
        // Words nobody here knows stay under Details, whole. Claude Code
        // writes its errors for its reader, advice included.
        if meta.kind.is_none() && !meta.explained && provider != Provider::Claude {
            meta.summary = format!("{} stopped with an error", provider.label());
        }
        Some(meta)
    }

    // A provider may split one diagnostic into a cause block and raw request
    // blocks. Unknown sibling blocks share the proven carrier's cause; distinct
    // classified causes still retain their own identity and complete originals.
    fn carrier_causes(
        runtime: &Runtime,
        items: &[Arc<chat::Item>],
        source: impl Fn(&chat::Item) -> Source,
        context: impl Fn(&chat::Item) -> String,
    ) -> HashMap<String, Metadata> {
        let mut causes: HashMap<String, Metadata> = HashMap::new();
        for item in items {
            if let Some(carrier) =
                chat::failure::provider_error_carrier(runtime.session.launch.provider, item)
                && let Some(meta) =
                    Self::metadata_for_item(runtime, item, &source(item), &context(item))
            {
                let prior = causes
                    .entry(carrier.to_owned())
                    .or_insert_with(|| meta.clone());
                if prior.kind.is_none() && meta.kind.is_some() {
                    *prior = meta;
                }
            }
        }
        causes
    }

    fn push_item(
        &mut self,
        runtime: &Runtime,
        item: &Arc<chat::Item>,
        source: Source,
        context: &str,
        causes: &HashMap<String, Metadata>,
    ) {
        if let Some(mut meta) = Self::metadata_for_item(runtime, item, &source, context) {
            // Cache intrinsic classification, never a sibling's projected cause.
            self.item_metadata.insert(
                source.clone(),
                (item.clone(), context.to_owned(), meta.clone()),
            );
            if meta.kind.is_none()
                && let Some(cause) =
                    chat::failure::provider_error_carrier(runtime.session.launch.provider, item)
                        .and_then(|carrier| causes.get(carrier))
            {
                meta = cause.clone();
            }
            self.push_metadata(meta.clone(), source.clone());
        }
    }

    pub(super) fn release_presentation(&mut self) {
        let markers = std::mem::take(&mut self.limit_markers);
        let occurrence = self.limit_occurrence;
        let expanded = std::mem::take(&mut self.expanded);
        let find_expanded = std::mem::take(&mut self.find_expanded);
        let local_after = self.local_after.take();
        *self = Self::default();
        self.local_after = local_after;
        self.limit_markers = markers;
        self.limit_occurrence = occurrence;
        self.expanded = expanded;
        self.find_expanded = find_expanded;
    }

    fn active_limit_episode(&self) -> Option<LimitEpisode> {
        let episode = self
            .limit_markers
            .iter()
            .filter(|(_, marker)| marker.active)
            .map(|(key, marker)| (key.clone(), marker.carrier.clone()))
            .collect::<Vec<_>>();
        (!episode.is_empty()).then_some(episode)
    }

    /// The current incidents an ACP provider tells the account's chip
    /// about: a sign-in it needs, or an allowance the login lacks.
    fn active_account_attention(&self) -> Option<LimitEpisode> {
        let episode = self
            .incidents
            .iter()
            .filter(|incident| {
                matches!(
                    incident.kind,
                    Some(FailureKind::Authentication | FailureKind::NoAllowance)
                ) && incident.current()
            })
            .map(Incident::occurrence)
            .collect::<Vec<_>>();
        (!episode.is_empty()).then_some(episode)
    }

    /// The current failure signing in again would mend.
    fn active_sign_in(&self) -> Option<LimitEpisode> {
        let episode: LimitEpisode = self
            .incidents
            .iter()
            .filter(|incident| {
                incident.kind == Some(FailureKind::Authentication) && incident.current()
            })
            .map(Incident::occurrence)
            .collect();
        (!episode.is_empty()).then_some(episode)
    }

    pub(super) fn active_account_limit(&self) -> bool {
        self.incidents
            .iter()
            .any(|incident| incident.kind == Some(FailureKind::AccountLimit) && incident.current())
    }

    /// Makes one incident of the sign-in failures the card above the composer
    /// speaks for. A provider can word one refused sign-in differently in its
    /// reply and in its report, and signing in answers them all, so the
    /// card's Details hold every one.
    fn join_active_sign_ins(&mut self) {
        let signs_in = |incident: &Incident| {
            incident.active_recovery && incident.kind == Some(FailureKind::Authentication)
        };
        let Some(first) = self.incidents.iter().position(signs_in) else {
            return;
        };
        let (others, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.incidents)
            .into_iter()
            .enumerate()
            .partition(|(index, incident)| *index != first && signs_in(incident));
        self.incidents = kept.into_iter().map(|(_, incident)| incident).collect();
        // Nothing before the first one was taken out.
        let card = &mut self.incidents[first];
        for (_, other) in others {
            for source in other.sources {
                if !card.sources.contains(&source) {
                    card.sources.push(source);
                }
            }
        }
    }

    fn limit_carrier(&self, provider: Provider, source: &Source) -> Option<String> {
        let (item, _, _) = self.item_metadata.get(source)?;
        let carrier = chat::failure::provider_error_carrier(provider, item).unwrap_or(&item.id);
        Some(match source {
            Source::Item(_) => format!("item:{carrier}"),
            Source::ChildItem(child, _) => format!("child:{child}:{carrier}"),
            _ => return None,
        })
    }

    pub fn collect(runtime: &Runtime) -> Self {
        use std::hash::{Hash, Hasher};
        let mut state = Self::default();
        let provider = runtime.session.launch.provider;
        let mut contexts = HashMap::new();
        let mut context = String::new();
        let mut leading = None;
        let mut user_carriers = HashMap::new();
        let mut exchanges = Exchanges::default();
        // Ordinary streamed text needs no prompt scopes. Build the carrier
        // index only when a source could use it, but still reconcile the
        // previous incidents below so their disappearance updates the view.
        let needs_contexts = !runtime.snapshot.subagents.is_empty()
            || !runtime.failures.is_empty()
            || runtime.error.is_some()
            || runtime.snapshot.error.is_some()
            || !runtime.failure_ui.item_metadata.is_empty()
            || runtime
                .snapshot
                .items
                .iter()
                .any(|item| diagnostic_item(provider, item));
        if needs_contexts {
            leading = leading_scope(runtime);
            context = leading.clone().unwrap_or_default();
            for item in &runtime.snapshot.items {
                if is_prompt(item) {
                    // One decoder message can contain text and several images.
                    // Keep its exact carrier, rather than making every part a
                    // different failure scope or merging adjacent submissions.
                    if let Some(carrier) = message_key(provider, &item.id) {
                        let scope = user_carriers
                            .entry(carrier)
                            .or_insert_with(|| prompt_scope(provider, &item.id));
                        context.clone_from(scope);
                    } else {
                        context = prompt_scope(provider, &item.id);
                    }
                }
                contexts.insert(item.id.as_str(), context.clone());
            }
            exchanges = Exchanges::collect(runtime, &contexts, leading.as_deref());
            for scope in contexts.values_mut().chain([&mut context]) {
                let shared = exchanges.shared(scope);
                if shared != scope {
                    *scope = shared.to_owned();
                }
            }
            let causes = Self::carrier_causes(
                runtime,
                &runtime.snapshot.items,
                |item| Source::Item(item.id.clone()),
                |item| contexts.get(item.id.as_str()).cloned().unwrap_or_default(),
            );
            for item in &runtime.snapshot.items {
                state.push_item(
                    runtime,
                    item,
                    Source::Item(item.id.clone()),
                    contexts
                        .get(item.id.as_str())
                        .map(String::as_str)
                        .unwrap_or(""),
                    &causes,
                );
            }
        }
        let mut live_child_limits = HashMap::<_, std::collections::BTreeSet<_>>::new();
        for child in &runtime.snapshot.subagents {
            let child_context = contexts
                .get(child.id.as_str())
                .cloned()
                .unwrap_or_else(|| format!("child:{}", child.id));
            // Child inputs are not a trustworthy turn boundary: some providers
            // expose them as System text. Preserve separate typed error IDs.
            let item_context = |item: &chat::Item| {
                let carrier =
                    chat::failure::provider_error_carrier(provider, item).unwrap_or(&item.id);
                format!("{child_context}:child:{}:error:{carrier}", child.id)
            };
            let child_items = runtime.snapshot.subagent_error_items(child);
            let child_last_id = runtime.snapshot.subagent_last_item_id(child);
            let causes = Self::carrier_causes(
                runtime,
                child_items,
                |item| Source::ChildItem(child.id.clone(), item.id.clone()),
                item_context,
            );
            let mut latest = None;
            for item in child_items {
                if let Some(text) = provider_item_text(provider, item) {
                    let carrier =
                        chat::failure::provider_error_carrier(provider, item).unwrap_or(&item.id);
                    let context = format!("{child_context}:child:{}:error:{carrier}", child.id);
                    state.push_item(
                        runtime,
                        item,
                        Source::ChildItem(child.id.clone(), item.id.clone()),
                        &context,
                        &causes,
                    );
                    latest = Some((context, text, item.id.as_str()));
                }
            }
            // A finished or denied child may retain old text in its detail.
            // Its transcript items still record the incident.
            if !(child.is_live() || child.status == chat::ToolStatus::Failed)
                || child.detail.trim().is_empty()
                || child.listed_only()
            {
                continue;
            }
            let detail_failure = Failure::parse(provider, &child.detail);
            // Only an exact detail or the same reset on the last proven
            // error may be read as a report of that historical incident.
            let reported = latest.as_ref().filter(|(_, body, id)| {
                child.detail.ends_with(*body)
                    || (child_last_id == Some(*id)
                        && detail_failure.as_ref().is_some_and(|detail| {
                            detail.kind == FailureKind::AccountLimit
                                && detail.reset.is_some()
                                && Failure::parse(provider, body)
                                    .is_some_and(|latest| detail.key == latest.key)
                        }))
            });
            let reports_limit = detail_failure
                .as_ref()
                .is_some_and(|failure| failure.kind == FailureKind::AccountLimit);
            let mut mark_live = |key: String| {
                if child.is_live() && reports_limit {
                    live_child_limits
                        .entry(key)
                        .or_default()
                        .insert(child.id.clone());
                }
            };
            if !(child.status == chat::ToolStatus::Failed
                || (child.status == chat::ToolStatus::Running
                    && child.waiting
                    && detail_failure.is_some()))
            {
                // Providers can report a live child limit without setting the
                // flag for waiting on human input. Its proven item already
                // holds the notice; the detail only says it is still live, so
                // it joins no sources and leaves confirmed-reset evidence as is.
                if reports_limit
                    && let Some((context, _, _)) = reported
                    && let Some(meta) = Self::metadata(provider, &child.detail, false, context)
                {
                    mark_live(meta.key);
                }
                continue;
            }
            // A bare status line such as "Turn failed" names no cause of
            // its own. While the latest proven error is still the child's
            // last item, nothing after it can be that cause: one failure.
            let explained = latest.as_ref().and_then(|(_, _, id)| {
                (detail_failure.is_none() && child_last_id == Some(*id))
                    .then(|| Source::ChildItem(child.id.clone(), (*id).to_owned()))
            });
            if let Some(cause) = explained
                && let Some(incident) = state
                    .incidents
                    .iter_mut()
                    .find(|incident| incident.sources.contains(&cause))
            {
                incident.sources.push(Source::ChildDetail(child.id.clone()));
                continue;
            }
            let context = if let Some((context, _, _)) = reported {
                context.clone()
            } else if reports_limit {
                child_context.clone()
            } else {
                format!("{child_context}:child:{}:detail", child.id)
            };
            if let Some(detail) = state.push(
                provider,
                &child.detail,
                Source::ChildDetail(child.id.clone()),
                false,
                &context,
            ) {
                mark_live(detail.key);
            }
        }

        // A local error that no note places happened where the transcript
        // ended when it was first reported. Reported over an earlier page,
        // it is placed once the latest work is back.
        let local_after =
            runtime
                .error
                .as_deref()
                .map(|error| match &runtime.failure_ui.local_after {
                    Some((pinned, after @ Some(_))) if **pinned == *error => {
                        (pinned.clone(), after.clone())
                    }
                    _ => (
                        Arc::<str>::from(error),
                        closing_item(&runtime.snapshot, &runtime.turns).map(str::to_owned),
                    ),
                });
        let item_groups: HashMap<&str, (&str, usize)> =
            if runtime.failures.is_empty() && local_after.is_none() {
                HashMap::new()
            } else {
                runtime
                    .turns
                    .iter()
                    .flat_map(|turn| {
                        turn.prompt
                            .iter()
                            .chain(
                                turn.steps
                                    .iter()
                                    .chain(&turn.prose)
                                    .map(|placed| &placed.index),
                            )
                            .filter_map(|index| {
                                runtime
                                    .snapshot
                                    .items
                                    .get(*index)
                                    .map(|item| (item.id.as_str(), (turn.key.as_str(), *index)))
                            })
                    })
                    .collect()
            };
        // A note keeps its message's scope after paging removes the message,
        // so its incident identity, and an expanded notice, stay put.
        let note_contexts: Vec<String> = runtime
            .failures
            .iter()
            .map(|note| {
                note_scope(provider, note, &contexts, leading.as_deref())
                    .map(|scope| exchanges.shared(&scope).to_owned())
                    .unwrap_or_default()
            })
            .collect();
        for (index, note) in runtime.failures.iter().enumerate() {
            if !runtime.expected_remote_close_error(&note.text) {
                state.push(
                    provider,
                    &note.text,
                    Source::Note(index),
                    false,
                    &note_contexts[index],
                );
            }
        }
        // The current error joins the note recorded for it, wherever paging
        // has left that note's message, but only a note drawn here: an error
        // still awaiting the latest page has no note yet, and must not adopt
        // an older one with the same text.
        let snapshot_context = runtime
            .snapshot
            .error
            .as_deref()
            .filter(|error| {
                !runtime
                    .unplaced_failures
                    .iter()
                    .any(|notice| notice == error)
            })
            .and_then(|error| {
                runtime.failures.iter().rposition(|note| {
                    note.text == error
                        && note_destination(runtime, note, &item_groups, &user_carriers).is_some()
                })
            })
            .map_or(context.as_str(), |index| note_contexts[index].as_str());
        state.local_withheld = runtime.error_withheld();
        state.local_disclosed = runtime.pane_discloses_error();
        state.local_error = if runtime.failure_ui.local_error.as_deref() == runtime.error.as_deref()
        {
            runtime.failure_ui.local_error.clone()
        } else {
            runtime.error.as_deref().map(Arc::<str>::from)
        };
        for (source, text) in [
            (
                state
                    .local_error
                    .as_ref()
                    .map(|raw| Source::Local(raw.clone())),
                runtime.own_error(),
            ),
            (Some(Source::Snapshot), runtime.snapshot.error.as_deref()),
        ] {
            if let Some(text) = text
                && let Some(source) = source
                && !runtime.expected_remote_close_error(text)
            {
                let scope = match source {
                    Source::Snapshot => snapshot_context,
                    _ => context.as_str(),
                };
                // A refused admission is answered by closing a chat, not by
                // reading the daemon's details; the pane's Retry follows.
                let capacity = runtime.capacity_refused() && matches!(source, Source::Local(_));
                if capacity {
                    state.push_guided(provider, text, source, scope, CAPACITY_GUIDANCE);
                } else {
                    state.push(provider, text, source, false, scope);
                }
            }
        }
        // An agent can say the limit itself, as its answer. That is the same
        // report, so the conversation has it once.
        for item in &runtime.snapshot.items {
            let ItemContent::Text { text, .. } = &item.content else {
                continue;
            };
            let text = text.trim();
            if item.role != chat::Role::Assistant
                || text.is_empty()
                || !runtime
                    .snapshot
                    .error
                    .iter()
                    .chain(runtime.failures.iter().map(|note| &note.text))
                    .any(|error| error.trim() == text)
            {
                continue;
            }
            let scope = contexts.get(item.id.as_str()).map_or("", String::as_str);
            if let Some(meta) = Self::metadata(provider, text, true, scope)
                && meta.kind == Some(FailureKind::AccountLimit)
                && let Some(incident) = state
                    .incidents
                    .iter_mut()
                    .find(|incident| incident.key == meta.key)
            {
                let source = Source::Item(item.id.clone());
                if !incident.sources.contains(&source) {
                    incident.sources.push(source);
                    incident.first_item.get_or_insert_with(|| item.id.clone());
                }
            }
        }
        let recovering = runtime.auth_error().is_some();
        // The line above the composer says what the conversation waits for.
        let limit_told = runtime.limit_wait_shown();
        // The pane's controls above the composer say when it isn't connected
        // or its agent CLI isn't installed, and disclose why.
        let unconnected = runtime.pane_speaks_for_connection();
        let missing_cli = runtime.missing_cli_failed();
        for incident in &mut state.incidents {
            // Drawn where the latest attempt failed.
            if let Some((attempts, first_item)) = exchanges.repeated(incident) {
                incident.attempts = attempts;
                incident.first_item = first_item;
            }
            incident.live_limit_children =
                live_child_limits.remove(&incident.key).unwrap_or_default();
            incident.active_recovery = (unconnected || missing_cli)
                && !matches!(
                    incident.kind,
                    Some(
                        FailureKind::AccountLimit
                            | FailureKind::NoAllowance
                            | FailureKind::Authentication
                            | FailureKind::OutOfMemory
                    )
                )
                && incident
                    .sources
                    .iter()
                    .any(|source| matches!(source, Source::Local(_)))
                || recovering
                    && incident.kind == Some(FailureKind::Authentication)
                    && incident.sources.iter().any(|source| match source {
                        Source::Local(_) | Source::Snapshot => true,
                        Source::Note(index) => {
                            let note = &runtime.failures[*index];
                            runtime.active_auth_notice(&note.message, &note.text)
                        }
                        Source::Item(id) => contexts
                            .get(id.as_str())
                            .is_some_and(|owner| owner == &context),
                        _ => false,
                    });
            let child_history_only = incident
                .sources
                .iter()
                .any(|source| matches!(source, Source::ChildItem(..)))
                && incident.sources.iter().all(|source| {
                    matches!(source, Source::ChildItem(..) | Source::ChildDetail(..))
                });
            if incident.kind != Some(FailureKind::AccountLimit) || child_history_only {
                incident.child_scope = incident.sources.iter().find_map(|source| match source {
                    Source::ChildDetail(child) | Source::ChildItem(child, _) => Some(child.clone()),
                    _ => None,
                });
            }
            incident.active_recovery |= limit_told && incident.limits() && incident.current();
            let (anchor, at) = incident
                .first_item
                .as_ref()
                .and_then(|id| {
                    runtime.turns.iter().find_map(|turn| {
                        turn.prompt
                            .iter()
                            .chain(
                                turn.steps
                                    .iter()
                                    .chain(&turn.prose)
                                    .map(|placed| &placed.index),
                            )
                            .find(|index| {
                                runtime
                                    .snapshot
                                    .items
                                    .get(**index)
                                    .is_some_and(|item| &item.id == id)
                            })
                            .map(|index| (Some(turn.key.clone()), Some(*index)))
                    })
                })
                .or_else(|| {
                    // The latest note places the incident: a cause recurring
                    // with new wording is drawn after its newest work.
                    incident
                        .sources
                        .iter()
                        .filter_map(|source| match source {
                            Source::Note(index) => Some(*index),
                            _ => None,
                        })
                        .max()
                        .map(|index| {
                            let note = &runtime.failures[index];
                            // An unresolved note keeps a key no visible
                            // group has, which hides it; only a note with
                            // no placement at all leads the transcript.
                            match note_destination(runtime, note, &item_groups, &user_carriers) {
                                Some((group, at)) => (Some(group.to_owned()), at),
                                None => (
                                    note.after
                                        .as_deref()
                                        .or(note.message.as_deref())
                                        .map(str::to_owned),
                                    None,
                                ),
                            }
                        })
                })
                .or_else(|| {
                    // A local error no note records stays where the
                    // transcript ended when it was reported.
                    incident
                        .sources
                        .iter()
                        .any(|source| matches!(source, Source::Local(_)))
                        .then_some(local_after.as_ref())
                        .flatten()
                        .and_then(|(_, after)| item_groups.get(after.as_deref()?))
                        .map(|&(group, index)| (Some(group.to_owned()), Some(index)))
                })
                .unwrap_or_else(|| (runtime.turns.last().map(|turn| turn.key.clone()), None));
            incident.anchor = anchor;
            incident.at = at;
        }
        if recovering {
            state.join_active_sign_ins();
        }
        state.limit_markers = state
            .incidents
            .iter()
            .filter(|incident| incident.kind == Some(FailureKind::AccountLimit))
            .map(|incident| {
                (
                    incident.key.clone(),
                    LimitMarker {
                        carrier: incident
                            .sources
                            .iter()
                            .rev()
                            .find_map(|source| state.limit_carrier(provider, source)),
                        active: incident
                            .sources
                            .iter()
                            .any(|source| matches!(source, Source::Snapshot | Source::Local(_))),
                    },
                )
            })
            .collect();
        state.limit_occurrence = runtime
            .failure_ui
            .limit_occurrence
            .saturating_add(u64::from(state.limit_markers.iter().any(
                |(key, marker)| {
                    let Some(previous) = runtime.failure_ui.limit_markers.get(key) else {
                        return true;
                    };
                    // Streamed Claude blocks share a carrier; a new rejected
                    // request in the same prompt has a different carrier.
                    (marker.carrier.is_some() && marker.carrier != previous.carrier)
                        || (marker.carrier.is_none()
                            && previous.carrier.is_none()
                            && marker.active
                            && !previous.active)
                },
            )));
        // Carry the reader's disclosures, and their stamp unless one names an
        // incident that is gone.
        let incident = |key: &String| state.incidents.iter().any(|incident| &incident.key == key);
        let mut expanded = runtime.failure_ui.expanded.clone();
        if !expanded.iter().all(incident) {
            expanded.edit().retain(incident);
        }
        state.expanded = expanded;
        state.find_expanded = runtime
            .failure_ui
            .find_expanded
            .intersection(&state.expanded)
            .cloned()
            .collect();
        // Compute reset evidence once alongside classification. Rendering a
        // collapsed limit must never rehash a potentially large diagnostic.
        for incident in &mut state.incidents {
            if incident.kind == Some(FailureKind::AccountLimit) {
                incident.reset_sources = incident
                    .sources
                    .iter()
                    .map(|source| {
                        let mut hash = crate::fingerprint::hasher();
                        source.hash(&mut hash);
                        if let Some((item, _, _)) = state.item_metadata.get(source) {
                            Arc::as_ptr(item).hash(&mut hash);
                        } else {
                            runtime.failure_source(source).hash(&mut hash);
                            // Live diagnostics can recur under the same textual
                            // identity; require the exact published occurrence.
                            if matches!(
                                source,
                                Source::Snapshot | Source::ChildDetail(_) | Source::Local(_)
                            ) {
                                runtime.snapshot.generation.hash(&mut hash);
                            }
                        }
                        hash.finish()
                    })
                    .collect();
            }
        }
        // The revision keys retained exchanges and expanded previews, neither
        // of which draws reset evidence. That evidence includes the snapshot
        // generation, so hashing it would redraw every exchange on each
        // publication while a limit is active.
        let mut hash = crate::fingerprint::hasher();
        for incident in &state.incidents {
            (
                &incident.key,
                &incident.summary,
                &incident.sources,
                &incident.first_item,
                &incident.anchor,
                &incident.at,
                &incident.active_recovery,
                &incident.child_scope,
                &incident.live_limit_children,
                &incident.attempts,
            )
                .hash(&mut hash);
            for source in &incident.sources {
                if let Some((item, _, _)) = state.item_metadata.get(source) {
                    Arc::as_ptr(item).hash(&mut hash);
                } else {
                    runtime.failure_source(source).hash(&mut hash);
                }
            }
        }
        state.revision = hash.finish();
        state.local_after = local_after;
        if state.revision == runtime.failure_ui.revision {
            state.previews = runtime.failure_ui.previews.clone();
            state.previews_stamp = runtime.failure_ui.previews_stamp;
        }
        state
    }

    /// What the exposed diagnostic previews read: the incidents they belong
    /// to, which of them are open, and their bounded text.
    pub(super) fn exposure(&self) -> (u64, revised::Stamp, revised::Stamp) {
        (self.revision, self.expanded.stamp(), self.previews_stamp)
    }

    fn store_preview(&mut self, key: &str, preview: Preview) {
        if self.previews.get(key).is_none_or(|stored| {
            (stored.text.as_str(), stored.omitted) != (preview.text.as_str(), preview.omitted)
        }) {
            self.previews_stamp = revised::Stamp::fresh();
        }
        self.previews.insert(key.to_owned(), preview);
    }

    /// Releases the previews of incidents that are no longer open.
    ///
    /// Only an open incident's preview is ever exposed, so releasing the
    /// others changes nothing a reader sees and keeps `previews_stamp`.
    fn prune_previews(&mut self) {
        self.previews.retain(|key, _| self.expanded.contains(key));
    }

    pub fn child_item(&self, child: &str, id: &str) -> Option<(&Incident, bool)> {
        self.incidents.iter().find_map(|incident| {
            let first = incident.sources.iter().find_map(|source| match source {
                Source::ChildItem(owner, item) if owner == child => Some(item.as_str()), _ => None,
            })?;
            incident.sources.iter().any(|source| matches!(source, Source::ChildItem(owner, item) if owner == child && item == id))
                .then_some((incident, first == id))
        })
    }

    pub fn item(&self, id: &str) -> Option<&Incident> {
        self.incidents.iter().find(|incident| {
            incident
                .sources
                .iter()
                .any(|source| matches!(source, Source::Item(item) if item == id))
        })
    }
}

#[derive(Clone)]
struct Preview {
    query: Option<String>,
    text: String,
    omitted: bool,
}

impl Runtime {
    pub(super) fn failure_plan_still_shown(&self, key: &str, plan: &CopyPlan) -> bool {
        self.failure_ui
            .incidents
            .iter()
            .find(|incident| incident.key == key)
            .is_some_and(|incident| {
                self.diagnostic_sources(incident)
                    .eq(plan.parts.iter().map(|(captured, _, _)| captured))
            })
    }
    pub(super) fn failure_originals_retained(&self, key: &str) -> Option<bool> {
        let incident = self
            .failure_ui
            .incidents
            .iter()
            .find(|incident| incident.key == key)?;
        let mut retained = false;
        let mut complete = true;
        for source in &incident.sources {
            if let Source::ChildItem(child, id) = source {
                // A short failure is resident in full; only a preview
                // depends on its retained original.
                if self
                    .child_provider_error(child, id)
                    .is_some_and(chat::failure::is_preview)
                {
                    retained = true;
                    complete &= child_copy_source(&self.snapshot, child, id).is_some();
                }
            } else if !matches!(source, Source::ChildDetail(_)) {
                complete = false;
            }
        }
        retained.then_some(complete)
    }

    /// The resident body of child `child`'s item `id` when it is a failure
    /// this conversation's provider marked. Whether its whole original can
    /// be copied is decided by the copy source the daemon published for it,
    /// not by which provider reported it.
    fn child_provider_error(&self, child: &str, id: &str) -> Option<&str> {
        let item = self
            .snapshot
            .subagents
            .iter()
            .find(|agent| agent.id == child)?
            .items
            .iter()
            .find(|item| item.id == id)?;
        chat::failure::provider_error_text(self.session.launch.provider, item)
    }

    /// The sources a reader sees and copies for an incident. A child's bare
    /// status line ("Turn failed") that joined the error explaining it is
    /// left out: the error is the diagnostic, and the status restates it.
    fn diagnostic_sources<'a>(
        &'a self,
        incident: &'a Incident,
    ) -> impl Iterator<Item = &'a Source> {
        incident.sources.iter().filter(move |source| {
            let Source::ChildDetail(child) = source else {
                return true;
            };
            let restates = child_source(&self.snapshot, source).is_some_and(|detail| {
                Failure::parse(self.session.launch.provider, detail).is_none()
            }) && incident
                .sources
                .iter()
                .any(|other| matches!(other, Source::ChildItem(owner, _) if owner == child));
            !restates
        })
    }

    pub(super) fn failure_copy_plan(&self, key: &str) -> Result<Option<CopyPlan>, String> {
        let Some(incident) = self
            .failure_ui
            .incidents
            .iter()
            .find(|incident| incident.key == key)
        else {
            return Ok(None);
        };
        let retained = incident.sources.iter().any(|source| {
            matches!(source, Source::ChildItem(child, id)
                if self.child_provider_error(child, id).is_some())
        });
        if !retained {
            return Ok(None);
        }
        let mut parts = Vec::new();
        for identity in self.diagnostic_sources(incident) {
            let text = child_source(&self.snapshot, identity)
                .ok_or("Original diagnostic unavailable in this view")?;
            let source = match identity {
                Source::ChildItem(child, id) => {
                    match self.child_provider_error(child, id) {
                        Some(text) => match child_copy_source(&self.snapshot, child, id) {
                            Some(source) => Some(source),
                            // The resident text is the whole original.
                            None if !chat::failure::is_preview(text) => None,
                            None => {
                                return Err(
                                    "Original diagnostic unavailable: it was not kept".into()
                                );
                            }
                        },
                        None => None,
                    }
                }
                Source::ChildDetail(_) => None,
                _ => return Err("Original diagnostic unavailable in this view".into()),
            };
            // Capture only the bounded resident preview, including for paged
            // originals, so withdrawal errors cannot attach to a replacement.
            parts.push((identity.clone(), source, text.into()));
        }
        Ok(Some(CopyPlan { parts }))
    }

    pub(super) fn reconcile_failure_ui(&mut self) -> bool {
        if self.failure_ui.local_error.as_deref() == self.error.as_deref()
            && self.failure_ui.local_withheld == self.error_withheld()
            && self.failure_ui.local_disclosed == self.pane_discloses_error()
        {
            return false;
        }
        self.refresh_failure_ui();
        true
    }

    pub(super) fn refresh_failure_ui(&mut self) {
        self.failure_ui = State::collect(self);
        self.observe_visible_limit();
        self.refresh_failure_previews();
    }

    /// Asks for the account to be read again when the conversation newly
    /// reports something the account's chip should show: a usage limit, a
    /// sign-in it needs or, for an ACP provider, an allowance it lacks.
    pub(super) fn observe_visible_limit(&mut self) {
        if !self.visible.load(Ordering::Relaxed) {
            return;
        }
        let provider = self.session.launch.provider;
        let episode = if matches!(provider, Provider::Claude | Provider::Codex) {
            // A failed sign-in is read again too: the account's row says so,
            // and the conversation recovers by itself if it already works.
            let episode: LimitEpisode = self
                .failure_ui
                .active_limit_episode()
                .into_iter()
                .chain(self.auth_error().and(self.failure_ui.active_sign_in()))
                .flatten()
                .collect();
            (!episode.is_empty()).then_some(episode)
        } else if provider.speaks_acp() {
            let attention = self.failure_ui.active_account_attention();
            // Antigravity's chip reads its quota too, which a reached limit
            // has just changed.
            if crate::account::limits_expected(provider) {
                let episode: LimitEpisode = self
                    .failure_ui
                    .active_limit_episode()
                    .into_iter()
                    .chain(attention)
                    .flatten()
                    .collect();
                (!episode.is_empty()).then_some(episode)
            } else {
                attention
            }
        } else {
            return;
        };
        if episode.is_some() && episode != self.visible_limit_episode {
            self.limit_refresh_pending = true;
        }
        self.visible_limit_episode = episode;
    }

    pub(super) fn refresh_failure_previews(&mut self) {
        let keys: Vec<_> = self.failure_ui.expanded.iter().cloned().collect();
        for key in keys {
            self.cache_failure_preview(&key);
        }
    }

    fn failure_source<'a>(&'a self, source: &'a Source) -> Option<&'a str> {
        match source {
            Source::Item(id) => self
                .snapshot
                .items
                .iter()
                .find(|item| &item.id == id)
                .and_then(|item| match &item.content {
                    ItemContent::Text { text, .. } => Some(text.as_str()),
                    ItemContent::Delivery { body, .. } => Some(body.as_str()),
                    ItemContent::Tool { output, .. } => Some(output.as_str()),
                    _ => None,
                }),
            Source::ChildItem(child, id) => self
                .snapshot
                .subagents
                .iter()
                .find(|agent| &agent.id == child)
                .and_then(|agent| agent.items.iter().find(|item| &item.id == id))
                .and_then(|item| match &item.content {
                    ItemContent::Text { text, .. } => Some(text.as_str()),
                    ItemContent::Delivery { body, .. } => Some(body.as_str()),
                    ItemContent::Tool { output, .. } => Some(output.as_str()),
                    _ => None,
                }),
            Source::ChildDetail(id) => self
                .snapshot
                .subagents
                .iter()
                .find(|child| &child.id == id)
                .map(|child| child.detail.as_str()),
            Source::Note(index) => self.failures.get(*index).map(|note| note.text.as_str()),
            Source::Local(raw) => Some(raw),
            Source::Snapshot => self.snapshot.error.as_deref(),
        }
    }

    pub(super) fn failure_preview(&self, key: &str) -> Option<(&str, bool)> {
        self.failure_ui
            .previews
            .get(key)
            .map(|preview| (preview.text.as_str(), preview.omitted))
    }

    pub(super) fn cache_failure_preview(&mut self, key: &str) {
        if self
            .failure_ui
            .previews
            .get(key)
            .is_some_and(|preview| preview.query == self.find)
        {
            return;
        }
        const CAP: usize = 8192;
        let Some(incident) = self
            .failure_ui
            .incidents
            .iter()
            .find(|incident| incident.key == key)
        else {
            return;
        };
        let mut sources = Vec::new();
        for text in distinct_originals(
            self.diagnostic_sources(incident)
                .filter_map(|source| self.failure_source(source)),
        ) {
            let text = beyond_summary(text, &incident.summary);
            if !sources.contains(&text) {
                sources.push(text);
            }
        }
        let matched = self
            .find
            .as_deref()
            .filter(|query| !query.is_empty())
            .and_then(|query| find::Query::prepare(query, &|| true))
            .and_then(|query| {
                sources.iter().enumerate().find_map(|(index, text)| {
                    let (_, at) = query.first(text, &|| true)??;
                    Some((index, at))
                })
            });
        let mut order: Vec<_> = (0..sources.len()).collect();
        if let Some((index, _)) = matched {
            order.remove(index);
            order.insert(0, index);
        }
        let mut preview = String::with_capacity(CAP);
        let mut omitted = false;
        for (position, index) in order.iter().copied().enumerate() {
            let text = sources[index];
            let separator = if preview.is_empty() {
                ""
            } else {
                "\n\n---\n\n"
            };
            if preview.len() + separator.len() >= CAP {
                omitted = true;
                break;
            }
            preview.push_str(separator);
            let mut start = matched
                .filter(|(source, _)| *source == index)
                .map_or(0, |(_, at)| at.saturating_sub(CAP / 4));
            while !text.is_char_boundary(start) {
                start += 1;
            }
            let mut end = (start + CAP.saturating_sub(preview.len())).min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            preview.push_str(&text[start..end]);
            omitted |= start > 0 || end < text.len();
            if preview.len() == CAP {
                omitted |= position + 1 < order.len();
                break;
            }
        }
        self.failure_ui.store_preview(
            key,
            Preview {
                query: self.find.clone(),
                text: preview,
                omitted,
            },
        );
    }

    pub(super) fn reveal_failure_for_find(&mut self, item: &str) -> Option<String> {
        let incident = match self.selected_subagent.as_deref() {
            Some(child) => self
                .failure_ui
                .child_item(child, item)
                .map(|(incident, _)| incident),
            None => self.failure_ui.item(item),
        }?;
        let key = incident.key.clone();
        let anchor = match self.selected_subagent.as_deref() {
            Some(child) => incident.sources.iter().find_map(|source| match source {
                Source::ChildItem(owner, id) if owner == child => Some(id.clone()),
                _ => None,
            }),
            None => incident.first_item.clone(),
        }
        .unwrap_or_else(|| item.to_owned());
        if !self.failure_ui.expanded.contains(&key) {
            self.failure_ui.expanded.edit().insert(key.clone());
            self.failure_ui.find_expanded.insert(key.clone());
        }
        self.cache_failure_preview(&key);
        Some(anchor)
    }

    pub(super) fn restore_failure_find(&mut self) {
        for key in self.failure_ui.find_expanded.drain() {
            if self.failure_ui.expanded.contains(&key) {
                self.failure_ui.expanded.edit().remove(&key);
            }
        }
        self.failure_ui.prune_previews();
        self.refresh_failure_previews();
    }

    pub(super) fn incident_has_child_detail(&self, incident: &Incident, child: &str) -> bool {
        incident
            .sources
            .iter()
            .any(|source| matches!(source, Source::ChildDetail(owner) if owner == child))
    }

    pub(super) fn failure_details(&self, key: &str) -> Option<String> {
        let incident = self
            .failure_ui
            .incidents
            .iter()
            .find(|incident| incident.key == key)?;
        let details = distinct_originals(
            self.diagnostic_sources(incident)
                .filter_map(|source| self.failure_source(source)),
        );
        Some(details.join("\n\n---\n\n"))
    }

    #[cfg(test)]
    pub(super) fn failure_view(&self, incident: &Incident) -> Element<'static, Message> {
        self.failure_notice(incident, None).0
    }

    /// A source may disappear after a successful continuation; a new source or
    /// chat lifetime is never evidence for an earlier reset.
    fn reset_incident_evidence(
        &self,
        incident: &Incident,
    ) -> crate::app::account_ui::resets::LimitIncidents {
        crate::app::account_ui::resets::LimitIncidents(std::collections::BTreeMap::from([(
            format!(
                "{}/{}/{}",
                self.target.card, self.target.generation, incident.key
            ),
            incident.reset_sources.clone(),
        )]))
    }

    pub(in crate::app) fn reset_limit_incidents(
        &self,
    ) -> crate::app::account_ui::resets::LimitIncidents {
        let mut evidence = crate::app::account_ui::resets::LimitIncidents::default();
        for incident in &self.failure_ui.incidents {
            if incident.kind == Some(FailureKind::AccountLimit) {
                evidence.0.extend(self.reset_incident_evidence(incident).0);
            }
        }
        evidence
    }

    /// When `incident` was reported, in Unix milliseconds, where that is
    /// known.
    pub(super) fn incident_at(&self, incident: &Incident) -> Option<u64> {
        incident
            .sources
            .iter()
            .filter_map(|source| {
                let (items, id) = match source {
                    Source::Item(id) => (&self.snapshot.items, id),
                    Source::ChildItem(child, id) => (
                        &self
                            .snapshot
                            .subagents
                            .iter()
                            .find(|agent| &agent.id == child)?
                            .items,
                        id,
                    ),
                    _ => return None,
                };
                items.iter().find(|item| &item.id == id)?.at
            })
            .max()
            .or_else(|| self.snapshot.finished_at.filter(|_| incident.current()))
    }

    /// The usage limit the line above the composer speaks for.
    pub(super) fn limit_told(&self) -> Option<&Incident> {
        self.failure_ui
            .incidents
            .iter()
            .find(|incident| incident.active_recovery && incident.limits())
    }

    /// Whether a reset of its account cleared `incident` since.
    pub(super) fn limit_was_cleared(
        &self,
        incident: &Incident,
        controls: &crate::app::account_ui::resets::Controls,
    ) -> bool {
        controls
            .for_incident(&self.reset_incident_evidence(incident))
            .limit_cleared(&incident.summary)
    }

    /// The resets `incident`'s account can use against it.
    pub(super) fn limit_resets_view(
        &self,
        incident: &Incident,
        controls: &crate::app::account_ui::resets::Controls,
    ) -> Option<Element<'static, Message>> {
        Some(
            controls
                .for_incident(&self.reset_incident_evidence(incident))
                .for_limit(&incident.summary)?
                .on_surface(format!("chat/{}/{}", self.target.card, incident.key))
                .view(),
        )
    }

    /// An incident's notice, and whether it is drawn as a card set apart
    /// from the timeline rather than as one of its lines.
    pub(super) fn failure_notice(
        &self,
        incident: &Incident,
        reset_controls: Option<&crate::app::account_ui::resets::Controls>,
    ) -> (Element<'static, Message>, bool) {
        let reset_controls = reset_controls
            .map(|controls| controls.for_incident(&self.reset_incident_evidence(incident)));
        let cleared = incident.kind == Some(FailureKind::AccountLimit)
            && reset_controls
                .as_ref()
                .is_some_and(|controls| controls.limit_cleared(&incident.summary));
        // What it says of a limit now, rather than when it was reported.
        let calendar = crate::ui_controls::Calendar::now();
        let limit = (incident.limits() && !cleared).then(|| self.limit_words(incident, &calendar));
        let summary = if cleared {
            let label = incident
                .summary
                .split_once(" limit reached")
                .map_or("usage", |(label, _)| label);
            format!("Earlier {label} limit · cleared")
        } else if let Some((said, _)) = &limit {
            said.clone()
        } else {
            incident.headline()
        };
        let current_local_error = incident.sources.iter().any(|source| {
            matches!(source, Source::Local(text) if Some(text.as_ref()) == self.error.as_deref())
        });
        let blocked_start = self.start_blocked.filter(|_| current_local_error);
        // A restore still under way is no failure: one quiet line says so,
        // with the daemon's own words behind it, and the pane reopens by
        // itself when the restore finishes (#3478).
        if blocked_start == Some(blocked_recovery::Reopen::UpdateRecovery)
            && self.update_wait == UpdateWait::Restoring
        {
            return (
                self.notice_line(
                    incident,
                    update_recovery::RESTORING_TITLE.to_owned(),
                    cleared,
                    Line::Restoring,
                ),
                false,
            );
        }
        let failed_reply = self
            .failed_reply_of(incident)
            .filter(|_| blocked_start.is_none());
        if failed_reply.is_none() && !notice_blocks(incident, cleared, blocked_start.is_some()) {
            return (
                self.notice_line(incident, summary, cleared, Line::Incident),
                false,
            );
        }
        let mark = heading_mark(
            incident.kind,
            incident.current() && !cleared,
            blocked_start.is_some(),
        )
        .view();
        let heading = if let Some(reopen) = blocked_start {
            if self.is_draft() {
                reopen.draft_headline().to_owned()
            } else {
                reopen.headline(self.session.launch.provider).into_owned()
            }
        } else {
            summary
        };
        let mut body = Vec::new();
        let mut controls = Vec::new();
        let current_limit = limit.is_some() && incident.current() && blocked_start.is_none();
        if let Some(reason) = incident.reason.as_ref().filter(|_| blocked_start.is_none()) {
            body.push(card_text(reason.clone()));
        }
        if let Some(failed) = failed_reply {
            body.extend(
                self.failed_reply_text(failed, incident.guidance)
                    .map(card_text),
            );
            controls.extend(self.try_again_button(failed));
        } else if !cleared && blocked_start.is_none() {
            let (said, guidance) = limit.as_ref().map_or(
                (incident.summary.as_str(), incident.guidance),
                |(said, guidance)| (said.as_str(), *guidance),
            );
            let guidance = reset_controls.as_ref().map_or_else(
                || guidance.to_owned(),
                |controls| controls.limit_guidance(said, guidance),
            );
            if !guidance.is_empty() {
                body.push(card_text(guidance));
            }
        }
        if incident.kind == Some(FailureKind::NoAllowance) && blocked_start.is_none() {
            controls.push(
                crate::ui_controls::button::secondary("Open Accounts")
                    .on_press(Message::AccountUi(crate::app::account_ui::Action::OpenPane))
                    .into(),
            );
        }
        let mut below = None;
        if current_limit && let Some(offer) = &self.limit_ways.borrow().offer {
            let still_out = !matches!(
                self.limit_resets(
                    &incident.summary,
                    self.incident_at(incident),
                    true,
                    &calendar
                ),
                limit_wait::Resets::Passed
            );
            controls.push(offer.button(self.target, still_out, true));
            controls.extend(offer.cancel(self.target));
            below = offer.list(self.target, true);
        }
        if incident.kind == Some(FailureKind::AccountLimit)
            && let Some(controls) = reset_controls
                .as_ref()
                .and_then(|controls| controls.for_limit(&incident.summary))
        {
            body.push(
                controls
                    .on_surface(format!("chat/{}/{}", self.target.card, incident.key))
                    .view(),
            );
        }
        // What failed a reply is often a sentence the heading already gives.
        let detailed = !incident.explained
            && (failed_reply.is_none() || self.notice_has_details(incident, &incident.summary));
        (
            self.failure_card_below(
                mark,
                heading,
                body,
                controls,
                below,
                detailed.then_some(incident),
            ),
            true,
        )
    }

    /// The one card for a failure that needs the reader: what happened beside
    /// its `mark`, then `body`, what is kept and what to do, then a row with
    /// the card's own `controls`, the main one first, and the Details of
    /// `incident`, which open beneath it.
    pub(super) fn failure_card(
        &self,
        mark: Element<'static, Message>,
        heading: String,
        body: Vec<Element<'static, Message>>,
        controls: Vec<Element<'static, Message>>,
        incident: Option<&Incident>,
    ) -> Element<'static, Message> {
        self.failure_card_below(mark, heading, body, controls, None, incident)
    }

    /// As [`Self::failure_card`], placing an expanded disclosure (such as the
    /// `"Choose another account"` list) directly beneath the `controls` row so
    /// opening it expands downward instead of shifting the button under the
    /// pointer.
    pub(super) fn failure_card_below(
        &self,
        mark: Element<'static, Message>,
        heading: String,
        body: Vec<Element<'static, Message>>,
        mut controls: Vec<Element<'static, Message>>,
        below: Option<Element<'static, Message>>,
        incident: Option<&Incident>,
    ) -> Element<'static, Message> {
        let mut rows = vec![
            widget::row::with_children(vec![
                mark,
                design::transcript(heading).width(Length::Fill).into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Start)
            .into(),
        ];
        rows.extend(body);
        controls.extend(incident.map(|incident| self.diagnostics_toggle(incident)));
        if !controls.is_empty() {
            let controls: Element<'static, Message> = widget::flex_row(controls)
                .spacing(step::GAP_S as u16)
                .into();
            rows.push(match incident {
                Some(incident) => crate::interaction::keyed_list_rows(vec![(
                    self.failure_controls_owner(incident),
                    controls,
                )]),
                None => controls,
            });
        }
        rows.extend(below);
        rows.extend(
            incident.and_then(|incident| self.opened_diagnostics(incident, design::sunken)),
        );
        notice_card(rows)
    }

    fn timeline_notice_mark(&self, incident: &Incident, cleared: bool) -> HeadingMark {
        heading_mark(incident.kind, self.notice_holds(incident, cleared), false)
    }

    /// Whether what a timeline notice says is still so, rather than a record
    /// of what is over. A subagent's own report says so of its limit.
    fn notice_holds(&self, incident: &Incident, cleared: bool) -> bool {
        !cleared
            && match (incident.kind, self.selected_subagent.as_deref()) {
                (Some(FailureKind::AccountLimit), Some(child)) => {
                    incident.live_limit_children.contains(child)
                }
                _ => incident.current(),
            }
    }

    /// Whether a timeline notice has anything to disclose beyond the `summary`
    /// already shown inline: a reason, a shortened child preview, or raw
    /// diagnostic text that differs from `summary`.
    fn notice_has_details(&self, incident: &Incident, summary: &str) -> bool {
        if incident.explained {
            return false;
        }
        if incident.reason.is_some() {
            return true;
        }
        if self.failure_originals_retained(&incident.key).is_some() {
            return true;
        }
        let summary = summary.trim();
        self.diagnostic_sources(incident)
            .filter_map(|source| self.failure_source(source))
            .any(|text| text.trim() != summary)
    }

    /// A notice as a line of the timeline, read in order with the work
    /// around it: its mark, what happened and, where there is something to
    /// do, what. Pressing it shows the details it has.
    fn notice_line(
        &self,
        incident: &Incident,
        summary: String,
        cleared: bool,
        line: Line,
    ) -> Element<'static, Message> {
        let expandable = self.notice_has_details(incident, &summary);
        let open = expandable && self.failure_ui.expanded.contains(&incident.key);
        let said = design::transcript(summary.clone()).width(Length::Fill);
        let mut words: Vec<Element<'static, Message>> = vec![
            // What is over is a record among the others.
            if line == Line::Incident && !self.notice_holds(incident, cleared) {
                said.class(cosmic::theme::Text::Custom(design::muted_text))
            } else {
                said
            }
            .into(),
        ];
        // What to do next is advice for now. Once the conversation no longer
        // reports the failure, the notice is a record of what happened, and
        // advice such as "Try again in a moment" no longer holds.
        let advice = (line == Line::Incident)
            .then(|| notice_advice(incident, cleared))
            .flatten();
        if let Some(advice) = advice {
            words.push(
                design::caption(advice)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .width(Length::Fill)
                    .into(),
            );
        }
        let mut cells = vec![
            match line {
                Line::Incident => self.timeline_notice_mark(incident, cleared).view(),
                Line::Restoring => crate::ui_controls::activity_spinner(
                    f32::from(design::LEADING_ICON_SIZE),
                    design::muted_icon_color,
                ),
            },
            widget::column::with_children(words)
                .spacing(space::XXS)
                .width(Length::Fill)
                .into(),
        ];
        if expandable {
            cells.push(crate::ui_controls::passive_icon(
                if open {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronRight
                },
                design::COMPACT_ICON_SIZE,
            ));
        }
        let line = widget::row::with_children(cells)
            .width(Length::Fill)
            .spacing(step::GAP_S)
            .align_y(Alignment::Start);
        let padding = [step::GAP_XS as u16, step::GAP_S as u16];
        let header = if expandable {
            crate::interaction::a11y_target(
                widget::button::custom(line)
                    .name(match advice {
                        Some(advice) => format!("{summary}. {advice}"),
                        None => summary.clone(),
                    })
                    .description(if open {
                        "Collapse details"
                    } else {
                        "Expand details"
                    })
                    .class(crate::ui_controls::control_style(false, None))
                    .width(Length::Fill)
                    .padding(padding)
                    .on_press(action(Action::ToggleFailure(
                        self.target,
                        incident.key.clone(),
                    ))),
            )
        } else {
            widget::container(line)
                .width(Length::Fill)
                .padding(padding)
                .into()
        };
        let mut rows = vec![header];
        if open {
            let mut details = Vec::new();
            if let Some(reason) = &incident.reason {
                details.push(design::caption(reason.clone()).width(Length::Fill).into());
            }
            if let Some(preview) = self.diagnostic_preview(incident, design::sunken) {
                details.push(
                    widget::container(
                        widget::column::with_children(preview)
                            .spacing(space::S)
                            .width(Length::Fill),
                    )
                    .class(design::surface(
                        Some(design::sunken),
                        [design::RADIUS_M; 4],
                        false,
                    ))
                    .padding([space::S, space::M])
                    .width(Length::Fill)
                    .into(),
                );
            }
            details.push(self.details_copy(incident));
            // Beneath the notice's words, past its mark.
            let indent = step::GAP_S + f32::from(design::LEADING_ICON_SIZE) + step::GAP_S;
            rows.push(
                widget::container(
                    widget::column::with_children(details)
                        .spacing(space::S)
                        .width(Length::Fill),
                )
                .padding(iced::Padding {
                    left: indent,
                    right: step::GAP_S,
                    bottom: step::GAP_XS,
                    top: 0.0,
                })
                .width(Length::Fill)
                .into(),
            );
        }
        let body = widget::column::with_children(rows)
            .width(Length::Fill)
            .into();
        crate::interaction::keyed_list_rows(vec![(self.failure_controls_owner(incident), body)])
    }

    /// The identity a notice's controls are kept under. Detail-only child
    /// failures have no named transcript item around these buttons. A
    /// replacement incident must not inherit a held press and release it into
    /// the replacement's Details or Copy callback.
    fn failure_controls_owner(&self, incident: &Incident) -> [u8; 32] {
        use sha2::Digest;
        let mut owner = sha2::Sha256::new();
        owner.update(b"chat-failure-controls\0");
        owner.update(self.target.card.to_string().as_bytes());
        owner.update(self.target.generation.to_le_bytes());
        owner.update(incident.key.as_bytes());
        owner.finalize().into()
    }

    /// An incident's Copy details action, with what its last copy said.
    fn details_copy(&self, incident: &Incident) -> Element<'static, Message> {
        let unavailable = self.failure_originals_retained(&incident.key) == Some(false);
        let copy = crate::ui_controls::button::quiet("Copy details")
            .outdent()
            .name(format!("Copy original diagnostics for {}", incident.name()))
            .disabled_reason("The full diagnostic was not kept.")
            .on_press_maybe(
                (!unavailable)
                    .then(|| action(Action::CopyFailure(self.target, incident.key.clone()))),
            );
        // What its last copy said, beside it: a copy is the reader's own
        // action, not part of the failure it copies.
        match self.details_copy_state(&incident.key).said() {
            Some(said) => widget::row::with_children(vec![copy.into(), said])
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
            None => copy.into(),
        }
    }

    /// An open incident's diagnostic preview and what it leaves out.
    /// `surface` is the fill it is drawn on, which the scrolling preview
    /// fades into.
    fn diagnostic_preview(
        &self,
        incident: &Incident,
        surface: fn(&cosmic::Theme) -> iced::Color,
    ) -> Option<Vec<Element<'static, Message>>> {
        // Full bytes are resolved only on expansion/copy. The collapsed
        // surface never clones or shapes a provider's request dump.
        let (preview, omitted) = self.failure_preview(&incident.key)?;
        let target = self.target;
        // The preview scrolls between the disclosure's controls and its
        // caption: what passes an edge fades into the surface.
        let mut rows = vec![
            widget::container(crate::interaction::overflow_fade_y(
                widget::scrollable(
                    widget::container(selectable_prose::logical_text(
                        vec![iced::widget::text::Span::new(preview.to_owned())].into(),
                        design::text_caption().into(),
                        iced::Font::MONOSPACE,
                        target,
                        None,
                        selectable_prose::Logical::new(
                            diagnostic_preview_identity(&incident.key),
                            0,
                        ),
                    ))
                    .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                )
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .height(Length::Shrink),
                surface,
            ))
            .max_height(240)
            .into(),
        ];
        let retained = self.failure_originals_retained(&incident.key);
        if omitted || retained.is_some() {
            let caption = if retained == Some(false) {
                "Shortened preview. The full diagnostic was not kept."
            } else {
                "Shortened preview. Copy details copies the full diagnostic."
            };
            rows.push(design::caption(caption).width(Length::Fill).into());
        }
        Some(rows)
    }

    /// A button that opens and closes an incident's
    /// [`Self::opened_diagnostics`], for a card with a row of its own.
    pub(super) fn diagnostics_toggle(&self, incident: &Incident) -> Element<'static, Message> {
        let open = self.failure_ui.expanded.contains(&incident.key);
        crate::ui_controls::button::quiet(if open { "Hide details" } else { "Details" })
            .name(format!(
                "{} technical details for {}",
                if open { "Hide" } else { "Show" },
                incident.name()
            ))
            .keep_room_for(["Details", "Hide details"])
            .on_press(action(Action::ToggleFailure(
                self.target,
                incident.key.clone(),
            )))
            .into()
    }

    /// An incident's diagnostic preview and copy action, once opened.
    pub(super) fn opened_diagnostics(
        &self,
        incident: &Incident,
        surface: fn(&cosmic::Theme) -> iced::Color,
    ) -> Option<Element<'static, Message>> {
        if !self.failure_ui.expanded.contains(&incident.key) {
            return None;
        }
        let mut rows = self
            .diagnostic_preview(incident, surface)
            .unwrap_or_default();
        rows.push(self.details_copy(incident));
        let body: Element<'static, Message> = widget::column::with_children(rows)
            .spacing(space::S)
            .width(Length::Fill)
            .into();
        Some(crate::interaction::keyed_list_rows(vec![(
            self.failure_controls_owner(incident),
            body,
        )]))
    }
}

/// Whether `error` only says how the chat's agent ended.
pub(super) fn says_agent_ended(error: &str) -> bool {
    error.starts_with(chat::failure::PROVIDER_EXITED)
        || error.starts_with(chat::failure::PROVIDER_OUT_OF_MEMORY)
}

/// A line of a [`Runtime::failure_card`]'s body.
pub(super) fn card_text(text: String) -> Element<'static, Message> {
    design::caption(text).width(Length::Fill).into()
}

/// A notice set apart from the timeline, holding `rows`.
pub(super) fn notice_card(rows: Vec<Element<'static, Message>>) -> Element<'static, Message> {
    widget::container(
        widget::column::with_children(rows)
            .spacing(space::S)
            .width(Length::Fill),
    )
    .class(design::surface(
        Some(design::sunken),
        [design::RADIUS_M; 4],
        false,
    ))
    .padding([space::S, space::M])
    .width(Length::Fill)
    .max_width(design::READABLE_MEASURE)
    .into()
}

/// What a notice drawn as a line of the timeline speaks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Line {
    /// Something that happened in the conversation, under its own mark and
    /// with its advice while it holds.
    Incident,
    /// A start refused while the daemon still reopens conversations after an
    /// update: work under way rather than a failure, which asks nothing of
    /// the reader.
    Restoring,
}

/// What a timeline notice says to do next, beneath what happened. Advice
/// holds only while the conversation reports the failure; a stopped
/// command's says what already happened, so it holds as long as the notice.
fn notice_advice(incident: &Incident, cleared: bool) -> Option<&'static str> {
    (!cleared
        && (incident.current() || incident.kind == Some(FailureKind::CommandOutOfMemory))
        && !incident.guidance.is_empty())
    .then_some(incident.guidance)
}

/// Whether a notice is drawn as a card, set apart from the timeline, rather
/// than as one of its lines: only while what it reports blocks the reader
/// and the notice holds what they can do about it, such as a usage limit's
/// resets or an account to open. Everything else happened in the
/// conversation and reads in order with it; the composer keeps its own
/// controls, such as Retry, Resume or Sign in. What ended the last reply is a
/// card too, since it holds Try again (see [`Runtime::failed_reply_of`]).
fn notice_blocks(incident: &Incident, cleared: bool, blocked_start: bool) -> bool {
    blocked_start
        || (incident.current()
            && !cleared
            && matches!(
                incident.kind,
                Some(FailureKind::NoAllowance | FailureKind::AccountLimit)
            ))
}

/// The glyph at the head of a failure notice. A usage limit waits on a
/// reset or another account rather than on a fix, so it takes the mark every
/// other surface gives that state, in its tone, while it `holds`. One that
/// has cleared or lapsed asks nothing of the reader and keeps the glyph
/// muted; a notice speaking for a blocked start instead keeps the caution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeadingMark {
    State(crate::sidebar::AttentionState),
    Muted(Icon),
}

impl HeadingMark {
    fn view(self) -> Element<'static, Message> {
        match self {
            Self::State(state) => crate::sidebar::attention_mark(state, design::LEADING_ICON_SIZE),
            Self::Muted(icon) => crate::ui_controls::passive_icon(icon, design::LEADING_ICON_SIZE),
        }
    }
}

fn heading_mark(kind: Option<FailureKind>, holds: bool, blocked_start: bool) -> HeadingMark {
    match kind {
        Some(FailureKind::AccountLimit) if !blocked_start => {
            if holds {
                HeadingMark::State(crate::sidebar::AttentionState::Limited)
            } else {
                HeadingMark::Muted(Icon::UsageLimit)
            }
        }
        _ => HeadingMark::Muted(Icon::Warning),
    }
}

#[cfg(test)]
mod tests;
