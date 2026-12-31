//! Reads for the person looking at the chat: the transcript, which its owner
//! encodes and the daemon relays as bytes, and the changed files panel.
use super::*;
use crate::agent_execution::mailbox::ReceiptLookup;
use crate::chat::own_window::{Ask, Scope};
use crate::chat::runtime::{ReadFailure, ReceiptRetries};
use crate::terminal_ipc::{PreparedResponse, ServerResponse};

#[derive(Clone, Default)]
pub(super) struct ReceiptPresentation {
    retries: ReceiptRetries,
    /// Every subscriber that may have accepted a raw row needs the repair.
    /// Keep using full snapshots for those cursors until they advance.
    refreshed_through: Option<u64>,
}

impl ReceiptPresentation {
    fn needs_snapshot(&self, after: u64, now: Instant) -> bool {
        self.retries.at.is_some_and(|at| at <= now)
            || self
                .refreshed_through
                .is_some_and(|through| after <= through)
    }

    fn commit(
        state: &mut Arc<Self>,
        repair: bool,
        response: &PreparedResponse,
        lookup: ReceiptLookup,
        now: Instant,
    ) {
        if repair {
            let state = Arc::make_mut(state);
            if lookup.pending.is_empty() {
                if let PreparedResponse::Decoded(ServerResponse::ChatSnapshot {
                    snapshot: Some(snapshot),
                    ..
                }) = response
                {
                    state.refreshed_through =
                        state.refreshed_through.max(Some(snapshot.generation));
                    state.retries = ReceiptRetries::default();
                    return;
                }
            } else {
                // The full window replaces the earlier set of candidates.
                state.retries.pending = lookup.pending.into_iter().collect();
            }
            state.retries.reschedule(now, true);
        } else if !lookup.pending.is_empty()
            || lookup.succeeded && !state.retries.pending.is_empty()
        {
            Arc::make_mut(state).retries.observe_lookup(lookup, now);
        }
    }
}

/// The conversation's state in what a read of its transcript returned.
fn presented(response: &mut ServerResponse) -> Option<&mut Snapshot> {
    match response {
        ServerResponse::ChatSnapshot { snapshot, .. } => snapshot.as_mut(),
        ServerResponse::ChatUpdate { update, .. } => Some(&mut update.metadata),
        _ => None,
    }
}

/// A helper told what changed though it was asked for the conversation itself.
const ONLY_CHANGES: &str =
    "Another version of cagents runs this chat and didn\u{2019}t give all of it";

impl RemoteActor {
    /// The conversation as the reader should show it. A read changes nothing
    /// in the helper, so a connection the live helper breaks off is tried
    /// again within [`READ_WAIT`]. A read the live helper does not answer in
    /// time asks the reader to read again shortly, so its failure clears once
    /// the helper answers.
    pub(in crate::chat::runtime) fn presentation_wire(
        &self,
        id: crate::model::TerminalId,
        after: Option<u64>,
    ) -> Result<PreparedResponse, ReadFailure> {
        self.presentation_by(id, after, Instant::now() + READ_WAIT)
    }

    pub(in crate::chat::runtime) fn seed_lean_cache(
        &self,
        generation: u64,
        order: Vec<String>,
        summaries: Vec<(
            crate::chat::lean::SubagentSummary,
            Option<String>,
            Option<String>,
        )>,
    ) {
        let mut cache = self.0.lean_cache.lock().unwrap_or_else(|p| p.into_inner());
        cache.0 = summaries
            .into_iter()
            .map(|(summary, first, last)| (summary.id.clone(), (summary, first, last)))
            .collect();
        cache.1 = Some((generation, order));
    }

