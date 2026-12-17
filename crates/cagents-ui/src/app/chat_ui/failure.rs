//! Presentation-only incidents. Sources remain in the original snapshot/history.
use super::*;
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
    pub active_recovery: bool,
}

impl Incident {
    /// Whether the failure still holds: the conversation reports it now,
    /// rather than only its transcript recording that it happened.
    pub(super) fn current(&self) -> bool {
        self.sources
            .iter()
            .any(|source| matches!(source, Source::Snapshot | Source::Local(_)))
    }
}

#[derive(Clone)]
struct Metadata {
    key: String,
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
fn provider_item_text(provider: Provider, item: &chat::Item) -> Option<&str> {
    match &item.content {
        _ if chat::failure::provider_error_text(provider, item).is_some() => {
            chat::failure::provider_error_text(provider, item)
        }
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
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(text.as_bytes()))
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
    fn metadata(
        provider: Provider,
        text: &str,
        known_only: bool,
        context: &str,
    ) -> Option<Metadata> {
        if text.trim().is_empty() {
            return None;
        }
        let (key, summary, guidance, kind, reason, explained) =
            if chat::failure::account_switch_refusal_reason(text).is_some() {
                // Before any provider wording: the daemon's reason after the
                // summary is not a provider's report, and is kept for Details.
                (
                    diagnostic_key(text),
                    chat::failure::ACCOUNT_SWITCH_REFUSED.to_owned(),
                    chat::failure::ACCOUNT_SWITCH_REFUSED_ACTION,
                    None,
                    None,
                    false,
                )
            } else if let Some(failure) = Failure::parse(provider, text) {
                (
                    diagnostic_key(failure.key.as_ref()),
                    failure.summary,
                    failure.action,
                    Some(failure.kind),
                    failure.reason.map(reason_line),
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
            // may carry the code that does.
            if incident.kind.is_none() && meta.kind.is_some() {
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
            && old_context == context
        {
            return Some(meta.clone());
        }
        Self::metadata(
            runtime.session.launch.provider,
            provider_item_text(runtime.session.launch.provider, item)?,
            false,
            context,
        )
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
            .map(|incident| (incident.key.clone(), None))
            .collect::<Vec<_>>();
        (!episode.is_empty()).then_some(episode)
    }

    pub(super) fn active_account_limit(&self) -> bool {
        self.incidents
            .iter()
            .any(|incident| incident.kind == Some(FailureKind::AccountLimit) && incident.current())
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
        let mut user_carriers = HashMap::new();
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
            for item in &runtime.snapshot.items {
                if item.role == chat::Role::User
                    && !matches!(item.content, ItemContent::Delivery { .. })
                {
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
            let causes = Self::carrier_causes(
                runtime,
                &child.items,
                |item| Source::ChildItem(child.id.clone(), item.id.clone()),
                item_context,
            );
            let mut latest = None;
            for item in &child.items {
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
                    || (child.items.last().is_some_and(|last| last.id == *id)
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
                (detail_failure.is_none() && child.items.last().is_some_and(|last| last.id == *id))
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
        // ended when it was first reported.
        let local_after =
            runtime
                .error
                .as_deref()
                .map(|error| match &runtime.failure_ui.local_after {
                    Some((pinned, after)) if **pinned == *error => (pinned.clone(), after.clone()),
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
            .map(|note| match note.message.as_deref() {
                Some(id) => contexts
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| prompt_scope(provider, id)),
                None => String::new(),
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
        let recovering = runtime.auth_error().is_some();
        for incident in &mut state.incidents {
            incident.live_limit_children =
                live_child_limits.remove(&incident.key).unwrap_or_default();
            incident.active_recovery = recovering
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
                                    "Original diagnostic unavailable: it is no longer retained"
                                        .into(),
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
    /// reports something the account's chip should show: a usage limit, or
    /// for an ACP provider, a sign-in it needs or an allowance it lacks.
    pub(super) fn observe_visible_limit(&mut self) {
        if !self.visible.load(Ordering::Relaxed) {
            return;
        }
        let provider = self.session.launch.provider;
        let episode = if matches!(provider, Provider::Claude | Provider::Codex) {
            self.failure_ui.active_limit_episode()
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
            .and_then(|query| {
                sources.iter().enumerate().find_map(|(index, text)| {
                    find::highlights(text, query)
                        .ranges
                        .first()
                        .map(|range| (index, range.start))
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
        let summary = if cleared {
            let label = incident
                .summary
                .split_once(" limit reached")
                .map_or("usage", |(label, _)| label);
            format!("Earlier {label} limit · cleared")
        } else {
            incident.summary.clone()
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
        if !notice_blocks(incident, cleared, blocked_start.is_some()) {
            return (
                self.notice_line(incident, summary, cleared, Line::Incident),
                false,
            );
        }
        let mut rows = vec![
            widget::row::with_children(vec![
                heading_mark(
                    incident.kind,
                    incident.current() && !cleared,
                    blocked_start.is_some(),
                )
                .view(),
                design::transcript(if let Some(reopen) = blocked_start {
                    if self.is_draft() {
                        reopen.draft_headline()
                    } else {
                        reopen.headline()
                    }
                    .to_owned()
                } else {
                    summary
                })
                .width(Length::Fill)
                .into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Start)
            .into(),
        ];
        if let Some(reason) = incident.reason.as_ref().filter(|_| blocked_start.is_none()) {
            rows.push(design::caption(reason.clone()).width(Length::Fill).into());
        }
        if !cleared && blocked_start.is_none() {
            let guidance = reset_controls.as_ref().map_or_else(
                || incident.guidance.to_owned(),
                |controls| controls.limit_guidance(&incident.summary, incident.guidance),
            );
            if !guidance.is_empty() {
                rows.push(design::caption(guidance).width(Length::Fill).into());
            }
        }
        if incident.kind == Some(FailureKind::NoAllowance) && blocked_start.is_none() {
            rows.push(
                crate::ui_controls::button::secondary("Open accounts")
                    .on_press(Message::AccountUi(crate::app::account_ui::Action::OpenPane))
                    .into(),
            );
        }
        if incident.kind == Some(FailureKind::AccountLimit)
            && let Some(controls) = reset_controls
                .as_ref()
                .and_then(|controls| controls.for_limit(&incident.summary))
        {
            rows.push(
                controls
                    .on_surface(format!("chat/{}/{}", self.target.card, incident.key))
                    .view(),
            );
        }
        if !incident.explained {
            rows.push(self.failure_diagnostics(incident, design::sunken));
        }
        let card = widget::container(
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
        .into();
        (card, true)
    }

    fn timeline_notice_mark(&self, incident: &Incident, cleared: bool) -> HeadingMark {
        let current = match (incident.kind, self.selected_subagent.as_deref()) {
            (Some(FailureKind::AccountLimit), Some(child)) => {
                incident.live_limit_children.contains(child)
            }
            _ => incident.current(),
        };
        heading_mark(incident.kind, !cleared && current, false)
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
        let mut words: Vec<Element<'static, Message>> = vec![
            design::transcript(summary.clone())
                .width(Length::Fill)
                .into(),
        ];
        // What to do next is advice for now. Once the conversation no longer
        // reports the failure, the notice is a record of what happened, and
        // advice such as "Try again in a moment" no longer holds.
        let advice = (line == Line::Incident
            && !cleared
            && incident.current()
            && !incident.guidance.is_empty())
        .then_some(incident.guidance);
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
            details.push(self.details_copy(incident));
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
        let copy = crate::ui_controls::button::quiet("Copy details")
            .name(format!(
                "Copy original diagnostics for {}",
                incident.summary
            ))
            .on_press(action(Action::CopyFailure(
                self.target,
                incident.key.clone(),
            )));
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
                        design::TEXT_CAPTION.into(),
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
        if let Some(available) = retained {
            let caption = if !available {
                "Shortened preview. The full diagnostic is no longer available to copy."
            } else {
                "Shortened preview. Copy details copies the full diagnostic."
            };
            rows.push(design::caption(caption).width(Length::Fill).into());
        } else if omitted {
            rows.push(design::caption("Diagnostic preview is limited to 8 KiB. Copy details includes the complete originals.").width(Length::Fill).into());
        }
        Some(rows)
    }

    /// An incident's disclosure, copy action and, when expanded, its
    /// diagnostic preview. `surface` is the fill it is drawn on, which the
    /// scrolling preview fades into.
    pub(super) fn failure_diagnostics(
        &self,
        incident: &Incident,
        surface: fn(&cosmic::Theme) -> iced::Color,
    ) -> Element<'static, Message> {
        let target = self.target;
        let open = self.failure_ui.expanded.contains(&incident.key);
        let mut rows = Vec::new();
        // The notice's heading already marks the failure; a second failure
        // glyph here would read as another problem.
        rows.push(disclosure::row(
            if open { "Hide details" } else { "Details" }.to_owned(),
            format!(
                "{} technical details for {}",
                if open { "Hide" } else { "Show" },
                incident.summary
            ),
            Icon::Info,
            None,
            None,
            Some(open),
            Some(Action::ToggleFailure(target, incident.key.clone())),
        ));
        rows.push(self.details_copy(incident));
        if open && let Some(preview) = self.diagnostic_preview(incident, surface) {
            rows.extend(preview);
        }
        let body: Element<'static, Message> = widget::column::with_children(rows)
            .spacing(space::S)
            .width(Length::Fill)
            .into();
        crate::interaction::keyed_list_rows(vec![(self.failure_controls_owner(incident), body)])
    }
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

/// Whether a notice is drawn as a card, set apart from the timeline, rather
/// than as one of its lines: only while what it reports blocks the reader
/// and the notice holds what they can do about it, such as a usage limit's
/// resets or an account to open. Everything else happened in the
/// conversation and reads in order with it; the composer keeps its own
/// controls, such as Retry, Resume or Sign in.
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
mod tests {
    use super::*;
    use crate::app::chat_ui::tests::{live_runtime, publish_runtime};

    /// A usage limit's notice carries the limit's own mark, as the status
    /// line, sidebar and inspector do, in their tone only while it holds;
    /// other failures keep the caution.
    #[test]
    fn a_usage_limit_notice_is_headed_by_the_limits_mark() {
        use crate::sidebar::AttentionState;
        assert_eq!(
            heading_mark(Some(FailureKind::AccountLimit), true, false),
            HeadingMark::State(AttentionState::Limited)
        );
        assert_eq!(AttentionState::Limited.glyph(), Some(Icon::UsageLimit));
        // Cleared, or only recorded in the transcript, it asks nothing.
        assert_eq!(
            heading_mark(Some(FailureKind::AccountLimit), false, false),
            HeadingMark::Muted(Icon::UsageLimit)
        );
        assert_eq!(
            heading_mark(Some(FailureKind::AccountLimit), true, true),
            HeadingMark::Muted(Icon::Warning)
        );
        for kind in [None, Some(FailureKind::NoAllowance)] {
            assert_eq!(
                heading_mark(kind, true, false),
                HeadingMark::Muted(Icon::Warning)
            );
        }
    }

    #[test]
    fn a_child_usage_limit_mark_follows_its_own_report() {
        use crate::sidebar::AttentionState;
        let provider = Provider::Claude;
        let limit = "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)";
        let (mut runtime, handle) = live_runtime(provider, Vec::new());
        let mut child = chat::Subagent {
            id: "worker".into(),
            kind: "Review".into(),
            description: "Review the checkout".into(),
            model: None,
            status: chat::ToolStatus::Running,
            waiting: false,
            detail: limit.into(),
            background: true,
            items: vec![Arc::new(provider_error(provider, "worker-limit:0", limit))],
        };
        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot.subagents = vec![child.clone()];
        });
        assert!(!runtime.failure_ui.active_account_limit());
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        let key = runtime.failure_ui.incidents[0].key.clone();
        // The live report adds no evidence of its own, so a later publication
        // keeps a confirmed reset for this incident.
        let evidence = runtime.failure_ui.incidents[0].reset_sources.clone();
        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot.subagents = vec![child.clone()];
        });
        assert_eq!(runtime.failure_ui.incidents[0].reset_sources, evidence);
        let muted = HeadingMark::Muted(Icon::UsageLimit);
        assert_eq!(
            runtime.timeline_notice_mark(&runtime.failure_ui.incidents[0], false),
            muted
        );
        runtime.selected_subagent = Some(child.id.clone());
        assert_eq!(
            runtime.timeline_notice_mark(&runtime.failure_ui.incidents[0], false),
            HeadingMark::State(AttentionState::Limited)
        );
        assert_eq!(
            runtime.timeline_notice_mark(&runtime.failure_ui.incidents[0], true),
            muted
        );

        child.status = chat::ToolStatus::Failed;
        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot.subagents = vec![child.clone()];
        });
        assert_eq!(
            runtime.timeline_notice_mark(&runtime.failure_ui.incidents[0], false),
            muted
        );

        child.status = chat::ToolStatus::Running;
        child.detail.clear();
        publish_runtime(&mut runtime, &handle, |snapshot| {
            snapshot.subagents = vec![child];
        });
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        assert_eq!(runtime.failure_ui.incidents[0].key, key);
        assert_eq!(
            runtime.timeline_notice_mark(&runtime.failure_ui.incidents[0], false),
            muted
        );
    }

    #[test]
    fn siblings_with_the_same_limit_keep_independent_activity_marks() {
        use crate::sidebar::AttentionState;
        let provider = Provider::Claude;
        let limit = "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)";
        let (mut runtime, handle) = live_runtime(
            provider,
            vec![text("prompt:0", chat::Role::User, "Review the checkout")],
        );
        publish_runtime(&mut runtime, &handle, |snapshot| {
            for (id, status) in [
                ("waiting-child", chat::ToolStatus::Running),
                ("ended-child", chat::ToolStatus::Failed),
            ] {
                let mut call = text(id, chat::Role::Assistant, "");
                call.content = ItemContent::Tool {
                    name: "Agent".into(),
                    input: "Review the checkout".into(),
                    output: String::new(),
                    status,
                };
                snapshot.items.push(Arc::new(call));
                snapshot.subagents.push(chat::Subagent {
                    id: id.into(),
                    kind: "Review".into(),
                    description: "Review the checkout".into(),
                    model: None,
                    status,
                    waiting: status == chat::ToolStatus::Running,
                    detail: limit.into(),
                    background: true,
                    items: Vec::new(),
                });
            }
        });
        let incident = &runtime.failure_ui.incidents[0];
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        assert!(runtime.incident_has_child_detail(incident, "waiting-child"));
        assert!(runtime.incident_has_child_detail(incident, "ended-child"));
        assert_eq!(
            runtime.timeline_notice_mark(incident, false),
            HeadingMark::Muted(Icon::UsageLimit)
        );

        runtime.selected_subagent = Some("waiting-child".into());
        assert_eq!(
            runtime.timeline_notice_mark(incident, false),
            HeadingMark::State(AttentionState::Limited)
        );
        runtime.selected_subagent = Some("ended-child".into());
        assert_eq!(
            runtime.timeline_notice_mark(incident, false),
            HeadingMark::Muted(Icon::UsageLimit)
        );
    }

    /// A provider's reason stays one readable line beside the summary.
    #[test]
    fn a_provider_s_reason_is_one_bounded_line() {
        assert_eq!(
            reason_line("  402 Payment Required\nrequest id 7 "),
            "402 Payment Required"
        );
        let long = "x".repeat(400);
        let line = reason_line(&long);
        assert_eq!(line.chars().count(), 280);
        assert!(line.ends_with('…'));
        assert_eq!(reason_line(&"y".repeat(280)), "y".repeat(280));
    }

    #[test]
    fn details_leave_out_the_summary_the_notice_already_shows() {
        let reason = "Alternate account has divergent conversation history";
        let refused = chat::failure::account_switch_refused(reason);
        let meta = State::metadata(Provider::Codex, &refused, false, "").unwrap();
        assert_eq!(beyond_summary(&refused, &meta.summary), reason);
        // A report that only begins with the summary's words, or has nothing
        // beyond it, is shown whole.
        for text in [
            "Headline\nsame paragraph",
            "Headline continues",
            "Headline\n\n  ",
        ] {
            assert_eq!(beyond_summary(text, "Headline"), text);
        }
        assert_eq!(beyond_summary("Headline\n\nrest", "Headline"), "rest");
    }

    fn text(id: &str, role: chat::Role, body: &str) -> chat::Item {
        chat::Item {
            id: id.into(),
            role,
            at: None,
            started_at: None,
            content: ItemContent::Text {
                text: body.into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
        }
    }

    fn image(id: &str) -> chat::Item {
        chat::Item {
            id: id.into(),
            role: chat::Role::User,
            at: None,
            started_at: None,
            content: ItemContent::Image {
                path: String::new(),
                description: "Synthetic image".into(),
                reference: None,
            },
        }
    }

    fn provider_error(provider: Provider, id: &str, body: &str) -> chat::Item {
        let mut item = text(id, chat::Role::System, body);
        assert!(chat::failure::mark_provider_error(provider, &mut item));
        item
    }

    #[test]
    fn a_delivery_outcome_notice_shows_its_own_next_step_once() {
        let outcome = State::metadata(
            Provider::Claude,
            chat::failure::delivery::UNACKNOWLEDGED_INPUT,
            false,
            "",
        )
        .unwrap();
        assert_eq!(outcome.summary, "Claude hasn't confirmed this yet.");
        assert_eq!(
            outcome.guidance,
            "It may still go through, so check the conversation before trying again."
        );
        // An outcome is recognised only by its whole text, so the notice's
        // summary and next step are everything its details would show: they
        // are not offered again, for Claude's own outcomes as for a refused
        // account switch.
        for text in [
            chat::failure::delivery::UNACKNOWLEDGED_INPUT,
            chat::failure::delivery::UNSETTLED_INPUT,
            chat::failure::delivery::ACCOUNT_SWITCH_BUSY,
        ] {
            let outcome = State::metadata(Provider::Claude, text, false, "").unwrap();
            assert!(outcome.explained, "{text}");
            assert_eq!(
                format!("{} {}", outcome.summary, outcome.guidance),
                text,
                "the notice shows the whole original"
            );
        }
        // Other unrecognised failures keep the general guidance and their
        // details, and a filter for known failures still drops them.
        let other = State::metadata(Provider::Claude, "Something else broke", false, "").unwrap();
        // Nothing is known about what to do, so the notice says only what
        // happened.
        assert_eq!(other.guidance, "");
        assert!(!other.explained);
        // An outcome quoted inside a longer report is not the outcome, so the
        // report keeps its details.
        let quoted = format!("Proxy said: {}", chat::failure::delivery::UNSETTLED_INPUT);
        assert!(
            !State::metadata(Provider::Claude, &quoted, false, "")
                .unwrap()
                .explained
        );
        assert!(State::metadata(Provider::Claude, "Something else broke", true, "").is_none());
    }

    /// The content-part ID a provider's decoder assigns to one message.
    fn part(provider: Provider, message: &str, index: usize) -> String {
        match provider {
            Provider::Codex => format!("{message}/input/{index}"),
            Provider::Claude | Provider::Omp => format!("{message}:{index}"),
            Provider::Antigravity | Provider::Muse => unreachable!("no native chat decodes them"),
        }
    }

    fn delivery(id: &str, summary: &str) -> chat::Item {
        let mut item = text(id, chat::Role::User, "");
        item.content = ItemContent::Delivery {
            kind: chat::DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: summary.into(),
            body: String::new(),
        };
        item
    }

    fn tool(id: &str) -> chat::Item {
        let mut item = text(id, chat::Role::Assistant, "");
        item.content = ItemContent::Tool {
            name: "Bash".into(),
            input: "ls".into(),
            output: String::new(),
            status: chat::ToolStatus::Succeeded,
        };
        item
    }

    fn publish_error(runtime: &mut Runtime, handle: &ClientHandle, error: &str) {
        publish_runtime(runtime, handle, |next| next.error = Some(error.into()));
    }

    /// Whether the incident's notice is part of the visible transcript.
    fn notice_visible(runtime: &mut Runtime, key: &str) -> bool {
        runtime.failure_ui.expanded.edit().insert(key.to_owned());
        runtime.cache_failure_preview(key);
        runtime
            .selection_document()
            .0
            .text(diagnostic_preview_identity(key))
            .is_some()
    }

    /// Claude reports an API error twice: as the marked assistant message
    /// and as the adapter's report of its code. The reader sees one notice,
    /// titled by what the provider said rather than by its envelope or code,
    /// and its details hold the original once.
    #[test]
    fn an_api_error_and_its_report_are_one_notice_in_the_providers_words() {
        let said = "API Error: Opus 5.5's safeguards flagged this session \
            (https://policy.example.test/usage). You may be seeing this for the first time.\n\n\
            Try rephrasing the request in a new session or change your model.\n\n\
            Request ID: req_fixture";
        let report = chat::failure::claude_error_report("invalid_request", said);
        let (mut runtime, handle) = live_runtime(
            Provider::Claude,
            vec![
                text("prompt-1", chat::Role::User, "Fixture question"),
                provider_error(Provider::Claude, "msg_fixture:0", said),
            ],
        );
        publish_error(&mut runtime, &handle, &report);
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        let incident = &runtime.failure_ui.incidents[0];
        assert_eq!(
            incident.summary,
            "Opus 5.5's safeguards flagged this session."
        );
        let key = incident.key.clone();
        assert_eq!(
            runtime.failure_details(&key).as_deref(),
            Some(report.as_str())
        );
        runtime.failure_ui.expanded.edit().insert(key.clone());
        runtime.cache_failure_preview(&key);
        assert_eq!(
            runtime.failure_preview(&key),
            Some((report.as_str(), false))
        );
    }

    /// When only the report's code says what failed, the one notice says it.
    #[test]
    fn an_api_error_reads_as_what_its_reported_code_says() {
        let said = "API Error: Request rejected · temporary issue";
        let (mut runtime, handle) = live_runtime(
            Provider::Claude,
            vec![
                text("prompt-1", chat::Role::User, "Fixture question"),
                provider_error(Provider::Claude, "msg_fixture:0", said),
            ],
        );
        assert_eq!(runtime.failure_ui.incidents[0].kind, None);
        publish_error(
            &mut runtime,
            &handle,
            &chat::failure::claude_error_report("rate_limit", said),
        );
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        let incident = &runtime.failure_ui.incidents[0];
        assert_eq!(incident.kind, Some(FailureKind::AccountLimit));
        assert_eq!(incident.summary, "Claude usage limit reached");
    }

    #[test]
    fn reset_evidence_rejects_a_new_rejection_without_any_usage_update() {
        let raw = "You've hit your Fable limit · resets 9pm (UTC)";
        let (mut runtime, handle) = live_runtime(
            Provider::Claude,
            vec![
                text("prompt-1", chat::Role::User, "Fixture question"),
                provider_error(Provider::Claude, "failure-1", raw),
            ],
        );
        runtime.refresh_failure_ui();
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        assert_eq!(
            runtime.failure_ui.incidents[0].kind,
            Some(FailureKind::AccountLimit)
        );
        let original_summary = runtime.failure_ui.incidents[0].summary.clone();
        let original = runtime.reset_limit_incidents();
        assert!(
            !original.0.is_empty(),
            "fixture must classify a real limit incident"
        );
        assert!(original.contains(&runtime.reset_limit_incidents()));
        publish_runtime(&mut runtime, &handle, |next| {
            next.items
                .push(Arc::new(text("prompt-2", chat::Role::User, "Continue")));
            next.items
                .push(Arc::new(provider_error(Provider::Claude, "failure-2", raw)));
        });
        assert_eq!(runtime.failure_ui.incidents.len(), 2);
        assert!(runtime.failure_ui.incidents.iter().all(|incident| {
            incident.kind == Some(FailureKind::AccountLimit) && incident.summary == original_summary
        }));
        let current = runtime.reset_limit_incidents();
        assert!(current.0.keys().any(|key| !original.0.contains_key(key)));
        assert!(
            !original.contains(&current),
            "same summary in a later turn is a new occurrence"
        );
    }

    #[test]
    fn one_limit_response_streams_once_but_a_new_request_in_the_same_prompt_is_observed() {
        let raw = "You've hit your Fable limit · resets 9pm (UTC)";
        let (mut runtime, handle) = live_runtime(
            Provider::Claude,
            vec![
                text("prompt", chat::Role::User, "Fixture question"),
                provider_error(Provider::Claude, "response-a:0", raw),
            ],
        );
        runtime.refresh_failure_ui();
        let first = runtime.failure_ui.limit_occurrence;
        publish_runtime(&mut runtime, &handle, |next| {
            next.items.push(Arc::new(provider_error(
                Provider::Claude,
                "response-a:1",
                raw,
            )));
        });
        assert_eq!(
            runtime.failure_ui.limit_occurrence, first,
            "streamed fragments share one request"
        );
        publish_runtime(&mut runtime, &handle, |next| {
            next.items.push(Arc::new(provider_error(
                Provider::Claude,
                "response-b:0",
                raw,
            )));
        });
        assert_eq!(
            runtime.failure_ui.incidents.len(),
            1,
            "same prompt keeps one historical card"
        );
        assert_eq!(
            runtime.failure_ui.limit_occurrence,
            first + 1,
            "a new rejected request still refreshes inventory"
        );
    }

    #[test]
    fn diagnostic_disclosure_keeps_copy_action_and_focus_when_expanded() {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree, operation::Focusable},
        };
        use iced_accessibility::accesskit::Role;

        struct Focus {
            first: bool,
            controls: Vec<bool>,
        }
        impl Operation for Focus {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                _: Option<&widget::Id>,
                _: iced::Rectangle,
                state: &mut dyn Focusable,
            ) {
                if self.first && self.controls.is_empty() {
                    state.focus();
                }
                self.controls.push(state.is_focused());
            }
        }

        let (mut runtime, _handle) = live_runtime(Provider::Claude, Vec::new());
        let incident = Incident {
            key: "fixture-failure".into(),
            summary: "The command failed".into(),
            guidance: "",
            kind: None,
            reason: None,
            explained: false,
            sources: Vec::new(),
            reset_sources: Default::default(),
            first_item: None,
            anchor: None,
            at: None,
            child_scope: None,
            live_limit_children: Default::default(),
            active_recovery: false,
        };
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(
            runtime
                .failure_diagnostics(&incident, design::sunken)
                .as_widget(),
        );
        for (index, open) in [false, true, false].into_iter().enumerate() {
            if open {
                runtime
                    .failure_ui
                    .expanded
                    .edit()
                    .insert(incident.key.clone());
            } else {
                runtime.failure_ui.expanded.edit().remove(&incident.key);
            }
            let mut element = runtime.failure_diagnostics(&incident, design::sunken);
            tree.diff(element.as_widget_mut());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(240.0, 800.0)),
            );
            let layout = Layout::new(&node);
            let accessible =
                element
                    .as_widget()
                    .a11y_nodes(layout, &tree, iced::mouse::Cursor::Unavailable);
            let buttons = accessible
                .root()
                .iter()
                .chain(accessible.children())
                .filter(|node| node.node().role() == Role::Button)
                .collect::<Vec<_>>();
            assert_eq!(buttons.len(), 2);
            assert_eq!(
                buttons[0].node().label(),
                Some(if open {
                    "Hide technical details for The command failed"
                } else {
                    "Show technical details for The command failed"
                })
            );
            assert_eq!(
                buttons[1].node().label(),
                Some("Copy original diagnostics for The command failed")
            );
            let mut focus = Focus {
                first: index == 0,
                controls: Vec::new(),
            };
            element
                .as_widget_mut()
                .operate(&mut tree, layout, &renderer, &mut focus);
            assert_eq!(focus.controls, [true, false]);
        }
    }

    #[test]
    fn multipart_prompt_failure_shows_one_notice() {
        let raw = "Failed to authenticate: OAuth session expired and could not be refreshed";
        let message = "11111111-1111-4111-8111-111111111111";
        for provider in [Provider::Claude, Provider::Codex, Provider::Omp] {
            let mut items = vec![text(
                &part(provider, message, 0),
                chat::Role::User,
                "Inspect these images",
            )];
            items.extend((1..=8).map(|index| image(&part(provider, message, index))));
            let (mut runtime, handle) = live_runtime(provider, items);
            publish_error(&mut runtime, &handle, raw);

            // The retained note (first part) and the current error (scoped by
            // the last image part) must resolve to the same message.
            assert_eq!(runtime.failures.len(), 1);
            assert_eq!(
                runtime.failure_ui.incidents.len(),
                1,
                "one notice per message, not per content part: {provider:?}"
            );
            let incident = &runtime.failure_ui.incidents[0];
            assert_eq!(
                incident.anchor.as_deref(),
                Some(part(provider, message, 0).as_str()),
                "drawn after the prompt's only group"
            );
            let key = incident.key.clone();
            assert_eq!(runtime.failure_details(&key).as_deref(), Some(raw));
            assert!(notice_visible(&mut runtime, &key));

            let revision = runtime.failure_ui.revision;
            runtime.refresh();
            assert_eq!(runtime.failure_ui.revision, revision);
        }
    }

    /// The rows of `runtime`'s only exchange each notice follows, and how
    /// many rows the exchange draws.
    fn notice_rows(runtime: &Runtime) -> (Vec<usize>, usize) {
        assert_eq!(runtime.turns.len(), 1);
        let turn = &runtime.turns[0];
        let rows = runtime.turn_row_count(turn);
        let placed = runtime
            .placed_turn_notices(turn)
            .into_iter()
            .map(|(before, _)| before)
            .collect();
        (placed, rows)
    }

    /// A command the system stops while the agent works on is reported where
    /// it happened: the work and the answer that follow are drawn after the
    /// notice, rather than the notice trailing the exchange above the
    /// composer.
    #[test]
    fn a_notice_mid_exchange_stays_where_it_happened() {
        let provider = Provider::Claude;
        let (mut runtime, handle) = live_runtime(
            provider,
            vec![
                text("ask:0", chat::Role::User, "Build it"),
                tool("first-tool"),
            ],
        );
        let report = format!(
            "{} systemd-oomd ended it; the agent is still running.",
            chat::failure::COMMAND_OUT_OF_MEMORY
        );
        publish_error(&mut runtime, &handle, &report);
        publish_runtime(&mut runtime, &handle, |next| {
            next.items.push(Arc::new(tool("second-tool")));
            next.items.push(Arc::new(text(
                "answer",
                chat::Role::Assistant,
                "Built it on the second try.",
            )));
        });
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        let incident = &runtime.failure_ui.incidents[0];
        assert_eq!(
            incident.anchor.as_deref(),
            Some(runtime.turns[0].key.as_str())
        );
        assert_eq!(incident.at, Some(1), "at the command that was running");
        assert_eq!(
            incident.summary,
            "A command failed because the computer ran out of memory"
        );
        // The prompt and the steps come before it; the answer after.
        assert_eq!(notice_rows(&runtime), (vec![2], 3));
    }

    /// Selecting the conversation reads a notice where it is drawn. A
    /// subagent's provider failure among the steps is drawn before the strip,
    /// which starts at the first step that is not a notice, so its details
    /// come between the prompt and the answer, ahead of the steps.
    #[test]
    fn selection_reads_a_notice_where_it_is_drawn() {
        let provider = Provider::Claude;
        let (mut runtime, handle) = live_runtime(
            provider,
            vec![
                text("ask:0", chat::Role::User, "Build it"),
                // A subagent whose provider failed: a step that is drawn
                // as a notice.
                {
                    let mut failed = tool("failed-agent");
                    failed.content = ItemContent::Tool {
                        name: "Agent".into(),
                        input: "{}".into(),
                        output: "Agent terminated early due to an API error: You've hit your \
                                 weekly limit · resets Nov 8, 8am (America/Vancouver)"
                            .into(),
                        status: chat::ToolStatus::Failed,
                    };
                    failed
                },
                tool("later-tool"),
                text("answer", chat::Role::Assistant, "Built it."),
            ],
        );
        // Selection reads what is prepared to be drawn.
        runtime.show(true);
        publish_runtime(&mut runtime, &handle, |next| next.generation += 1);
        crate::app::chat_ui::preparation::drain_fixture(&mut runtime);
        let key = runtime.failure_ui.incidents[0].key.clone();
        runtime.failure_ui.expanded.edit().insert(key.clone());
        runtime.refresh_failure_previews();
        let turn = runtime.turns[0].key.clone();
        runtime.opened.edit().insert(turn, true);
        assert!(runtime.steps_shown(&runtime.turns[0]));
        // Drawn after the prompt, ahead of the strip and the answer.
        assert_eq!(notice_rows(&runtime), (vec![1], 3));

        let catalog = runtime.selection_document().0;
        let blocks = catalog.search_blocks();
        let position = |needle: &str| {
            blocks
                .iter()
                .position(|(_, text)| text.contains(needle))
                .unwrap_or_else(|| panic!("{needle} in {blocks:?}"))
        };
        let notice = catalog
            .position(diagnostic_preview_identity(&key))
            .expect("the open notice's details are selectable");
        let prompt = position("Build it");
        let answer = position("Built it.");
        assert!(prompt < notice, "{blocks:?}");
        assert!(notice < answer, "{blocks:?}");
    }

    /// An error the window reports itself, with no note to place it, stays
    /// where the conversation ended when it was reported.
    #[test]
    fn a_local_error_stays_where_it_was_reported() {
        let provider = Provider::Claude;
        let (mut runtime, handle) = live_runtime(
            provider,
            vec![
                text("ask:0", chat::Role::User, "First"),
                text("reply", chat::Role::Assistant, "Done."),
            ],
        );
        let error = "The exact agent session is no longer attached";
        runtime.error = Some(error.into());
        runtime.refresh_failure_ui();
        let first = runtime.turns[0].key.clone();
        publish_runtime(&mut runtime, &handle, |next| {
            next.items
                .push(Arc::new(text("ask-2:0", chat::Role::User, "Again")));
            next.items.push(Arc::new(text(
                "reply-2",
                chat::Role::Assistant,
                "Done again.",
            )));
        });
        assert_eq!(runtime.error.as_deref(), Some(error));
        assert_eq!(runtime.turns.len(), 2);
        let incident = &runtime.failure_ui.incidents[0];
        assert_eq!(incident.summary, error);
        // Nothing is known of what to do, so the notice says only what
        // happened.
        assert_eq!(incident.guidance, "");
        assert_eq!(incident.anchor.as_deref(), Some(first.as_str()));
        assert_eq!(incident.at, Some(1));
    }

    #[test]
    fn notice_stays_below_a_reply_that_spans_several_groups() {
        let provider = Provider::Claude;
        let message = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
        let (mut runtime, handle) = live_runtime(
            provider,
            vec![
                text(&part(provider, message, 0), chat::Role::User, "Inspect"),
                image(&part(provider, message, 1)),
                text("reply-prose", chat::Role::Assistant, "Checking the images."),
                tool("reply-tool"),
            ],
        );
        assert_eq!(
            runtime.turns.len(),
            2,
            "a tool after narration opens a group"
        );
        publish_error(&mut runtime, &handle, "Opaque provider failure");
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        assert_eq!(
            runtime.failure_ui.incidents[0].anchor.as_deref(),
            Some("reply-tool")
        );

        // A later exchange does not pull the retained notice into itself.
        publish_runtime(&mut runtime, &handle, |next| {
            next.error = None;
            next.items
                .push(Arc::new(text("next-message:0", chat::Role::User, "Next")));
        });
        assert_eq!(
            runtime.failure_ui.incidents[0].anchor.as_deref(),
            Some("reply-tool")
        );
    }

    #[test]
    fn notice_follows_work_that_a_delivery_started_after_the_prompt() {
        let provider = Provider::Claude;
        let message = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
        let (mut runtime, handle) = live_runtime(
            provider,
            vec![
                text(&part(provider, message, 0), chat::Role::User, "Inspect"),
                image(&part(provider, message, 1)),
                text(
                    "reply",
                    chat::Role::Assistant,
                    "Started a background check.",
                ),
                delivery("finished", "Background command completed"),
                tool("followup-tool"),
                text("followup", chat::Role::Assistant, "Reviewing its output."),
            ],
        );
        assert_eq!(
            runtime.turns.last().map(|turn| turn.key.as_str()),
            Some("finished"),
            "the delivery opens the group of the work it prompted"
        );
        let raw = "Opaque provider failure";
        publish_error(&mut runtime, &handle, raw);
        assert_eq!(
            runtime.failures[0].message.as_deref(),
            Some(part(provider, message, 0).as_str()),
            "a delivery is not the reader's prompt"
        );
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        assert_eq!(
            runtime.failure_ui.incidents[0].anchor.as_deref(),
            Some("finished"),
            "below the delivery's work, where the reader is"
        );

        // The same failure recurring after more delivered work stays one
        // notice and moves below that work.
        publish_runtime(&mut runtime, &handle, |next| {
            next.error = None;
            next.items.extend([
                Arc::new(delivery("finished-again", "Background command completed")),
                Arc::new(text("more", chat::Role::Assistant, "Checking again.")),
            ]);
        });
        publish_error(&mut runtime, &handle, raw);
        assert_eq!(runtime.failures.len(), 1);
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        assert_eq!(
            runtime.failure_ui.incidents[0].anchor.as_deref(),
            Some("finished-again")
        );

        // The reader's next prompt does not take the notice with it.
        publish_runtime(&mut runtime, &handle, |next| {
            next.error = None;
            next.items
                .push(Arc::new(text("next-message:0", chat::Role::User, "Next")));
        });
        assert_eq!(
            runtime.failure_ui.incidents[0].anchor.as_deref(),
            Some("finished-again")
        );
    }

    /// A prompt, its reply, and work a background command's completion
    /// started, as a Claude transcript carries them.
    fn delivered_work(provider: Provider, message: &str) -> Vec<chat::Item> {
        vec![
            text(
                &part(provider, message, 0),
                chat::Role::User,
                "Run the tests",
            ),
            text(
                "reply",
                chat::Role::Assistant,
                "Started them in the background.",
            ),
            delivery("finished", "Background command completed"),
            tool("followup-tool"),
            text("followup", chat::Role::Assistant, "Reviewing their output."),
        ]
    }

    #[test]
    fn notice_keeps_its_identity_and_place_after_its_prompt_pages_out() {
        let provider = Provider::Claude;
        let message = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
        let raw = "Opaque provider failure";
        let (mut runtime, handle) = live_runtime(provider, delivered_work(provider, message));
        publish_error(&mut runtime, &handle, raw);
        let key = runtime.failure_ui.incidents[0].key.clone();
        runtime.failure_ui.expanded.edit().insert(key.clone());

        // The latest page now starts at the delivery, the error still live.
        publish_runtime(&mut runtime, &handle, |page| {
            page.has_earlier = true;
            page.items.drain(..2);
        });
        assert_eq!(
            runtime.failure_ui.incidents.len(),
            1,
            "the live error joins its note"
        );
        let incident = &runtime.failure_ui.incidents[0];
        assert_eq!(incident.key, key);
        assert!(incident.sources.contains(&Source::Snapshot));
        assert_eq!(incident.anchor.as_deref(), Some("finished"));
        assert!(runtime.failure_ui.expanded.contains(&key));
        assert!(notice_visible(&mut runtime, &key));
    }

    #[test]
    fn a_failure_while_an_earlier_page_is_shown_is_recorded_on_the_latest_page() {
        let provider = Provider::Claude;
        let older = "12121212-1212-4212-8212-121212121212";
        let latest = "34343434-3434-4434-8434-343434343434";
        let raw = "Opaque provider failure";
        let mut items = vec![
            text(&part(provider, older, 0), chat::Role::User, "Earlier"),
            text("older-reply", chat::Role::Assistant, "Done."),
        ];
        items.extend(delivered_work(provider, latest));
        let (mut runtime, handle) = live_runtime(provider, items.clone());

        // The reader pages back to the older exchange; the failure arrives.
        publish_runtime(&mut runtime, &handle, |page| {
            page.has_later = true;
            page.items.truncate(2);
            page.error = Some(raw.into());
        });
        assert!(
            runtime.failures.is_empty(),
            "not attributed to the older prompt"
        );
        let key = runtime.failure_ui.incidents[0].key.clone();
        assert!(
            notice_visible(&mut runtime, &key),
            "the live error stays visible"
        );

        // Back on the latest page, it belongs to the latest prompt and is
        // drawn after the latest work.
        publish_runtime(&mut runtime, &handle, |page| {
            page.has_later = false;
            page.items = items.into_iter().map(Arc::new).collect();
        });
        assert_eq!(runtime.failures.len(), 1);
        assert_eq!(
            runtime.failures[0].message.as_deref(),
            Some(part(provider, latest, 0).as_str())
        );
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        let incident = &runtime.failure_ui.incidents[0];
        assert!(incident.sources.contains(&Source::Snapshot));
        assert_eq!(incident.anchor.as_deref(), Some("finished"));
        let key = incident.key.clone();
        assert!(notice_visible(&mut runtime, &key));
    }

    #[test]
    fn a_cause_recurring_with_new_wording_is_drawn_after_its_newest_work() {
        let provider = Provider::Claude;
        let message = "abababab-abab-4bab-8bab-abababababab";
        let first =
            "You've hit your limit · resets 1:30pm (America/Los_Angeles)\nrequest-id: first";
        let second = "API Error: rate_limit_error; resets at 1:30pm (America/Los_Angeles)\nrequest-id: second";
        let (mut runtime, handle) = live_runtime(provider, delivered_work(provider, message));
        publish_error(&mut runtime, &handle, first);
        publish_runtime(&mut runtime, &handle, |next| {
            next.error = None;
            next.items.extend([
                Arc::new(delivery("finished-again", "Background command completed")),
                Arc::new(text("more", chat::Role::Assistant, "Checking again.")),
            ]);
        });
        publish_error(&mut runtime, &handle, second);
        assert_eq!(runtime.failures.len(), 2);
        assert_eq!(runtime.failure_ui.incidents.len(), 1, "one account limit");
        assert_eq!(
            runtime.failure_ui.incidents[0].anchor.as_deref(),
            Some("finished-again")
        );

        // The first wording recurring after still more work moves there too.
        publish_runtime(&mut runtime, &handle, |next| {
            next.error = None;
            next.items.extend([
                Arc::new(delivery("finished-third", "Background command completed")),
                Arc::new(text("still-more", chat::Role::Assistant, "Once more.")),
            ]);
        });
        publish_error(&mut runtime, &handle, first);
        assert_eq!(runtime.failures.len(), 2);
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        assert_eq!(
            runtime.failure_ui.incidents[0].anchor.as_deref(),
            Some("finished-third")
        );
    }

    #[test]
    fn paged_out_first_part_keeps_the_notice_beside_the_remaining_part() {
        let provider = Provider::Claude;
        let message = "22222222-2222-4222-8222-222222222222";
        let first = part(provider, message, 0);
        let last = part(provider, message, 8);
        let raw = "Opaque provider failure\nexact original details";
        let (mut runtime, handle) = live_runtime(
            provider,
            vec![text(&first, chat::Role::User, "Prompt"), image(&last)],
        );
        publish_error(&mut runtime, &handle, raw);
        let key = runtime.failure_ui.incidents[0].key.clone();

        publish_runtime(&mut runtime, &handle, |page| {
            page.has_earlier = true;
            page.items.retain(|item| item.id == last);
        });
        assert_eq!(runtime.failures[0].message.as_deref(), Some(first.as_str()));
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        assert_eq!(runtime.failure_ui.incidents[0].key, key);
        assert_eq!(
            runtime.failure_ui.incidents[0].anchor.as_deref(),
            Some(last.as_str())
        );
        assert!(notice_visible(&mut runtime, &key));

        // An unrelated prompt must not adopt the notice of an absent message.
        publish_runtime(&mut runtime, &handle, |next| {
            next.error = None;
            next.items = vec![Arc::new(text(
                "another-message:0",
                chat::Role::User,
                "Unrelated",
            ))];
        });
        let key = runtime.failure_ui.incidents[0].key.clone();
        assert!(!notice_visible(&mut runtime, &key));
    }

    #[test]
    fn distinct_messages_and_children_keep_identical_errors_separate() {
        let provider = Provider::Claude;
        let raw = "Opaque provider failure\nidentical complete details";
        let a = "33333333-3333-4333-8333-333333333333";
        let b = "44444444-4444-4444-8444-444444444444";
        let (mut runtime, handle) = live_runtime(
            provider,
            vec![
                text(&part(provider, a, 0), chat::Role::User, "First"),
                image(&part(provider, a, 1)),
                provider_error(provider, "error-a:0", raw),
                text(&part(provider, b, 0), chat::Role::User, "Second"),
                image(&part(provider, b, 1)),
                provider_error(provider, "error-b:0", raw),
            ],
        );
        publish_error(&mut runtime, &handle, raw);
        assert_eq!(runtime.failure_ui.incidents.len(), 2);

        // Child failures reporting the same body after the multipart prompt
        // stay scoped to each child rather than merging into the parent.
        publish_runtime(&mut runtime, &handle, |next| {
            for id in ["child-a", "child-b"] {
                let mut call = text(id, chat::Role::Assistant, "");
                call.content = ItemContent::Tool {
                    name: "Agent".into(),
                    input: "Synthetic reviewer".into(),
                    output: String::new(),
                    status: chat::ToolStatus::Failed,
                };
                next.items.push(Arc::new(call));
            }
            next.subagents = ["child-a", "child-b"]
                .map(|id| chat::Subagent {
                    id: id.into(),
                    kind: "reviewer".into(),
                    description: "Synthetic child failure".into(),
                    model: None,
                    status: chat::ToolStatus::Failed,
                    waiting: false,
                    detail: raw.into(),
                    background: true,
                    items: vec![Arc::new(provider_error(provider, "child-error:0", raw))],
                })
                .into();
        });
        let incidents = &runtime.failure_ui.incidents;
        assert_eq!(incidents.len(), 4);
        assert_eq!(
            incidents
                .iter()
                .map(|incident| &incident.key)
                .collect::<HashSet<_>>()
                .len(),
            4
        );
        for id in ["child-a", "child-b"] {
            let scoped: Vec<_> = incidents
                .iter()
                .filter(|incident| incident.child_scope.as_deref() == Some(id))
                .collect();
            assert_eq!(scoped.len(), 1);
            assert_eq!(
                scoped[0].sources,
                vec![
                    Source::ChildItem(id.into(), "child-error:0".into()),
                    Source::ChildDetail(id.into()),
                ]
            );
        }
    }

    /// #3818: a subagent the person declined to start ended on their answer,
    /// not on a failure, so its reason raises no failure card.
    #[test]
    fn a_denied_child_raises_no_failure_card() {
        for provider in [Provider::Claude, Provider::Codex] {
            let (mut runtime, handle) = live_runtime(provider, Vec::new());
            publish_runtime(&mut runtime, &handle, |next| {
                next.subagents = vec![chat::Subagent {
                    id: "child".into(),
                    kind: "general-purpose".into(),
                    description: "Rewrite the parser".into(),
                    model: None,
                    status: chat::ToolStatus::Denied,
                    waiting: false,
                    detail: "The user doesn't want to proceed with this tool use.".into(),
                    background: false,
                    items: Vec::new(),
                }];
            });
            assert!(
                runtime.failure_ui.incidents.is_empty(),
                "{provider:?}: {:?}",
                runtime
                    .failure_ui
                    .incidents
                    .iter()
                    .map(|incident| &incident.summary)
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn a_bare_failed_status_joins_the_child_error_that_is_still_its_last_item() {
        let provider = Provider::Codex;
        let raw = "You've hit your session limit · resets 3:40pm\nrequest-id: child";
        let child = |items: Vec<chat::Item>| chat::Subagent {
            id: "child".into(),
            kind: "Quinn".into(),
            description: String::new(),
            model: None,
            status: chat::ToolStatus::Failed,
            waiting: false,
            detail: "Turn failed".into(),
            background: true,
            items: items.into_iter().map(Arc::new).collect(),
        };
        let (mut runtime, handle) = live_runtime(provider, Vec::new());
        publish_runtime(&mut runtime, &handle, |next| {
            next.subagents = vec![child(vec![
                text("work", chat::Role::Assistant, "Original child work"),
                provider_error(provider, "codex-notice:limit", raw),
            ])];
        });
        let [incident] = runtime.failure_ui.incidents.as_slice() else {
            panic!("one failure is one card");
        };
        assert_eq!(
            incident.sources,
            vec![
                Source::ChildItem("child".into(), "codex-notice:limit".into()),
                Source::ChildDetail("child".into()),
            ]
        );
        // The status restates the error, so details and Copy hold the error.
        let key = incident.key.clone();
        assert_eq!(runtime.failure_details(&key).as_deref(), Some(raw));
        runtime.cache_failure_preview(&key);
        assert_eq!(runtime.failure_preview(&key), Some((raw, false)));
        let plan = runtime.failure_copy_plan(&key).unwrap().unwrap();
        assert!(
            plan.parts
                .iter()
                .all(|(source, _, _)| !matches!(source, Source::ChildDetail(_)))
        );
        // A failed read of that plan still reports on the shown card.
        assert!(runtime.failure_plan_still_shown(&key, &plan));

        // Later work means the status may describe something else, so the
        // bare status keeps its own notice rather than borrowing that cause.
        publish_runtime(&mut runtime, &handle, |next| {
            next.subagents = vec![child(vec![
                provider_error(provider, "codex-notice:limit", raw),
                text("later", chat::Role::Assistant, "Later child work"),
            ])];
        });
        assert_eq!(runtime.failure_ui.incidents.len(), 2);
    }

    /// A call that fails is a step of its turn, which goes on: an agent call
    /// Claude refuses, as it does past its limit of agents running at once,
    /// is shown failed where it was made, not as the turn failing after the
    /// answer that followed it.
    #[test]
    fn a_failed_agent_call_the_turn_carried_on_from_is_not_a_failed_turn() {
        for provider in [Provider::Claude, Provider::Codex] {
            let message = "66666666-6666-4666-8666-666666666666";
            let mut call = text("agent-refused", chat::Role::Assistant, "");
            call.content = ItemContent::Tool {
                name: match provider {
                    Provider::Codex => "spawnAgent",
                    _ => "Agent",
                }
                .into(),
                input: "Review the change".into(),
                output: "Concurrent subagent limit reached. You can run 20 subagents at once. \
                         Do not retry. If the user wants more concurrent subagents, ask them to \
                         increase CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS."
                    .into(),
                status: chat::ToolStatus::Failed,
            };
            let (mut runtime, handle) = live_runtime(
                provider,
                vec![
                    text(&part(provider, message, 0), chat::Role::User, "Review it"),
                    call.clone(),
                    text(
                        "answer",
                        chat::Role::Assistant,
                        "I reviewed it myself instead.",
                    ),
                ],
            );
            // The refused call also names an agent that never ran, failed
            // with the refusal, as the session records it.
            let ItemContent::Tool { output, .. } = &call.content else {
                unreachable!()
            };
            let detail = output.clone();
            publish_runtime(&mut runtime, &handle, |next| {
                next.subagents = vec![chat::Subagent {
                    id: "agent-refused".into(),
                    kind: String::new(),
                    description: String::new(),
                    model: None,
                    status: chat::ToolStatus::Failed,
                    waiting: false,
                    detail,
                    background: false,
                    items: Vec::new(),
                }];
            });
            assert!(
                runtime
                    .failure_ui
                    .incidents
                    .iter()
                    .all(|incident| incident.child_scope.is_some()),
                "{provider:?}: {:?}",
                runtime
                    .failure_ui
                    .incidents
                    .iter()
                    .map(|incident| &incident.summary)
                    .collect::<Vec<_>>()
            );
            assert!(
                !diagnostic_item(provider, &call),
                "{provider:?}: drawn as its step"
            );
        }
    }

    /// Claude reports one weekly limit three ways when a foreground subagent
    /// hits it: the failed Agent call's result, the parent's own error reply,
    /// and the turn's error. The reader sees one notice with the reset time,
    /// and the subagent's own transcript keeps its one notice. A background
    /// subagent's call has already returned, so its failure stays with the
    /// subagent until the parent itself fails.
    #[test]
    fn a_subagent_hitting_the_weekly_limit_shows_one_notice_with_the_reset() {
        let provider = Provider::Claude;
        let limit = "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)";
        let terminated = format!(
            "Agent terminated early due to an API error: {limit} (error type rate_limit, \
             HTTP 429, request id req_synthetic, model sent to the API: claude-opus-5-5)"
        );
        let summary = "Claude weekly limit reached · resets Nov 8, 8am (America/Vancouver)";
        let message = "55555555-5555-4555-8555-555555555555";
        for background in [false, true] {
            let call = |status| {
                let mut call = text("agent-explore", chat::Role::Assistant, "");
                call.content = ItemContent::Tool {
                    name: "Agent".into(),
                    input: "How accounts store credentials".into(),
                    output: match status {
                        chat::ToolStatus::Failed => terminated.clone(),
                        chat::ToolStatus::Succeeded => "Async agent launched successfully.".into(),
                        _ => String::new(),
                    },
                    status,
                };
                call
            };
            let child = |status, detail: &str, items: Vec<chat::Item>| chat::Subagent {
                id: "agent-explore".into(),
                kind: "Explore".into(),
                description: "How accounts store credentials".into(),
                model: None,
                status,
                waiting: false,
                detail: detail.into(),
                background,
                items: items.into_iter().map(Arc::new).collect(),
            };
            // Each transcript, the parent's and the subagent's, shows the limit
            // at most once, and the parent's is drawn in the conversation.
            let assert_notices = |runtime: &mut Runtime, stage: &str, parent: bool, child: bool| {
                let stage = format!("{stage} (background: {background})");
                let incidents = &runtime.failure_ui.incidents;
                for incident in incidents {
                    assert_eq!(incident.summary, summary, "{stage}");
                    assert_eq!(incident.kind, Some(FailureKind::AccountLimit), "{stage}");
                }
                let count = |scope: Option<&str>| {
                    incidents
                        .iter()
                        .filter(|incident| incident.child_scope.as_deref() == scope)
                        .count()
                };
                assert_eq!(count(None), usize::from(parent), "{stage}: parent notices");
                assert_eq!(
                    count(Some("agent-explore")),
                    usize::from(child),
                    "{stage}: subagent notices"
                );
                assert_eq!(
                    incidents.len(),
                    usize::from(parent) + usize::from(child),
                    "{stage}"
                );
                if let Some(key) = incidents
                    .iter()
                    .find(|incident| incident.child_scope.is_none())
                    .map(|incident| incident.key.clone())
                {
                    assert!(notice_visible(runtime, &key), "{stage}");
                }
            };

            let (mut runtime, handle) = live_runtime(
                provider,
                vec![
                    text(&part(provider, message, 0), chat::Role::User, "Find it"),
                    call(if background {
                        chat::ToolStatus::Succeeded
                    } else {
                        chat::ToolStatus::Running
                    }),
                ],
            );
            assert!(runtime.failure_ui.incidents.is_empty());

            // The subagent's own error arrives while its call is still running.
            publish_runtime(&mut runtime, &handle, |next| {
                next.subagents = vec![child(
                    chat::ToolStatus::Running,
                    "",
                    vec![provider_error(provider, "child-limit:0", limit)],
                )];
            });
            assert_notices(&mut runtime, "child error", false, true);

            // A foreground call fails with Claude's wrapper around the same
            // limit; a background subagent's failure reaches only its record.
            publish_runtime(&mut runtime, &handle, |next| {
                if !background {
                    next.items[1] = Arc::new(call(chat::ToolStatus::Failed));
                }
                next.subagents = vec![child(
                    chat::ToolStatus::Failed,
                    &terminated,
                    vec![provider_error(provider, "child-limit:0", limit)],
                )];
            });
            assert_notices(&mut runtime, "failed subagent", !background, true);

            // The parent then replies with the bare limit and the turn fails.
            publish_runtime(&mut runtime, &handle, |next| {
                next.items
                    .push(Arc::new(provider_error(provider, "parent-limit:0", limit)));
            });
            assert_notices(&mut runtime, "parent error", true, true);
            publish_error(&mut runtime, &handle, limit);
            assert_notices(&mut runtime, "turn error", true, true);

            // A status reporting the limit after later child work is a new report,
            // not the earlier error, so it does not join that error's notice.
            if background {
                publish_runtime(&mut runtime, &handle, |next| {
                    next.subagents = vec![child(
                        chat::ToolStatus::Failed,
                        &terminated,
                        vec![
                            provider_error(provider, "child-limit:0", limit),
                            text("resumed", chat::Role::Assistant, "Resumed child work"),
                        ],
                    )];
                });
                let joined = runtime.failure_ui.incidents.iter().any(|incident| {
                    incident.sources.contains(&Source::ChildItem(
                        "agent-explore".into(),
                        "child-limit:0".into(),
                    )) && incident
                        .sources
                        .contains(&Source::ChildDetail("agent-explore".into()))
                });
                assert!(!joined, "a later status does not join an earlier error");
            }

            // Reopening the parent's history keeps its single notice.
            let snapshot = handle.snapshot();
            let (mut restored, _) = live_runtime(
                provider,
                snapshot.items.iter().map(|item| (**item).clone()).collect(),
            );
            assert_notices(&mut restored, "history", true, false);
        }
    }

    #[test]
    fn opaque_item_id_does_not_alias_a_message_with_the_same_spelling() {
        let provider = Provider::Claude;
        let raw = "Opaque provider failure";
        let (runtime, _) = live_runtime(
            provider,
            vec![
                text("m", chat::Role::User, "Legacy opaque item"),
                provider_error(provider, "error-legacy:0", raw),
                text("m:0", chat::Role::User, "Canonical message"),
                provider_error(provider, "error-message:0", raw),
            ],
        );
        assert_eq!(runtime.failure_ui.incidents.len(), 2);
    }

    #[test]
    fn error_is_attributed_to_the_incoming_message_within_a_shared_turn() {
        let raw = "Opaque provider failure\nexact original diagnostic";
        let a = "77777777-7777-4777-8777-777777777777";
        let b = "88888888-8888-4888-8888-888888888888";
        let c = "99999999-9999-4999-8999-999999999999";
        for provider in [Provider::Claude, Provider::Codex, Provider::Omp] {
            // One publication carries both adjacent prompts and the failure.
            let (mut runtime, handle) = live_runtime(provider, vec![]);
            publish_runtime(&mut runtime, &handle, |next| {
                next.items = vec![
                    Arc::new(text(&part(provider, a, 0), chat::Role::User, "First")),
                    Arc::new(image(&part(provider, a, 1))),
                    Arc::new(text(&part(provider, b, 0), chat::Role::User, "Second")),
                    Arc::new(image(&part(provider, b, 1))),
                ];
                next.error = Some(raw.into());
            });
            assert_eq!(runtime.turns.len(), 1, "adjacent prompts share a turn");
            assert_eq!(
                runtime.failures[0].message.as_deref(),
                Some(part(provider, b, 0).as_str())
            );
            assert_eq!(runtime.failure_ui.incidents.len(), 1, "{provider:?}");
            let incident = &runtime.failure_ui.incidents[0];
            assert!(incident.sources.contains(&Source::Note(0)));
            assert!(incident.sources.contains(&Source::Snapshot));
            assert_eq!(
                incident.anchor.as_deref(),
                Some(runtime.turns[0].key.as_str())
            );

            // A later message reporting the same diagnostic is a new incident.
            publish_runtime(&mut runtime, &handle, |next| {
                next.error = None;
                next.items.push(Arc::new(text(
                    &part(provider, c, 0),
                    chat::Role::User,
                    "Third",
                )));
                next.items.push(Arc::new(image(&part(provider, c, 1))));
            });
            publish_error(&mut runtime, &handle, raw);
            assert_eq!(runtime.failures.len(), 2);
            assert_eq!(runtime.failure_ui.incidents.len(), 2);
        }
    }

    #[test]
    fn opaque_note_follows_its_visible_item_and_never_borrows_another() {
        let raw = "Opaque provider failure\ncomplete original diagnostic";
        for provider in [Provider::Claude, Provider::Codex, Provider::Omp] {
            let (mut runtime, handle) = live_runtime(
                provider,
                vec![
                    text("legacy-first", chat::Role::User, "First"),
                    text("legacy-second", chat::Role::User, "Second"),
                ],
            );
            publish_error(&mut runtime, &handle, raw);
            // The note belongs to the later item but displays on the turn
            // that contains it, keyed by the first item.
            assert_eq!(
                runtime.failures[0].message.as_deref(),
                Some("legacy-second")
            );
            assert_eq!(
                runtime.failure_ui.incidents[0].anchor.as_deref(),
                Some("legacy-first")
            );
            let key = runtime.failure_ui.incidents[0].key.clone();
            assert!(notice_visible(&mut runtime, &key));

            publish_runtime(&mut runtime, &handle, |next| next.error = None);
            assert!(
                notice_visible(&mut runtime, &key),
                "clearing the error keeps the retained note"
            );

            // Without its group or item there is no proof of where the
            // note belongs.
            publish_runtime(&mut runtime, &handle, |next| {
                next.items = vec![Arc::new(text("legacy-third", chat::Role::User, "Third"))];
            });
            assert!(!notice_visible(&mut runtime, &key), "{provider:?}");
        }
    }

    #[test]
    fn auth_recovery_after_paging_clears_only_the_current_message_warning() {
        let provider = Provider::Codex;
        let a = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let b = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        let raw = "Authentication required. Please sign in again.";
        let (mut runtime, handle) = live_runtime(
            provider,
            vec![
                text(&part(provider, a, 0), chat::Role::User, "First"),
                image(&part(provider, a, 1)),
            ],
        );
        publish_error(&mut runtime, &handle, raw);
        let first_note = runtime.failures[0].clone();

        // A changed error in B's later group must not replace A's retained warning.
        publish_runtime(&mut runtime, &handle, |next| {
            next.items.push(Arc::new(text(
                &part(provider, b, 0),
                chat::Role::User,
                "Second",
            )));
            next.items.push(Arc::new(image(&part(provider, b, 1))));
            next.error = Some(chat::sign_in_verification_failure(
                raw,
                "Synthetic verification failure",
            ));
        });
        assert_eq!(runtime.turns.len(), 2);
        assert_eq!(runtime.failures.len(), 2);
        assert_eq!(runtime.failures[0], first_note);
        let active = |runtime: &Runtime, index: usize| {
            let note = &runtime.failures[index];
            runtime.active_auth_notice(&note.message, &note.text)
        };
        assert!(!active(&runtime, 0));
        assert!(active(&runtime, 1));

        // Paging B's first part away keeps B's scope for dedup and recovery.
        publish_runtime(&mut runtime, &handle, |page| {
            page.has_earlier = true;
            page.items.retain(|item| item.id == part(provider, b, 1));
        });
        assert!(active(&runtime, 1));
        runtime.note(runtime.failures[1].text.clone());
        assert_eq!(runtime.failures.len(), 2);

        publish_runtime(&mut runtime, &handle, |next| {
            next.error = None;
            next.busy = false;
        });
        assert_eq!(runtime.failures, vec![first_note]);
    }

    #[test]
    fn single_line_notice_matching_raw_diagnostic_is_not_expandable() {
        use iced::advanced::{Layout, layout, widget::Tree};
        use iced_accessibility::accesskit::Role;

        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(480.0, 800.0));

        let button_labels = |runtime: &Runtime, incident: &Incident| -> Vec<String> {
            let mut element = runtime.failure_view(incident);
            let mut tree = Tree::new(element.as_widget());
            let node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let accessible = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                iced::mouse::Cursor::Unavailable,
            );
            accessible
                .root()
                .iter()
                .chain(accessible.children())
                .filter(|node| node.node().role() == Role::Button)
                .filter_map(|node| node.node().label().map(str::to_owned))
                .collect()
        };

        // Plain single-line uncategorized error (even with both Note and Local
        // sources repeating the identical text) has nothing beyond its inline
        // summary, so it shows no expand toggle and no redundant Copy details.
        let plain = "No newer cached transcript is available";
        let (mut runtime, _handle) = live_runtime(
            Provider::Claude,
            vec![text("prompt-1", chat::Role::User, "Hello")],
        );
        runtime.note(plain.into());
        runtime.error = Some(plain.into());
        runtime.refresh_failure_ui();
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        let key = runtime.failure_ui.incidents[0].key.clone();
        assert!(!runtime.notice_has_details(&runtime.failure_ui.incidents[0], plain));
        assert!(button_labels(&runtime, &runtime.failure_ui.incidents[0]).is_empty());
        // Even if expanded state somehow contains the key, no redundant drawer renders.
        runtime.failure_ui.expanded.edit().insert(key.clone());
        runtime.cache_failure_preview(&key);
        assert!(button_labels(&runtime, &runtime.failure_ui.incidents[0]).is_empty());

        // Notices with distinct raw diagnostics remain expandable and offer
        // Copy details when opened.
        let cases = [
            "First line failed\nSecond line with trace id req_123".to_owned(),
            "API Error: 500 Upstream gateway timed out".to_owned(),
            "x".repeat(200),
            r#"{"error":"structured_failure"}"#.to_owned(),
        ];
        for raw in cases {
            let (mut runtime, handle) = live_runtime(
                Provider::Claude,
                vec![text("prompt-1", chat::Role::User, "Hello")],
            );
            publish_error(&mut runtime, &handle, &raw);
            assert_eq!(runtime.failure_ui.incidents.len(), 1);
            let incident = &runtime.failure_ui.incidents[0];
            let key = incident.key.clone();
            let summary = incident.summary.clone();
            assert!(
                runtime.notice_has_details(incident, &summary),
                "distinct diagnostic must stay expandable: {raw}"
            );
            let collapsed_buttons = button_labels(&runtime, incident);
            assert_eq!(
                collapsed_buttons.len(),
                1,
                "collapsed expandable notice must expose its toggle button: {raw}"
            );
            runtime.failure_ui.expanded.edit().insert(key.clone());
            runtime.cache_failure_preview(&key);
            let expanded_buttons = button_labels(&runtime, &runtime.failure_ui.incidents[0]);
            assert!(
                expanded_buttons
                    .iter()
                    .any(|label| label.starts_with("Copy original diagnostics for ")),
                "expanded notice must expose Copy details: {raw}, got {expanded_buttons:?}"
            );
        }
    }
}