    pub(in crate::chat::runtime) fn convert_lean_response(
        &self,
        provider: crate::agent::Provider,
        response: PreparedResponse,
        ask: &crate::chat::lean::ReadAsk,
    ) -> Result<crate::chat::lean::ReadReply, ReadFailure> {
        use crate::chat::lean::{self, LeanDelta, ReadReply};
        let decoded = match response {
            PreparedResponse::Decoded(response) => response,
            PreparedResponse::EncodedChat { bytes, .. } => {
                postcard::from_bytes::<ServerResponse>(&bytes).map_err(|error| {
                    ReadFailure::from(format!("Cannot decode retained chat reply: {error}"))
                })?
            }
        };
        let mut cache = self.0.lean_cache.lock().unwrap_or_else(|p| p.into_inner());
        match decoded {
            ServerResponse::ChatSnapshot { snapshot: None, .. } => {
                drop(cache);
                if let Some(focused) = &ask.focused_subagent
                    && !ask.has_focused_items
                    && let Some(snapshot) = self.snapshot(None)
                    && let Some(agent) = snapshot.subagents.iter().find(|a| a.id == *focused)
                    && !agent.items.is_empty()
                {
                    return Ok(ReadReply::Subagent {
                        generation: snapshot.generation,
                        id: agent.id.clone(),
                        items: agent.items.clone(),
                    });
                }
                Ok(ReadReply::Unchanged)
            }
            ServerResponse::ChatSnapshot {
                snapshot: Some(mut snapshot),
                ..
            } => {
                let edges: Vec<(Option<String>, Option<String>)> = snapshot
                    .subagents
                    .iter()
                    .map(|agent| {
                        (
                            agent.items.first().map(|item| item.id.clone()),
                            agent.items.last().map(|item| item.id.clone()),
                        )
                    })
                    .collect();
                cache.1 = Some((
                    snapshot.generation,
                    snapshot.items.iter().map(|i| i.id.clone()).collect(),
                ));
                let (summaries, sections, focused_child) =
                    lean::strip_snapshot(provider, &mut snapshot, ask.focused_subagent.as_deref());
                cache.0 = summaries
                    .iter()
                    .zip(edges)
                    .map(|(summary, (first, last))| {
                        (summary.id.clone(), (summary.clone(), first, last))
                    })
                    .collect();
                Ok(ReadReply::Snapshot {
                    snapshot: Box::new(snapshot),
                    subagents: summaries,
                    sections,
                    focused_child,
                })
            }
            ServerResponse::ChatUpdate { update, .. } => {
                let needs_focused_full = ask.focused_subagent.is_some() && !ask.has_focused_items;
                let needs_seed = cache.1.is_none();
                let needs_edge_refresh = update.children.iter().any(|child| {
                    if child.order.is_empty() {
                        return false;
                    }
                    let first = child.order.first().map(String::as_str);
                    let last = child.order.last().map(String::as_str);
                    let (prev_first, prev_last) = cache
                        .0
                        .get(&child.id)
                        .map_or((None, None), |(_, f, l)| (f.as_deref(), l.as_deref()));
                    let has_change = |target: Option<&str>| {
                        target.is_some_and(|id| {
                            child.changes.iter().any(|change| {
                                let (crate::chat::presentation::ItemChange::Replace(item)
                                | crate::chat::presentation::ItemChange::Append {
                                    item, ..
                                }) = change;
                                item.id == id
                            })
                        })
                    };
                    let has_diagnostic_append = child.changes.iter().any(|change| {
                        matches!(
                            change,
                            crate::chat::presentation::ItemChange::Append { item, suffix, .. }
                                if !suffix.is_empty()
                                    && (lean::may_be_diagnostic_append(item)
                                        || cache.0.get(&child.id).is_some_and(|(summary, _, _)| {
                                            summary.error_items.iter().any(|e| e.id == item.id)
                                        }))
                        )
                    });
                    (first != prev_first && !has_change(first))
                        || (last != prev_last && !has_change(last))
                        || has_diagnostic_append
                });
                drop(cache);
                let seeded = (needs_focused_full || needs_seed || needs_edge_refresh)
                    .then(|| self.snapshot(None))
                    .flatten();
                let focused_full_items = ask.focused_subagent.as_deref().and_then(|focused| {
                    seeded
                        .as_ref()?
                        .subagents
                        .iter()
                        .find(|a| a.id == focused && !a.items.is_empty())
                        .map(|a| a.items.clone())
                });
                let fresh_summaries = seeded.as_ref().map(|snapshot| {
                    snapshot
                        .subagents
                        .iter()
                        .map(|agent| {
                            (
                                agent.id.clone(),
                                (
                                    lean::SubagentSummary::from_subagent(provider, agent),
                                    agent.items.first().map(|item| item.id.clone()),
                                    agent.items.last().map(|item| item.id.clone()),
                                ),
                            )
                        })
                        .collect::<std::collections::HashMap<_, _>>()
                });
                let mut cache = self.0.lean_cache.lock().unwrap_or_else(|p| p.into_inner());
                if cache.1.is_none()
                    && let Some(fresh) = fresh_summaries.as_ref()
                {
                    cache.0 = fresh.clone();
                }
                let next_gen = update.metadata.generation;
                let base_gen = update.base_generation;
                let next_order = update.order.clone();
                let (ref mut summaries, ref prev_entry) = *cache;
                let prev_order = prev_entry
                    .as_ref()
                    .filter(|(cached_gen, _)| *cached_gen == base_gen)
                    .map(|(_, order)| order.as_slice());
                let delta = LeanDelta::from_presentation(
                    provider,
                    update,
                    ask,
                    summaries,
                    prev_order,
                    focused_full_items,
                    fresh_summaries.as_ref(),
                );
                cache.1 = Some((next_gen, next_order));
                Ok(ReadReply::Delta(Box::new(delta)))
            }
            _ => Err(ReadFailure::from(
                "Unexpected retained chat presentation reply".to_owned(),
            )),
        }
    }
    pub(super) fn presentation_by(
        &self,
        id: crate::model::TerminalId,
        after: Option<u64>,
        deadline: Instant,
    ) -> Result<PreparedResponse, ReadFailure> {
        self.recognized_by(after, deadline, |after, deadline| {
            let response = self.read_by("presentation", deadline, |deadline| {
                self.presentation_until(id, after, deadline)
            })?;
            Ok((Scope::Shared, response))
        })
        .map(|(_, response)| response)
    }
    /// What `ask` wants to be shown. A helper that predates the read gives
    /// the window its readers share, wherever that is, and one that ended
    /// left its newest messages.
    pub(in crate::chat::runtime) fn own_window(
        &self,
        ask: &Ask,
    ) -> Result<(Scope, PreparedResponse), ReadFailure> {
        self.recognized_by(ask.after, Instant::now() + READ_WAIT, |after, deadline| {
            let ask = Ask {
                after,
                ..ask.clone()
            };
            // The helper can end between two attempts to ask it.
            self.read_by("own_window", deadline, |deadline| {
                Ok(match self.own_window_ended(&ask) {
                    Some(ended) => Ok(ended),
                    None => self.own_window_until(&ask, deadline)?.map(Ok),
                })
            })?
        })
    }
    /// A transcript read as a reader is shown it.
    fn recognized_by(
        &self,
        after: Option<u64>,
        deadline: Instant,
        read: impl FnMut(Option<u64>, Instant) -> Result<(Scope, PreparedResponse), ReadFailure>,
    ) -> Result<(Scope, PreparedResponse), ReadFailure> {
        let read = self
            .read_recognized_by(after, deadline, read)
            .map(|(scope, mut response)| {
                // Older helpers report idle retirement in resident metadata
                // but omit it from their JSON presentation.
                if let PreparedResponse::Decoded(response) = &mut response
                    && let Some(metadata) = presented(response)
                    && metadata.exited
                    && !metadata.provider_parked
                {
                    let state = self.state();
                    metadata.provider_parked = state.completed && state.provider_parked;
                }
                let response = if self.shows_internal_prompts_as_users() {
                    crate::agent_execution::mailbox::present_internal_prompts(response)
                } else {
                    response
                };
                (scope, response)
            });
        // A read due after another reader's failure stays due after this one
        // succeeds: that reader still needs it.
        if let Err(failure) = &read
            && failure.transient
        {
            self.reread_after(PRESENTATION_RETRY);
        }
        read
    }

    fn read_recognized_by(
        &self,
        mut after: Option<u64>,
        deadline: Instant,
        mut read: impl FnMut(Option<u64>, Instant) -> Result<(Scope, PreparedResponse), ReadFailure>,
    ) -> Result<(Scope, PreparedResponse), ReadFailure> {
        loop {
            let started = Instant::now();
            if self.0.frames.get().is_some() {
                let shared = self
                    .0
                    .receipt_presentation
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                after = after.filter(|&after| !shared.needs_snapshot(after, started));
            }
            let (mut scope, response) = read(after, deadline)?;
            // A window of one reader's own holds other rows than the one
            // readers share, so neither repairs a row for the other.
            let state = match scope {
                Scope::Own { .. } | Scope::Kept | Scope::Ended => {
                    after = None;
                    &self.0.receipt_own_window
                }
                Scope::Shared | Scope::SharedOnly => &self.0.receipt_presentation,
            };
            let lock = || state.lock().unwrap_or_else(|p| p.into_inner());
            // Restored mailbox authority can install the recognizer during
            // the read. Project its result with the authority now available.
            let Some(frames) = self.0.frames.get() else {
                return Ok((scope, response));
            };
            // A row of it can be recognized later, without any change to the
            // helper's own, so the reader is always given them again.
            if let Scope::Own { rows, .. } = &mut scope {
                *rows = 0;
            }
            let sampled = lock().clone();
            let now = Instant::now();
            let crossed_retry = sampled
                .retries
                .at
                .is_some_and(|at| started < at && at <= now);
            if crossed_retry || after.is_some_and(|after| sampled.needs_snapshot(after, now)) {
                // A repair must sample the full window after the retry is
                // due: older reads may have published newer raw generations
                // during the cooldown. Fence in-flight deltas after repair too.
                after = None;
                continue;
            }
            let due = sampled.retries.at.is_none_or(|at| at <= now);
            let repair = after.is_none() && due && !sampled.retries.pending.is_empty();
            let (response, lookup) = frames.recognize_presentation(response, repair, |id| {
                !due && sampled.retries.pending.contains(id)
            });
            let at = {
                let mut state = lock();
                if !Arc::ptr_eq(&state, &sampled) {
                    // A concurrent read changed which raw rows still need to
                    // be published again. Re-read against its latest fence.
                    if Instant::now() >= deadline {
                        return Err(ReadFailure {
                            message: "Courier receipt state changed during the transcript read"
                                .into(),
                            transient: true,
                        });
                    }
                    continue;
                }
                drop(sampled);
                ReceiptPresentation::commit(&mut state, repair, &response, lookup, Instant::now());
                state.retries.at
            };
            if let Some(at) = at {
                self.reread_at(at);
            }
            return Ok((scope, response));
        }
    }
    /// The changed files the panel asked for, from the helper's cached edit
    /// metadata. Like the transcript, the query changes nothing in the
    /// helper, so a connection the live helper breaks off is tried again
    /// within [`READ_WAIT`]; the panel shows a failure that outlasts that.
    pub(in crate::chat::runtime) fn file_query(
        &self,
        command: &crate::chat::Command,
    ) -> Result<Option<crate::chat::FileChangeReply>, ReadFailure> {
        self.file_query_by(command, Instant::now() + READ_WAIT)
    }
    pub(super) fn file_query_by(
        &self,
        command: &crate::chat::Command,
        deadline: Instant,
    ) -> Result<Option<crate::chat::FileChangeReply>, ReadFailure> {
        self.read_by("file_query", deadline, |deadline| {
            self.answer_until("file_query", json!([command]), deadline)
        })
    }
    /// Find text in the helper's transcript. `None` from a helper that
    /// predates the search.
    pub(in crate::chat::runtime) fn find(
        &self,
        request: &crate::chat::find::Request,
    ) -> Result<Option<crate::chat::find::Found>, ReadFailure> {
        if let Some(found) = self.find_saved(request) {
            return found.map(Some);
        }
        self.read_by("find", Instant::now() + READ_WAIT, |deadline| {
            Ok(
                match self.answer_until::<crate::chat::find::Found>(
                    "find",
                    json!([request]),
                    deadline,
                )? {
                    Ok(found) => Ok(Some(found)),
                    Err(refusal) if refusal == UNKNOWN_METHOD => Ok(None),
                    Err(refusal) => Err(refusal),
                },
            )
        })
    }
    /// What the person wrote in the helper's transcript after `since`. `None`
    /// from a helper that predates the question as it is asked now.
    pub(in crate::chat::runtime) fn asked(
        &self,
        since: u64,
    ) -> Result<Option<crate::chat::asked::Asked>, ReadFailure> {
        self.read_by("asked", Instant::now() + READ_WAIT, |deadline| {
            Ok(
                match self.answer_until::<crate::chat::asked::Asked>(
                    crate::chat::asked::METHOD,
                    json!([since]),
                    deadline,
                )? {
                    Ok(asked) => Ok(Some(asked)),
                    Err(refusal) if refusal == UNKNOWN_METHOD => Ok(None),
                    Err(refusal) => Err(refusal),
                },
            )
        })
    }
    /// The conversation with its newest messages; see
    /// [`Handle::newest`](crate::chat::runtime::Handle::newest).
    pub(in crate::chat::runtime) fn newest(&self) -> Result<Snapshot, ReadFailure> {
        let ended = self
            .0
            .final_snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some();
        let read = if ended {
            None
        } else {
            self.read_by("newest", Instant::now() + READ_WAIT, |deadline| {
                Ok(
                    match self.answer_until::<Value>("newest", json!([]), deadline)? {
                        Ok(answer) => Ok(Some(read_newest(answer)?)),
                        Err(refusal) if refusal == UNKNOWN_METHOD => Ok(None),
                        Err(refusal) => Err(refusal),
                    },
                )
            })?
        };
        if let Some(mut snapshot) = read {
            self.state()
                .bind_snapshot(self.0.identity.instance, &mut snapshot);
            self.received(&mut snapshot);
            return Ok(snapshot);
        }
        if let Some(mut snapshot) = self.final_newest() {
            self.received(&mut snapshot);
            return Ok(snapshot);
        }
        // What a helper that predates this read, or did when it ended, can
        // give is the window its readers share, which may end before the
        // newest messages.
        self.snapshot(None)
            .filter(|snapshot| !snapshot.has_later)
            .ok_or_else(|| {
                ReadFailure::from("The conversation's newest messages cannot be read".to_owned())
            })
    }
    /// The final snapshot with the newest messages, where those were published
    /// apart from it.
    fn final_newest(&self) -> Option<Snapshot> {
        let last = self
            .0
            .final_snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()?;
        let newest = self
            .0
            .final_newest
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()?;
        Some(newest.shown_in(&last))
    }
    /// See [`Handle::show_end`](crate::chat::runtime::Handle::show_end).
    pub(in crate::chat::runtime) fn show_end(&self) {
        let awaited = {
            let _publication = self.0.publication.lock().unwrap_or_else(|p| p.into_inner());
            let Some(mut newest) = self.final_newest() else {
                return;
            };
            // A page on its way would move the window off the end again.
            self.0.saved.moved_on();
            // Who has another page stays at it, as that isn't sent anew. Only
            // who waits for the page that won't come now is told.
            let awaited = std::mem::take(&mut newest.history_loading);
            newest.generation += u64::from(awaited);
            *self
                .0
                .final_snapshot
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(newest));
            awaited
        };
        if awaited {
            (self.0.notify)(Update::Presentation);
        }
    }
    /// Make a read-only request until it is answered or `deadline` passes.
    /// `attempt` keeps the helper's refusal, which is returned at once, apart
    /// from a failed exchange. An exchange the live helper did not finish is
    /// tried again and, if it still fails, reported as transient; any other
    /// failure, such as an answer that does not decode, would only repeat.
    fn read_by<T>(
        &self,
        what: &str,
        deadline: Instant,
        mut attempt: impl FnMut(Instant) -> Result<Result<T, String>, String>,
    ) -> Result<T, ReadFailure> {
        let mut pause = RETRANSMIT_DELAY;
        loop {
            let error = match attempt(deadline) {
                Ok(answer) => return answer.map_err(ReadFailure::from),
                Err(error) => error,
            };
            let transient = crate::chat::failure::actor_transport::timed_out(&error).is_some()
                && !self.0.stop.load(Ordering::Acquire)
                && self.0.identity.record.holder.is_current();
            if transient && deadline.saturating_duration_since(Instant::now()) > pause {
                tracing::debug!(%error, what, "a retained read failed; reading again");
                thread::sleep(pause);
                pause = pause.saturating_mul(2).min(Duration::from_secs(1));
                continue;
            }
            if transient {
                tracing::warn!(%error, what, "the live retained helper did not answer a read");
            }
            return Err(ReadFailure {
                message: error,
                transient,
            });
        }
    }
    /// The window `ask` wants of a chat whose helper ended, or `None` while
    /// there is one to ask.
    fn own_window_ended(
        &self,
        ask: &Ask,
    ) -> Option<Result<(Scope, PreparedResponse), ReadFailure>> {
        let last = self
            .0
            .final_snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()?;
        let present = |scope, snapshot: &Snapshot| {
            Some(
                self.final_presentation(snapshot, ask.chat, None)
                    .map(|response| (scope, response))
                    .map_err(ReadFailure::from),
            )
        };
        let snapshot = self.final_newest().unwrap_or_else(|| last.as_ref().clone());
        // The end the helper left opens it, and the rest is read from what
        // the provider saved.
        if ask.opening() && !snapshot.has_later && !self.0.saved.outgrown() {
            if snapshot.has_earlier && self.reads_saved() {
                let scope = Scope::Own {
                    full: false,
                    earlier: crate::chat::find::Earlier::None,
                    rows: 0,
                };
                return present(scope, &snapshot);
            }
        } else {
            match self.own_window_saved(ask) {
                Some(Ok((scope, snapshot))) => return present(scope, &snapshot),
                Some(Err(failure)) if failure.transient => return Some(Err(failure)),
                Some(Err(_)) | None => {}
            }
        }
        present(Scope::Ended, &snapshot)
    }
    /// One read of the window `ask` wants, as [`Self::presentation_until`]
    /// reads the one readers share.
    fn own_window_until(
        &self,
        ask: &Ask,
        deadline: Instant,
    ) -> Result<Result<(Scope, PreparedResponse), String>, String> {
        let codec = if let Some(codec) = self.0.own_window_codec.get() {
            *codec
        } else {
            let codec = match self.answer_until::<bool>(
                "own_window_codec",
                json!([crate::terminal_ipc::PROTOCOL_VERSION]),
                deadline,
            )? {
                Ok(binary) => Some(binary),
                Err(refusal) if refusal == UNKNOWN_METHOD => None,
                Err(refusal) => return Ok(Err(refusal)),
            };
            let _ = self.0.own_window_codec.set(codec);
            codec
        };
        let shared = || {
            self.presentation_until(ask.chat, ask.after, deadline)
                .map(|answer| answer.map(|response| (Scope::SharedOnly, response)))
        };
        match codec {
            None => shared(),
            Some(false) => {
                let present = |ask: &Ask| {
                    self.answer_until::<(reading::Shown, reading::Presented)>(
                        "own_window",
                        json!([ask]),
                        deadline,
                    )
                };
                let mut answer = present(ask)?;
                if matches!(answer, Ok((_, reading::Presented::UnknownChange))) {
                    answer = present(&Ask {
                        after: None,
                        ..ask.clone()
                    })?;
                }
                Ok(match answer {
                    // Which rows a window of an unknown kind has is anybody's
                    // guess, so this reader follows the one all share.
                    Ok((reading::Shown(None), _)) => return shared(),
                    Ok((reading::Shown(Some(scope)), reading::Presented::Known(response))) => {
                        Ok((scope, response.into()))
                    }
                    Ok((_, reading::Presented::UnknownChange)) => Err(ONLY_CHANGES.into()),
                    Err(refusal) => Err(refusal),
                })
            }
            Some(true) => {
                let bytes = match self.encoded_until(
                    "own_window_binary",
                    json!([crate::terminal_ipc::PROTOCOL_VERSION, ask]),
                    deadline,
                )? {
                    Ok(bytes) => bytes,
                    Err(refusal) => return Ok(Err(refusal)),
                };
                let (scope, rest) =
                    postcard::take_from_bytes::<Scope>(&bytes).map_err(|e| e.to_string())?;
                let bytes = rest.to_vec();
                Ok(Ok((
                    scope,
                    PreparedResponse::EncodedChat {
                        chat_id: ask.chat,
                        bytes,
                    },
                )))
            }
        }
    }
    /// A read of `snapshot`, which the helper left as it ended.
    fn final_presentation(
        &self,
        snapshot: &Snapshot,
        id: crate::model::TerminalId,
        after: Option<u64>,
    ) -> Result<PreparedResponse, String> {
        if id != self.0.source.id {
            return Err("Retained presentation names another chat".into());
        }
        if let Some(loss) = &self.state().continuity_loss {
            return Err(loss.reason.clone());
        }
        Ok(ServerResponse::ChatSnapshot {
            chat_id: id,
            snapshot: (after != Some(snapshot.generation)).then(|| snapshot.clone()),
        }
        .into())
    }
    /// One read within `deadline`. The outer error means the exchange
    /// failed; the inner one is the helper's refusal.
    fn presentation_until(
        &self,
        id: crate::model::TerminalId,
        after: Option<u64>,
        deadline: Instant,
    ) -> Result<Result<PreparedResponse, String>, String> {
        // A visible pane can ask for its body after attaching offscreen and
        // evicting it. The exact final publication survives helper teardown.
        let final_snapshot = self
            .0
            .final_snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(snapshot) = final_snapshot {
            return Ok(self.final_presentation(&snapshot, id, after));
        }
        let binary = if let Some(binary) = self.0.binary_codec.get() {
            *binary
        } else {
            let binary = match self.answer_until::<bool>(
                "presentation_codec",
                json!([crate::terminal_ipc::PROTOCOL_VERSION]),
                deadline,
            )? {
                Ok(binary) => binary,
                Err(error) if error == UNKNOWN_METHOD => false,
                Err(error) => return Ok(Err(error)),
            };
            let _ = self.0.binary_codec.set(binary);
            binary
        };
        if !binary {
            let present = |after: Option<u64>| {
                self.answer_until::<Option<reading::Presented>>(
                    "presentation",
                    json!([id, after]),
                    deadline,
                )
            };
            let mut answer = present(after)?;
            if matches!(answer, Ok(Some(reading::Presented::UnknownChange))) {
                answer = present(None)?;
            }
            let response = match answer {
                Ok(Some(reading::Presented::Known(response))) => response,
                Ok(None) => ServerResponse::ChatSnapshot {
                    chat_id: id,
                    snapshot: None,
                },
                Ok(Some(reading::Presented::UnknownChange)) => {
                    return Ok(Err(ONLY_CHANGES.into()));
                }
                Err(refusal) => return Ok(Err(refusal)),
            };
            return self.bind_presented(response.into()).map(Ok);
        }
        match self.encoded_until(
            "presentation_binary",
            json!([crate::terminal_ipc::PROTOCOL_VERSION, id, after]),
            deadline,
        )? {
            Ok(bytes) => self
                .bind_presented(PreparedResponse::EncodedChat { chat_id: id, bytes })
                .map(Ok),
            Err(refusal) => Ok(Err(refusal)),
        }
    }
    /// What the helper answers a read with in the daemon's own encoding,
    /// past the `Result` it comes in. The answer itself stays encoded.
    fn encoded_until(
        &self,
        method: &str,
        args: Value,
        deadline: Instant,
    ) -> Result<Result<Vec<u8>, String>, String> {
        let mut bytes = (|| {
            #[cfg(debug_assertions)]
            super::super::fixture_refusal::hold_read(deadline)?;
            let control =
                registry::connect_until(&self.0.socket, deadline).map_err(|e| e.to_string())?;
            verify_peer(&control, &self.0.identity.record)?;
            deadline_io::send_until(
                &control,
                &Invocation {
                    proof: self.0.proof.clone(),
                    epoch: Some(self.0.epoch),
                    method: method.into(),
                    args,
                },
                deadline,
            )?;
            let bytes = deadline_io::receive_bytes_until(&control, deadline)?;
            verify_replied_peer(&control, &self.0.identity.record)?;
            Ok(bytes)
        })()
        .map_err(|error| interrupted_request(method, error))?;
        // Decode only the Result discriminant/error; the transcript stays encoded.
        let (result, rest) =
            postcard::take_from_bytes::<Result<(), String>>(&bytes).map_err(|e| e.to_string())?;
        if let Err(refusal) = result {
            return Ok(Err(refusal));
        }
        if rest.is_empty() {
            return Ok(Err("Retained presentation omitted its payload".into()));
        }
        let offset = bytes.len() - rest.len();
        bytes.drain(..offset);
        Ok(Ok(bytes))
    }
    /// Shows the requests in what a helper presented under ids cagents makes,
    /// when the helper doesn't. Only such a helper's transcript is decoded.
    fn bind_presented(&self, response: PreparedResponse) -> Result<PreparedResponse, String> {
        let state = self.state();
        if state.binds_requests {
            return Ok(response);
        }
        let mut response = response.decode()?;
        if let Some(metadata) = presented(&mut response) {
            state.bind_snapshot(self.0.identity.instance, metadata);
        }
        Ok(response.into())
    }
    /// Ask the reader to read the conversation again after `delay`, unless
    /// it is already due to sooner.
    pub(super) fn reread_after(&self, delay: Duration) {
        self.reread_at(Instant::now() + delay);
    }

    fn reread_at(&self, at: Instant) {
        let mut reread = self.0.reread_at.lock().unwrap_or_else(|p| p.into_inner());
        if reread.is_none_or(|due| due > at) {
            *reread = Some(at);
            drop(reread);
            self.0.wake.notify();
        }
    }
    /// Tell the reader the conversation changed once a read asked for after a
    /// failure is due, so it reads again.
    pub(super) fn ask_for_due_reread(&self) {
        let due = {
            let mut reread = self.0.reread_at.lock().unwrap_or_else(|p| p.into_inner());
            reread.take_if(|at| *at <= Instant::now()).is_some()
        };
        if due && !self.0.stop.load(Ordering::Acquire) {
            let _publication = self.0.publication.lock().unwrap_or_else(|p| p.into_inner());
            (self.0.notify)(Update::Presentation);
        }
    }
}
impl Server {
    pub(super) fn binary_own_window(
        &mut self,
        request: Invocation,
    ) -> Result<(Scope, ServerResponse), String> {
        validate_attachment(&request, self.epoch, &self.proof, self.close_only)?;
        let (version, ask): (u16, Ask) =
            serde_json::from_value(request.args).map_err(|error| error.to_string())?;
        validate_presentation_codec(version)?;
        self.own_window(&ask)
    }
    pub(super) fn binary_presentation(
        &mut self,
        request: Invocation,
    ) -> Result<ServerResponse, String> {
        validate_attachment(&request, self.epoch, &self.proof, self.close_only)?;
        let (version, id, after) =
            serde_json::from_value(request.args).map_err(|error| error.to_string())?;
        validate_presentation_codec(version)?;
        Ok(self
            .presentation_response(id, after)?
            .unwrap_or(ServerResponse::ChatSnapshot {
                chat_id: id,
                snapshot: None,
            }))
    }
}
