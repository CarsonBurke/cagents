use super::*;

/// A payload table whose primary identity a card owns for life.
pub(super) struct PayloadIdentity {
    /// Refuses a payload identity another card already owns, given the
    /// identity and that card.
    pub(super) claimed: fn(&str, &str) -> StoreError,
    /// Refuses a card's replacement of its stable identity, given the card,
    /// the identity it owns and the one it offered.
    pub(super) replaced: fn(&str, &str, &str) -> StoreError,
    pub(super) card_by_payload: &'static str,
    pub(super) payload_by_card: &'static str,
}

const TERMINAL_PAYLOAD_IDENTITY: PayloadIdentity = PayloadIdentity {
    claimed: |payload, card| invalid_state!("terminal_id {payload} already belongs to card {card}"),
    replaced: |card, stable, payload| {
        invalid_state!("card {card} cannot replace stable terminal_id {stable} with {payload}")
    },
    card_by_payload: "SELECT card_id FROM terminal_recipes WHERE terminal_id = ?1",
    payload_by_card: "SELECT terminal_id FROM terminal_recipes WHERE card_id = ?1",
};

const BROWSER_PAYLOAD_IDENTITY: PayloadIdentity = PayloadIdentity {
    claimed: |payload, card| invalid_state!("browser_id {payload} already belongs to card {card}"),
    replaced: |card, stable, payload| {
        invalid_state!("card {card} cannot replace stable browser_id {stable} with {payload}")
    },
    card_by_payload: "SELECT card_id FROM browser_restore WHERE browser_id = ?1",
    payload_by_card: "SELECT browser_id FROM browser_restore WHERE card_id = ?1",
};

/// Which save of a workspace had which of the changes that its window carries
/// beside the database; see `Carried`. Every save with them writes one, so a
/// workspace stored at another generation was last saved without them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CarriedMark {
    pub(super) generation: u64,
    pub(super) changes: u64,
}

impl CarriedMark {
    fn key(workspace: &str) -> String {
        format!("workspace:{workspace}:carried")
    }

    /// One that can't be read counts as none.
    pub(super) fn read(connection: &Connection, workspace: &str) -> Result<Option<Self>> {
        Ok(metadata(connection, &Self::key(workspace))?
            .and_then(|mark| serde_json::from_str(&mark).ok()))
    }

    pub(super) fn write(self, transaction: &Transaction<'_>, workspace: &str) -> Result<()> {
        set_metadata(transaction, &Self::key(workspace), &to_json(&self)?)
    }

    /// Keeps the mark with a save of `workspace` that isn't one of what its
    /// window shows, and so has nothing to do with what is carried.
    pub(super) fn follow(
        transaction: &Transaction<'_>,
        workspace: &str,
        from: u64,
        to: u64,
    ) -> Result<()> {
        match Self::read(transaction, workspace)? {
            Some(mark) if mark.generation == from => Self {
                generation: to,
                ..mark
            }
            .write(transaction, workspace),
            _ => Ok(()),
        }
    }
}

/// Which save of the window's view had which of the changes that its window
/// carries beside the database; see `Carried`. Every save with them writes
/// one, so a view stored with another value was last saved without them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct WindowViewMark {
    /// The SHA-256 hex digest of `window_view_v1`, or empty when none is stored.
    pub(super) digest: String,
    pub(super) changes: u64,
}

impl WindowViewMark {
    const KEY: &str = "window_view_v1:carried";

    pub(super) fn digest_of(value: Option<&str>) -> String {
        value.map_or_else(String::new, |value| sha256_hex(value.as_bytes()))
    }

    /// One that can't be read counts as none.
    pub(super) fn read(connection: &Connection) -> Result<Option<Self>> {
        Ok(metadata(connection, Self::KEY)?.and_then(|mark| serde_json::from_str(&mark).ok()))
    }

    pub(super) fn write(&self, transaction: &Transaction<'_>) -> Result<()> {
        set_metadata(transaction, Self::KEY, &to_json(self)?)
    }
}

/// `isolate_refused_cards` lets the window commit around an open card whose
/// content storage refuses, as [`save_open_card`] describes; without it, such
/// a card refuses the whole snapshot.
#[cfg(test)]
pub(super) fn save_workspace_transaction(
    transaction: &Transaction<'_>,
    state: &WorkspaceState,
    base: SnapshotBase<'_>,
    offered_cards: &mut OfferedCards,
    isolate_refused_cards: bool,
    prior_changes: bool,
    handoffs: &HashMap<CardId, TerminalId>,
) -> Result<WorkspaceCommit> {
    save_workspace_transaction_cached(
        transaction,
        state,
        base,
        offered_cards,
        None,
        isolate_refused_cards,
        prior_changes,
        handoffs,
    )
    .map(|(commit, _)| commit)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn save_workspace_transaction_cached(
    transaction: &Transaction<'_>,
    state: &WorkspaceState,
    base: SnapshotBase<'_>,
    offered_cards: &mut OfferedCards,
    settled_metadata: Option<&SettledWorkspaceMetadata>,
    isolate_refused_cards: bool,
    prior_changes: bool,
    handoffs: &HashMap<CardId, TerminalId>,
) -> Result<(WorkspaceCommit, Option<SettledWorkspaceMetadata>)> {
    validate_workspace(state)?;
    let data_version = sqlite_data_version(transaction)?;
    let initial_changes = transaction.total_changes();
    let workspace_id = state.id.to_string();
    let stored = transaction
        .prepare_cached(
            "SELECT generation, schema_version, existence_json, focused_card_id
             FROM workspaces WHERE workspace_id = ?1",
        )?
        .query_row([&workspace_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .optional()?;
    let actual = stored
        .as_ref()
        .map(|(generation, ..)| i64_to_u64(*generation, "stored generation"))
        .transpose()?;
    check_generation("workspace", state.id, base.workspace, actual)?;
    let prev = settled_metadata.filter(|prev| {
        prev.data_version == data_version
            && prev.total_changes == initial_changes
            && actual == Some(prev.workspace_generation)
    });
    let stored_existence = stored
        .as_ref()
        .map(|(_, _, existence, _)| from_json("entity existence", existence))
        .transpose()?;
    let existence_changed = stored_existence.as_ref() != Some(&state.existence);
    reject_tombstone_resurrection(stored_existence, &state.existence, || {
        invalid_state!("tombstoned workspace {} cannot be resurrected", state.id)
    })?;
    let timestamp = now_unix_ms();
    let schema_version = i64::from(state.schema_version);
    let mut focused = state.focused.map(|id| id.to_string());
    let write_workspace = |focused: Option<&str>| -> Result<u64> {
        let generation = next_generation(base.workspace, "workspace", state.id)?;
        transaction
            .prepare_cached(UPSERT_WORKSPACE)?
            .execute(params![
                workspace_id,
                u64_to_i64(generation, "workspace generation")?,
                schema_version,
                to_json(&state.existence)?,
                focused,
                timestamp,
            ])?;
        Ok(generation)
    };
    // Cards need a parent row on their first save. Existing workspaces can
    // wait until the snapshot has settled to know whether anything changed.
    let inserted = if stored.is_none() {
        Some(write_workspace(focused.as_deref())?)
    } else {
        None
    };
    let before_navigation = transaction.total_changes();
    let mut metadata_dirty = prev.is_none();
    if prev.is_none_or(|prev| prev.active_worktree != state.active_worktree) {
        metadata_dirty = true;
        set_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:active_worktree"),
            &to_json(&state.active_worktree)?,
        )?;
    }
    if prev.is_none_or(|prev| prev.worktree_focus != state.worktree_focus) {
        metadata_dirty = true;
        set_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:worktree_focus"),
            &ordered_map_json(&state.worktree_focus)?,
        )?;
    }
    if prev.is_none_or(|prev| prev.project_order != state.project_order) {
        metadata_dirty = true;
        set_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:project_order"),
            &to_json(&state.project_order)?,
        )?;
    }
    if prev.is_none_or(|prev| prev.channels != state.channels) {
        metadata_dirty = true;
        set_json_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:{CHANNELS_FIELD}"),
            &state.channels,
        )?;
    }
    if prev.is_none_or(|prev| prev.active_channel != state.active_channel) {
        metadata_dirty = true;
        set_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:{ACTIVE_CHANNEL_FIELD}"),
            &to_json(&state.active_channel)?,
        )?;
    }
    if prev.is_none_or(|prev| prev.card_scopes != *state.card_scopes) {
        metadata_dirty = true;
        set_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:card_scopes"),
            &ordered_map_json(&state.card_scopes)?,
        )?;
    }
    if prev.is_none_or(|prev| prev.workspace_history != state.workspace_history) {
        metadata_dirty = true;
        set_json_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:workspace_history"),
            &state.workspace_history,
        )?;
    }
    if prev.is_none_or(|prev| prev.bot_pages != state.bot_pages) {
        metadata_dirty = true;
        set_json_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:bot_pages"),
            &state.bot_pages,
        )?;
    }
    if prev.is_none_or(|prev| prev.bot_runs != state.bot_runs) {
        metadata_dirty = true;
        set_json_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:bot_runs"),
            &state.bot_runs,
        )?;
    }
    // Written by one release only; nothing reads it any more. Once cleared on
    // the first save of a settled connection, it never needs to run again.
    if prev.is_none() {
        transaction
            .prepare_cached("DELETE FROM metadata WHERE key = ?1")?
            .execute([format!(
                "workspace:{workspace_id}:navigation:workspace_visits"
            )])?;
    }
    if prev.is_none_or(|prev| prev.agent_updates != state.agent_updates) {
        metadata_dirty = true;
        set_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:agent_updates"),
            &to_json(&state.agent_updates)?,
        )?;
    }
    let existing = existing_cards(transaction, &workspace_id)?;
    let incoming_ids = state
        .cards
        .iter()
        .map(|card| card.id)
        .collect::<BTreeSet<_>>();
    // A card the window could not restore was never in its snapshot to leave
    // out, so its absence closes nothing and takes back nothing written in it.
    let unrestored = existing
        .iter()
        .filter(|(id, stored)| {
            !incoming_ids.contains(*id)
                && offered_cards
                    .unrestored
                    .get(*id)
                    .is_some_and(|unrestored| unrestored.holds(state.id, stored))
        })
        .map(|(id, _)| *id)
        .collect::<BTreeSet<_>>();
    let same_unrestored = prev.is_some_and(|prev| prev.unrestored == unrestored);
    if !same_unrestored {
        metadata_dirty = true;
    }
    // Only an open chat can come back to show what its provider held.
    let open_chats = state.cards.open_chats();
    let folded = held_queue::Folded::of(state, |id| open_chats.contains_key(id));
    let before_user_authored = transaction.total_changes();
    if !same_unrestored || prev.is_none_or(|prev| prev.chat_drafts != *folded.drafts) {
        metadata_dirty = true;
        set_chat_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:chat_drafts"),
            folded.drafts.as_ref(),
            &unrestored,
        )?;
    }
    if !same_unrestored
        || prev.is_none_or(|prev| prev.chat_draft_attachments != *folded.attachments)
    {
        metadata_dirty = true;
        set_chat_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:chat_draft_attachments"),
            folded.attachments.as_ref(),
            &unrestored,
        )?;
    }
    if !same_unrestored || prev.is_none_or(|prev| prev.chat_draft_deliveries != *folded.deliveries)
    {
        metadata_dirty = true;
        set_chat_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:chat_draft_deliveries"),
            folded.deliveries.as_ref(),
            &unrestored,
        )?;
    }
    if !same_unrestored || prev.is_none_or(|prev| prev.chat_drafts_sending != *folded.sending) {
        metadata_dirty = true;
        set_chat_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:chat_drafts_sending"),
            folded.sending.as_ref(),
            &unrestored,
        )?;
    }
    let models = state
        .chat_draft_models
        .iter()
        .filter(|(id, model)| {
            open_chats
                .get(id)
                .is_some_and(|session| model.applies_to(session))
        })
        .map(|(id, model)| (*id, model.clone()))
        .collect::<HashMap<_, _>>();
    if !same_unrestored || prev.is_none_or(|prev| prev.chat_draft_models != models) {
        metadata_dirty = true;
        set_chat_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:chat_draft_models"),
            &models,
            &unrestored,
        )?;
    }
    let next_choices = state
        .chat_next_choices
        .iter()
        .filter(|(id, next)| {
            open_chats
                .get(id)
                .is_some_and(|session| next.applies_to(session))
        })
        .map(|(id, next)| (*id, next.clone()))
        .collect::<HashMap<_, _>>();
    if !same_unrestored || prev.is_none_or(|prev| prev.chat_next_choices != next_choices) {
        metadata_dirty = true;
        set_chat_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:chat_next_choices"),
            &next_choices,
            &unrestored,
        )?;
    }
    let waiting = state
        .chat_waiting_messages
        .iter()
        .filter_map(|(id, queue)| {
            let source = open_chats.get(id)?;
            let mut queue = queue.clone();
            queue.messages.truncate(crate::chat::QueuedMessage::LIMIT);
            queue.restored = queue.restored.filter(|receipt| receipt.source == source.id);
            (!queue.is_empty()).then(|| (*id, StoredWaitingQueue::for_save(queue)))
        })
        .collect::<HashMap<_, _>>();
    if !same_unrestored || prev.is_none_or(|prev| prev.chat_waiting_messages != waiting) {
        metadata_dirty = true;
        set_chat_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:chat_waiting_messages"),
            &waiting,
            &unrestored,
        )?;
    }
    if !same_unrestored || prev.is_none_or(|prev| prev.chat_update_held != folded.held) {
        metadata_dirty = true;
        set_chat_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:chat_update_held"),
            &folded.held,
            &unrestored,
        )?;
    }
    if !same_unrestored || prev.is_none_or(|prev| prev.chat_reader_held != folded.reader_held) {
        metadata_dirty = true;
        set_chat_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:chat_reader_held"),
            &folded.reader_held,
            &unrestored,
        )?;
    }
    let unconfirmed = state
        .chat_unconfirmed
        .iter()
        .filter(|(id, messages)| open_chats.contains_key(*id) && !messages.is_empty())
        .map(|(id, messages)| (*id, messages.clone()))
        .collect::<HashMap<_, _>>();
    if !same_unrestored || prev.is_none_or(|prev| prev.chat_unconfirmed != unconfirmed) {
        metadata_dirty = true;
        set_chat_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:chat_unconfirmed"),
            &unconfirmed,
            &unrestored,
        )?;
    }
    if prev.is_none_or(|prev| prev.recovered_chat_prompts != state.recovered_chat_prompts) {
        metadata_dirty = true;
        set_json_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:recovered_chat_prompts"),
            &state.recovered_chat_prompts,
        )?;
    }
    let (kept_unconfirmed, kept_drafts) = if state.kept_chat_drafts.is_empty()
        && prev.is_some_and(|prev| {
            prev.kept_chat_unconfirmed.is_empty() && prev.kept_chat_drafts.is_empty()
        }) {
        (HashMap::new(), HashMap::new())
    } else {
        let mut kept_drafts = state
            .kept_chat_drafts
            .iter()
            .filter(|(id, draft)| !open_chats.contains_key(id) || draft.keeps_queue_at_origin())
            .map(|(id, draft)| (*id, draft.clone()))
            .collect::<HashMap<_, _>>();
        crate::model::KeptChatDraft::retain_recent(&mut kept_drafts, timestamp);
        let kept_unconfirmed = StoredKeptUnconfirmed::for_save(&kept_drafts);
        if prev.is_none_or(|prev| prev.kept_chat_unconfirmed != kept_unconfirmed) {
            metadata_dirty = true;
            set_map_metadata(
                transaction,
                &format!("workspace:{workspace_id}:navigation:kept_chat_unconfirmed"),
                &kept_unconfirmed,
            )?;
        }
        let kept_drafts: HashMap<_, _> = kept_drafts
            .into_iter()
            .map(|(card, draft)| (card, StoredKeptChatDraft::for_save(draft)))
            .collect();
        if prev.is_none_or(|prev| prev.kept_chat_drafts != kept_drafts) {
            metadata_dirty = true;
            set_map_metadata(
                transaction,
                &format!("workspace:{workspace_id}:navigation:kept_chat_drafts"),
                &kept_drafts,
            )?;
        }
        (kept_unconfirmed, kept_drafts)
    };
    if prev.is_none_or(|prev| prev.unsent_text != state.unsent_text) {
        metadata_dirty = true;
        let unsent_text = unsent_text_key(&workspace_id);
        // What a newer build wrote stays for it until there is other text to keep.
        let unread = state.unsent_text.is_empty()
            && metadata(transaction, &unsent_text)?.is_some_and(|value| {
                from_json::<crate::model::UnsentText>("workspace unsent text", &value).is_err()
            });
        if !unread {
            set_json_metadata(transaction, &unsent_text, &state.unsent_text)?;
        }
    }
    let mut user_authored_changed = transaction.total_changes() != before_user_authored;
    if prev.is_none_or(|prev| prev.stopping_chats != state.stopping_chats) {
        metadata_dirty = true;
        set_json_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:stopping_chats"),
            &state.stopping_chats,
        )?;
    }
    // Under a key of its own, outside the navigation fields, so nothing that
    // reads or copies those, and no older build, sees another device's
    // channels. A window that shows one device writes nothing.
    if prev.is_none_or(|prev| prev.device_layouts != state.device_layouts) {
        metadata_dirty = true;
        save_device_layouts(transaction, &device_layouts_key(&workspace_id), state)?;
    }
    if prev.is_none_or(|prev| {
        prev.pending_chat_close_acknowledgements != state.pending_chat_close_acknowledgements
    }) {
        metadata_dirty = true;
        set_json_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:pending_chat_close_acknowledgements"),
            &state.pending_chat_close_acknowledgements,
        )?;
    }
    if prev.is_none_or(|prev| prev.closed_card_devices != state.closed_card_devices) {
        metadata_dirty = true;
        set_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:closed_card_devices"),
            &to_json(&state.closed_card_devices)?,
        )?;
    }
    if prev.is_none_or(|prev| prev.pending_chat_pane_removals != state.pending_chat_pane_removals) {
        metadata_dirty = true;
        set_map_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:pending_chat_pane_removals"),
            &state.pending_chat_pane_removals,
        )?;
    }
    if prev.is_none_or(|prev| prev.pending_pane_closes != state.pending_pane_closes) {
        metadata_dirty = true;
        set_map_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:pending_pane_closes"),
            &state.pending_pane_closes,
        )?;
    }
    if prev.is_none_or(|prev| prev.releasing_terminals != state.releasing_terminals) {
        metadata_dirty = true;
        set_json_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:releasing_terminals"),
            &state.releasing_terminals,
        )?;
    }
    if prev.is_none_or(|prev| prev.deferred_pane_removals != state.deferred_pane_removals) {
        metadata_dirty = true;
        set_map_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:deferred_pane_removals"),
            &state.deferred_pane_removals,
        )?;
    }
    if prev.is_none_or(|prev| prev.repository_navigation != state.repository_navigation) {
        metadata_dirty = true;
        set_map_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:repository_navigation"),
            &state.repository_navigation,
        )?;
    }
    if prev.is_none_or(|prev| prev.workspace_model_identity != state.workspace_model_identity) {
        metadata_dirty = true;
        set_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:workspace_model_identity"),
            &to_json(&state.workspace_model_identity)?,
        )?;
    }

    let pending: HashMap<CardId, crate::chat::Session> = state
        .pending_chat_admissions
        .iter()
        .filter(|(id, source)| open_chats.get(*id) == Some(source))
        .map(|(id, source)| (*id, source.clone()))
        .collect();
    if prev.is_none_or(|prev| prev.pending_chat_admissions != pending) {
        metadata_dirty = true;
        set_map_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:pending_chat_admissions"),
            &pending,
        )?;
    }
    if prev.is_none_or(|prev| prev.local_only_cards != state.local_only_cards) {
        metadata_dirty = true;
        set_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:local_only_cards"),
            &ordered_set_json(&state.local_only_cards)?,
        )?;
    }
    let history_chat_readers: HashMap<CardId, crate::model::SavedHistoryChat> = state
        .history_chat_readers
        .iter()
        .filter(|(card, reader)| {
            state.local_only_cards.contains(card)
                && open_chats
                    .get(*card)
                    .is_some_and(|source| source.id == reader.id())
        })
        .map(|(card, reader)| (*card, reader.clone()))
        .collect();
    if prev.is_none_or(|prev| prev.history_chat_readers != history_chat_readers) {
        metadata_dirty = true;
        set_map_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:history_chat_readers"),
            &history_chat_readers,
        )?;
    }
    if prev.is_none_or(|prev| prev.pending_terminal_creations != state.pending_terminal_creations) {
        metadata_dirty = true;
        set_metadata(
            transaction,
            &format!("workspace:{workspace_id}:navigation:pending_terminal_creations"),
            &ordered_set_json(&state.pending_terminal_creations)?,
        )?;
    }
    let mut changed = prior_changes || before_navigation != transaction.total_changes();

    let mut card_generations = BTreeMap::new();
    let mut refused = Vec::new();

    for (ordinal, card) in state.cards.iter().enumerate() {
        let expected = base.cards.get(&card.id).copied().unwrap_or(0);
        let unreadable;
        let mut stored = existing.get(&card.id);
        if let Some(row) = stored {
            let failed_restore = row.existence.is_open()
                && offered_cards
                    .unrestored
                    .get(&card.id)
                    .is_some_and(|unrestored| unrestored.holds(state.id, row));
            // Retry the legacy row only for an open projection or an explicit
            // close of that projection before its first save.
            let repairs_absence = row.snapshot_absence
                && (card.existence.is_open() || is_explicit_close(&card.existence))
                && snapshot_payload_is_unreadable(transaction, card.id, row)
                    .map_err(|error| error.in_card(card.id))?;
            if failed_restore || repairs_absence {
                unreadable = ExistingCard {
                    unreadable: true,
                    verified_handoff_source: handoffs.get(&card.id).copied(),
                    ..*row
                };
                stored = Some(&unreadable);
            }
        }
        let generation = if card.existence.is_open() {
            save_open_card(
                transaction,
                (state.id, &workspace_id),
                ordinal,
                card,
                expected,
                stored,
                timestamp,
                isolate_refused_cards.then_some(&mut refused),
                &mut offered_cards.settled,
            )
        } else {
            save_closed_card(
                transaction,
                (state.id, &workspace_id),
                ordinal,
                card,
                expected,
                stored,
                timestamp,
                offered_cards,
            )
        }
        .map_err(|error| error.in_card(card.id))?;
        // SQLite's total_changes includes writes rolled back to a savepoint.
        // The settled generation describes what the snapshot will commit.
        changed |= generation != stored.map_or(0, |row| row.generation);
        card_generations.insert(card.id, generation);
    }
    // A refused card keeps what storage holds for it, which may be its
    // tombstone, and the window cannot be stored focusing a closed card.
    if let Some(id) = state.focused
        && refused
            .iter()
            .any(|error| matches!(error, StoreError::Card { card, .. } if *card == id))
        && existing
            .get(&id)
            .is_some_and(|stored| !stored.existence.is_open())
    {
        focused = None;
    }

    for (card_id, stored) in &existing {
        if incoming_ids.contains(card_id) {
            continue;
        }
        // It keeps its row, open and unchanged, for a later offer of the card
        // to replace.
        if unrestored.contains(card_id) {
            card_generations.insert(*card_id, stored.generation);
            continue;
        }
        let tombstone = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: timestamp,
                reason: Some(SNAPSHOT_ABSENCE_REASON.into()),
            },
        };
        let generation = tombstone_card(transaction, *card_id, stored, &tombstone, timestamp)?;
        changed |= generation != stored.generation;
        card_generations.insert(*card_id, generation);
    }
    // A queue may name more messages than the draft accepted. Keep just the
    // IDs its recipient saved, after both open and closed cards have settled.
    let mut drafted = HashMap::new();
    if !state.drafted_chat_queues.is_empty() {
        for card in &state.cards {
            let Some(receipt) = state.drafted_chat_queues.get(&card.id) else {
                continue;
            };
            if offered_cards.refused.contains_key(&card.id)
                || refused.iter().any(
                    |error| matches!(error, StoreError::Card { card: id, .. } if *id == card.id),
                )
                || (!card.existence.is_open() && !kept_drafts.contains_key(&card.id))
            {
                continue;
            }
            if let Some(saved) = receipt.for_save(state, card) {
                drafted.insert(card.id, saved);
            }
        }
    }
    let key = drafted_queues_key(&workspace_id);
    if !drafted.is_empty() || metadata(transaction, &key)?.is_some_and(|old| old != "{}") {
        let before = transaction.total_changes();
        set_chat_metadata(transaction, &key, &drafted, &unrestored)?;
        changed |= transaction.total_changes() != before;
    }
    // A final receipt can be suppressed only after its destination can be
    // recovered from this same commit. In particular, a separately refused
    // card or a not-yet-saved reopen placeholder cannot consume the queue.
    if !state.returned_chat_queues.is_empty() {
        let mut checkpoint = transaction.prepare_cached(
            "INSERT INTO returned_chat_queues (origin_card_id, source_terminal_id, queue_fingerprint)
             SELECT card_id, ?2, ?3 FROM cards
             WHERE card_id = ?1 AND kind_tag = 'chat'
                AND CASE WHEN json_valid(content_json) THEN json_extract(content_json, '$.id')
                    END = ?2
             ON CONFLICT(origin_card_id, source_terminal_id, queue_fingerprint) DO NOTHING",
        )?;
        for (origin, sources) in &state.returned_chat_queues {
            for ((source, fingerprint), recipient) in sources {
                let Some(recipient) = recipient else {
                    continue;
                };
                if open_chats.contains_key(recipient)
                    && !refused.iter().any(
                        |error| matches!(error, StoreError::Card { card, .. } if card == recipient),
                    )
                    && (state.chat_drafts.contains_key(recipient)
                        || state.chat_draft_attachments.contains_key(recipient)
                        || waiting
                            .get(recipient)
                            .is_some_and(|queue| !queue.queue.messages.is_empty()))
                {
                    let inserted_queue = checkpoint.execute(params![
                        origin.to_string(),
                        source.to_string(),
                        fingerprint.as_slice()
                    ])? != 0;
                    changed |= inserted_queue;
                    user_authored_changed |= inserted_queue;
                }
            }
        }
    }
    // A card this workspace no longer offers has nothing left to skip,
    // whether its row was tombstoned above, never stored or has moved on.
    // What this connection remembers for a workspace is bounded by the
    // snapshot it saved last for it; other workspaces keep theirs.
    let offered = |workspace: WorkspaceId, card: &CardId| {
        workspace != state.id || incoming_ids.contains(card)
    };
    offered_cards
        .settled
        .retain(|card, settled| offered(settled.workspace, card));
    offered_cards
        .refused
        .retain(|card, refused| offered(refused.workspace, card));
    // A row written since it was found undecodable, by this snapshot or an
    // earlier one, carries a later generation and is an ordinary card now.
    // Whether this transaction commits does not matter: the generation read
    // here was committed before it began.
    offered_cards.unrestored.retain(|card, unrestored| {
        unrestored.workspace != state.id
            || existing
                .get(card)
                .is_some_and(|stored| unrestored.holds(state.id, stored))
    });

    let workspace_wrote = inserted.is_some()
        || changed
        || existence_changed
        || stored.is_some_and(|(_, schema, _, saved_focus)| {
            schema != schema_version || saved_focus != focused
        });
    let generation = if let Some(inserted) = inserted {
        inserted
    } else if workspace_wrote {
        write_workspace(focused.as_deref())?
    } else {
        base.workspace
    };
    // Also where nothing changed: what was carried may have come and gone.
    let before_carried_mark = transaction.total_changes();
    if let Some(changes) = state.carried {
        CarriedMark {
            generation,
            changes,
        }
        .write(transaction, &workspace_id)?;
    }
    let carried_mark_wrote = transaction.total_changes() != before_carried_mark;
    let wrote = workspace_wrote || carried_mark_wrote;
    let next_metadata = metadata_dirty.then(|| SettledWorkspaceMetadata {
        data_version,
        total_changes: 0,
        workspace_generation: generation,
        active_worktree: state.active_worktree.clone(),
        worktree_focus: state.worktree_focus.clone(),
        project_order: state.project_order.clone(),
        channels: state.channels.clone(),
        active_channel: state.active_channel,
        card_scopes: (*state.card_scopes).clone(),
        workspace_history: state.workspace_history.clone(),
        bot_pages: state.bot_pages.clone(),
        bot_runs: state.bot_runs.clone(),
        agent_updates: state.agent_updates.clone(),
        unrestored,
        chat_drafts: folded.drafts.into_owned(),
        chat_draft_attachments: folded.attachments.into_owned(),
        chat_draft_deliveries: folded.deliveries.into_owned(),
        chat_drafts_sending: folded.sending.into_owned(),
        chat_draft_models: models,
        chat_next_choices: next_choices,
        chat_waiting_messages: waiting,
        chat_update_held: folded.held,
        chat_reader_held: folded.reader_held,
        chat_unconfirmed: unconfirmed,
        recovered_chat_prompts: state.recovered_chat_prompts.clone(),
        kept_chat_unconfirmed: kept_unconfirmed,
        kept_chat_drafts: kept_drafts,
        unsent_text: state.unsent_text.clone(),
        stopping_chats: state.stopping_chats.clone(),
        device_layouts: state.device_layouts.clone(),
        pending_chat_close_acknowledgements: state.pending_chat_close_acknowledgements.clone(),
        closed_card_devices: state.closed_card_devices.clone(),
        pending_chat_pane_removals: state.pending_chat_pane_removals.clone(),
        pending_pane_closes: state.pending_pane_closes.clone(),
        releasing_terminals: state.releasing_terminals.clone(),
        deferred_pane_removals: state.deferred_pane_removals.clone(),
        repository_navigation: state.repository_navigation.clone(),
        workspace_model_identity: state.workspace_model_identity,
        pending_chat_admissions: pending,
        local_only_cards: state.local_only_cards.clone(),
        history_chat_readers,
        pending_terminal_creations: state.pending_terminal_creations.clone(),
    });
    Ok((
        WorkspaceCommit {
            generation,
            card_generations,
            refused,
            wrote,
            user_authored_changed,
        },
        next_metadata,
    ))
}

/// Stores what the window holds for each chat under `key`, keeping unknown
/// fields on shown chats' existing entries and leaving what is stored there for
/// the cards in `unrestored`, which the window never showed.
fn set_chat_metadata<V: Serialize + DeserializeOwned>(
    transaction: &Transaction<'_>,
    key: &str,
    entries: &HashMap<CardId, V>,
    unrestored: &BTreeSet<CardId>,
) -> Result<()> {
    use serde_json::value::RawValue;

    if unrestored.is_empty() {
        return set_map_metadata(transaction, key, entries);
    }
    let stored = metadata(transaction, key)?;
    let stored_map = match stored.as_deref() {
        Some(value) => from_json::<BTreeMap<CardId, Box<RawValue>>>("chat navigation", value)
            .unwrap_or_else(|error| {
                // Failing here would leave every other pane unsaved as well.
                tracing::warn!(key, %error, "could not keep what is stored for unrestored chats");
                BTreeMap::new()
            }),
        None => BTreeMap::new(),
    };
    let mut merged = BTreeMap::new();
    for (id, entry) in entries {
        if unrestored.contains(id) {
            continue;
        }
        let json = match stored_map.get(id) {
            Some(stored_raw) => keep_unknown(stored_raw.get(), entry)?,
            None => to_json(entry)?,
        };
        merged.insert(*id, RawValue::from_string(json)?);
    }
    for (id, entry) in stored_map {
        if unrestored.contains(&id) {
            merged.insert(id, entry);
        }
    }
    let merged_json = to_json(&merged)?;
    if stored.as_deref() == Some(merged_json.as_str()) {
        return Ok(());
    }
    set_metadata(transaction, key, &merged_json)
}

/// Runs a savepoint statement. Every card of every flush passes through one,
/// so the statement is prepared once per connection rather than parsed anew.
fn savepoint(transaction: &Transaction<'_>, statement: &str) -> Result<()> {
    transaction.prepare_cached(statement)?.execute([])?;
    Ok(())
}

/// Writes a card the snapshot holds open.
///
/// A card offered as this connection last settled it, over the row that
/// settlement left, is what [`save_card`] would find unchanged, and is passed
/// over without serializing it again; see [`SettledCard`]. Anything else is
/// written, and what storage then holds is remembered in `settled`.
///
/// Storage refuses content that would break what a stored card promises - a
/// conversation re-pointed without its replacement, a conversion it cannot
/// make. Each snapshot is the whole window, so refusing it for one such card
/// would leave every other pane's changes unsaved for as long as that card
/// stays as it is. With `refused`, a card storage already holds instead keeps
/// exactly what is stored for it, generation included, and the rest of the
/// window commits. The refusal is returned in `refused` so the writer goes on
/// reporting the card until a later snapshot saves it or closes it. Without
/// it, the refusal refuses the snapshot.
///
/// Only content is isolated this way. A stale base still fails the snapshot,
/// which the writer rebases, and a card storage has never held has nothing to
/// keep, so its refusal still refuses the window. A card kept this way also
/// keeps the terminal or browser it holds, so a later card in the same
/// snapshot that takes that identity over is refused in turn.
#[allow(clippy::too_many_arguments)]
fn save_open_card(
    transaction: &Transaction<'_>,
    (workspace, workspace_id): (WorkspaceId, &str),
    ordinal: usize,
    card: &CardState,
    expected: u64,
    stored: Option<&ExistingCard>,
    timestamp: i64,
    refused: Option<&mut Vec<StoreError>>,
    settled: &mut HashMap<CardId, SettledCard>,
) -> Result<u64> {
    if let Some(stored) = stored
        && settled
            .get(&card.id)
            .is_some_and(|settled| settled.holds(workspace, ordinal, card, expected, stored))
    {
        return Ok(expected);
    }
    let write = |stored: Option<&ExistingCard>| {
        save_card(
            transaction,
            workspace_id,
            ordinal,
            card,
            expected,
            stored,
            timestamp,
        )
    };
    let saved = match (stored, refused) {
        (Some(stored), Some(refused)) => {
            savepoint(transaction, "SAVEPOINT open_card")?;
            match write(Some(stored)) {
                Err(error) if error.refuses_content() => {
                    savepoint(transaction, "ROLLBACK TO open_card")?;
                    savepoint(transaction, "RELEASE open_card")?;
                    refused.push(error.in_card(card.id));
                    return Ok(stored.generation);
                }
                written => {
                    savepoint(transaction, "RELEASE open_card")?;
                    written?
                }
            }
        }
        (stored, _) => write(stored)?,
    };
    // Recorded before the transaction commits, which is sound for the reason
    // `SettledCard` gives: it is trusted only while the row carries the
    // fingerprint written here.
    settled.insert(
        card.id,
        SettledCard {
            workspace,
            ordinal,
            card: card.clone(),
            content_hash: saved.content_hash,
        },
    );
    Ok(saved.generation)
}

/// A card row as [`save_card`] left it.
pub(super) struct SavedCard {
    pub(super) generation: u64,
    /// The fingerprint the row carries, which describes the card just offered.
    pub(super) content_hash: i64,
}

/// Writes one card of a workspace snapshot, returning what storage holds for it
/// afterwards.
pub(super) fn save_card(
    transaction: &Transaction<'_>,
    workspace_id: &str,
    ordinal: usize,
    card: &CardState,
    expected: u64,
    stored: Option<&ExistingCard>,
    timestamp: i64,
) -> Result<SavedCard> {
    let kind = card_kind(&card.kind);
    let card_id = card.id.to_string();

    if stored.is_none() {
        // Only a card this workspace has never owned can collide with a row
        // belonging to another workspace; every stored card is ours by
        // construction, which keeps this lookup off the steady-state path
        // entirely.
        if let Some(other) = transaction
            .prepare_cached(SELECT_CARD_WORKSPACE)?
            .query_row([&card_id], |row| row.get::<_, String>(0))
            .optional()?
            && other != workspace_id
        {
            return Err(invalid_state!(
                "card {card_id} already belongs to workspace {other}"
            ));
        }
    }

    let resurrection = || {
        StoreError::InvalidState(Violation::new(
            CARD_RESURRECTION,
            format!("tombstoned card {card_id} cannot be resurrected"),
        ))
    };
    // A chat an earlier snapshot only left out, as the pane of an automation's
    // finished run is when its next run takes the place, was closed by nobody,
    // so the window can show it again. A left-out or retracted terminal may
    // likewise return as a chat, subject to `validate_card_conversion` below.
    let returns = stored.is_some_and(|stored| {
        card.existence.is_open()
            && stored.snapshot_absence
            && !stored.unreadable
            && kind == PersistedCardKind::Chat
            && (stored.kind == PersistedCardKind::Chat
                || (stored.kind == PersistedCardKind::Terminal && !stored.has_content))
    });
    if let Some(stored) = stored {
        if stored.existence == StoredExistence::Closed
            && !matches!(card.existence, Existence::Closed { .. })
            && !returns
            && !(card.existence.is_open() && stored.snapshot_absence && stored.unreadable)
        {
            return Err(resurrection());
        }
        if expected != stored.generation {
            return Err(StoreError::StaleGeneration {
                entity: format!("card {card_id}"),
                expected,
                actual: stored.generation,
            });
        }
        if stored.kind != kind {
            validate_card_conversion(transaction, card, stored)
                // A closed terminal that cannot become this chat stays closed,
                // which fails no save barrier, rather than being refused as an
                // edit.
                .map_err(|error| {
                    if returns && error.refuses_content() {
                        resurrection()
                    } else {
                        error
                    }
                })?;
        }
    } else if expected != 0 {
        return Err(StoreError::StaleGeneration {
            entity: format!("new card {card_id}"),
            expected,
            actual: 0,
        });
    }
    let mut write = CardWrite::build(workspace_id, &card_id, ordinal, card, kind)?;
    // Every value this write would bind, apart from `generation` and
    // `updated_at_unix_ms`, is already stored byte for byte. Both of those
    // columns describe the last *content* change, so leaving the rows untouched
    // is not an approximation of the write — it is the write, with zero dirtied
    // pages and zero WAL frames.
    let unchanged = stored.is_some_and(|stored| {
        !stored.unreadable && stored.content_hash == Some(write.content_hash)
    });
    let stored_chat = if let CardKind::Chat(session) = &card.kind {
        // A conversation offered exactly as stored cannot have changed its
        // identity, so only a changed one is compared with the stored row.
        validate_chat_identity_with_stored(
            transaction,
            card.id,
            session,
            stored.filter(|_| !unchanged),
        )
        // One returning with another conversation stays closed, which
        // fails no save barrier, rather than being refused as an edit.
        .map_err(|error| {
            if returns && error.refuses_content() {
                resurrection()
            } else {
                error
            }
        })?
    } else {
        None
    };
    if unchanged {
        return Ok(SavedCard {
            generation: expected,
            content_hash: write.content_hash,
        });
    }
    if let Some(stored) = stored
        && !stored.unreadable
        && stored.kind == kind
        && merge_stored_card_unknown(transaction, card, stored_chat, &mut write)?
    {
        write.rehash(workspace_id, &card_id, card, kind);
        if stored.content_hash == Some(write.content_hash) {
            return Ok(SavedCard {
                generation: expected,
                content_hash: write.content_hash,
            });
        }
    }
    if stored.is_some_and(|stored| stored.unreadable) {
        // The record restore could not decode is about to be replaced, which
        // the restore warning promised to keep until now; say so for every
        // kind of card, whether or not any check was skipped on the way.
        tracing::warn!(
            card = %card.id,
            kind = kind.as_str(),
            stored_generation = expected,
            "replacing a card record that could not be restored with the copy offered for it"
        );
    }

    let card_generation = next_generation(expected, "card", card.id)?;
    transaction.prepare_cached(UPSERT_CARD)?.execute(params![
        card_id,
        workspace_id,
        write.ordinal,
        u64_to_i64(card_generation, "card generation")?,
        card.title,
        f64::from(card.width_fraction),
        write.existence_json,
        kind.as_str(),
        write.content_json,
        write.content_hash,
        timestamp,
    ])?;
    if let CardKind::Terminal(terminal) = &card.kind
        && (is_own_console(card.id, &terminal.launch)
            || restarts_stored_terminal(transaction, card.id, terminal)?)
    {
        release_prior_terminal(transaction, card.id, terminal.id)?;
    }
    save_card_payload(transaction, &card_id, &write, card_generation, timestamp)?;
    Ok(SavedCard {
        generation: card_generation,
        content_hash: write.content_hash,
    })
}

/// Writes a card the snapshot holds closed.
///
/// A closed card is final, but its content still matters: restore reads which
/// terminal it claims, so a hosted terminal it ran is never adopted as a new
/// card. It is written in full when storage accepts that. When storage refuses
/// the content instead - a conversion, a rebound identity - the tombstone
/// alone is stored over what storage holds: a card the user closed must never
/// keep the rest of the window from saving, and closing is the remedy offered
/// for exactly that refusal.
///
/// The window goes on offering the card in every later snapshot, so how each
/// offer was settled is remembered in `offered_cards`. The same content offered
/// over the row it settled is neither written, nor serialized to be compared,
/// nor, when it was refused, reported a second time.
#[allow(clippy::too_many_arguments)]
fn save_closed_card(
    transaction: &Transaction<'_>,
    (workspace, workspace_id): (WorkspaceId, &str),
    ordinal: usize,
    card: &CardState,
    expected: u64,
    stored: Option<&ExistingCard>,
    timestamp: i64,
    offered_cards: &mut OfferedCards,
) -> Result<u64> {
    if let Some(stored) = stored
        && offered_cards
            .settled
            .get(&card.id)
            .is_some_and(|settled| settled.holds(workspace, ordinal, card, expected, stored))
    {
        // What a write that found its fingerprint stored would have done, as
        // the acceptance it is.
        offered_cards.refused.remove(&card.id);
        return Ok(expected);
    }
    if let Some(stored) = stored
        && stored.kind == PersistedCardKind::Terminal
        && stored.has_content
    {
        if expected != stored.generation {
            return Err(StoreError::StaleGeneration {
                entity: format!("card {}", card.id),
                expected,
                actual: stored.generation,
            });
        }
        // This tombstone's terminal is now owned by another open card. Keep
        // its archived historical descriptor; a stale snapshot must never
        // reclaim that live identity or erase the archive.
        return tombstone_card(transaction, card.id, stored, &card.existence, timestamp);
    }
    if let Some(refused) = offered_cards.refused.get(&card.id)
        && refused.repeats(workspace, card, stored)
    {
        return Ok(refused.generation);
    }
    savepoint(transaction, "SAVEPOINT closed_card")?;
    let written = save_card(
        transaction,
        workspace_id,
        ordinal,
        card,
        expected,
        stored,
        timestamp,
    );
    match written {
        Err(error) if error.refuses_content() => {
            savepoint(transaction, "ROLLBACK TO closed_card")?;
            savepoint(transaction, "RELEASE closed_card")?;
            tracing::warn!(
                card = %card.id,
                %error,
                "storage refused a closed card's final content; storing its tombstone alone"
            );
            let generation = match stored {
                Some(stored) if stored.snapshot_absence && is_explicit_close(&card.existence) => {
                    // The user closed the projection before it could repair or
                    // reopen this row. A later offer must respect that close.
                    write_card_tombstone(transaction, card.id, stored, &card.existence, timestamp)?
                }
                Some(stored) => {
                    tombstone_card(transaction, card.id, stored, &card.existence, timestamp)?
                }
                // Storage never held the card, so there is nothing to close.
                None => 0,
            };
            // Recorded before the transaction commits, which is sound: a
            // rollback leaves the row at an earlier generation or still open,
            // and neither matches what is remembered here.
            offered_cards.refused.insert(
                card.id,
                RefusedClosure {
                    workspace,
                    offered: card.clone(),
                    generation,
                },
            );
            Ok(generation)
        }
        written => {
            savepoint(transaction, "RELEASE closed_card")?;
            let saved = written?;
            offered_cards.refused.remove(&card.id);
            // Recorded before the transaction commits, which is sound for the
            // reason `SettledCard` gives: it is trusted only while the row
            // carries the fingerprint written here.
            offered_cards.settled.insert(
                card.id,
                SettledCard {
                    workspace,
                    ordinal,
                    card: card.clone(),
                    content_hash: saved.content_hash,
                },
            );
            Ok(saved.generation)
        }
    }
}

/// Why a card a snapshot left out is closed, for [`is_snapshot_absence`].
pub const SNAPSHOT_ABSENCE_REASON: &str = "absent from a newer workspace snapshot";

/// Whether a window snapshot omitted this card without a close operation.
pub fn is_snapshot_absence(existence: &Existence) -> bool {
    matches!(
        existence,
        Existence::Closed { tombstone }
            if tombstone.operation_id.is_none()
                && tombstone.reason.as_deref() == Some(SNAPSHOT_ABSENCE_REASON)
    )
}

/// Whether `card` is a chat the window left out of a snapshot. Nobody closed
/// it, so it may be shown again under its own identity, and storage takes it.
pub fn chat_may_return(card: &CardState) -> bool {
    matches!(card.kind, CardKind::Chat(_)) && is_snapshot_absence(&card.existence)
}

/// Whether `terminal` is an archived terminal whose live recipe was
/// transferred to another card.
fn is_archived_terminal(terminal: &TerminalSession) -> bool {
    matches!(
        &terminal.continuity,
        TerminalContinuity::Failed { typed_error, .. } if typed_error.code == "archived_transcript"
    )
}

/// Whether a closed card of `kind` can return as an open chat, subject to
/// conversion checks in storage.
pub fn card_kind_may_return_as_chat(kind: &CardKind) -> bool {
    match kind {
        CardKind::Chat(_) => true,
        CardKind::Terminal(terminal) => !is_archived_terminal(terminal),
        _ => false,
    }
}

/// Whether `card` is a chat or non-archived terminal left out of a snapshot
/// (or whose close was retracted) that may return as an open chat, subject to
/// conversion checks in storage.
pub fn card_may_return_as_chat(card: &CardState) -> bool {
    card_kind_may_return_as_chat(&card.kind) && is_snapshot_absence(&card.existence)
}

pub(super) fn is_explicit_close(existence: &Existence) -> bool {
    matches!(existence, Existence::Closed { .. }) && !is_snapshot_absence(existence)
}

/// Before restore failures were tracked per card, a save mistook an omitted
/// unreadable row for a close. Confirm the payload failure in the transaction
/// accepting an offer over that exact legacy row.
fn snapshot_payload_is_unreadable(
    transaction: &Transaction<'_>,
    card: CardId,
    stored: &ExistingCard,
) -> Result<bool> {
    // An archived terminal has already transferred its resource ownership.
    if stored.kind == PersistedCardKind::Terminal && stored.has_content {
        return Ok(false);
    }
    let content = transaction
        .prepare_cached("SELECT content_json FROM cards WHERE card_id = ?1")?
        .query_row(
            [card.to_string()],
            |row| Ok(row.get::<_, Option<String>>(0)),
        )?;
    let decoded = content.map_err(StoreError::from).and_then(|content| {
        load_card_kind(transaction, card, stored.kind, false, content.as_deref())
    });
    match decoded {
        Err(StoreError::CorruptRow { .. } | StoreError::InvalidUuid { .. })
        | Err(StoreError::Sqlite(rusqlite::Error::FromSqlConversionFailure(..))) => Ok(true),
        Ok(_) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Stores `tombstone` over the card row storage holds, leaving its content,
/// and returns the card's generation afterwards. A card storage already holds
/// closed stays as it is.
fn tombstone_card(
    transaction: &Transaction<'_>,
    card: CardId,
    stored: &ExistingCard,
    tombstone: &Existence,
    timestamp: i64,
) -> Result<u64> {
    if !stored.existence.is_open() {
        return Ok(stored.generation);
    }
    write_card_tombstone(transaction, card, stored, tombstone, timestamp)
}

fn write_card_tombstone(
    transaction: &Transaction<'_>,
    card: CardId,
    stored: &ExistingCard,
    tombstone: &Existence,
    timestamp: i64,
) -> Result<u64> {
    let generation = next_generation(stored.generation, "card", card)?;
    transaction
        .prepare_cached(TOMBSTONE_CARD)?
        .execute(params![
            u64_to_i64(generation, "card generation")?,
            to_json(tombstone)?,
            timestamp,
            card.to_string(),
        ])?;
    Ok(generation)
}

/// Whether `launch` opens the console of the agent whose pane `card` is.
///
/// An agent's pane has the agent's ID for life, and the daemon alone says what
/// it shows: the agent's chat, or the console opened for that chat. Both get
/// another ID when the agent goes on in a new process, so neither can prove
/// that it follows from what the card held before.
fn is_own_console(card: CardId, launch: &crate::model::LaunchRecipe) -> bool {
    crate::agent_execution::console_agent(launch)
        .is_some_and(|agent| agent.as_uuid() == card.as_uuid())
}

/// Whether the terminal stored for `card` is the console of its own agent.
fn holds_own_console(transaction: &Transaction<'_>, card: CardId) -> Result<bool> {
    let recipe = transaction
        .query_row(
            "SELECT recipe_json FROM terminal_recipes WHERE card_id = ?1",
            [card.to_string()],
            |row| column_bytes(row, 0),
        )
        .optional()?;
    Ok(recipe
        .and_then(|recipe| serde_json::from_slice::<crate::model::LaunchRecipe>(&recipe).ok())
        .is_some_and(|launch| is_own_console(card, &launch)))
}

/// Whether `terminal` was started in place of the one stored for `card`, by
/// one restart or several.
///
/// The window where somebody restarts a terminal records that itself. Any
/// other window only finds the new terminal in the pane, and that one names
/// the first of them all and the one it replaced.
fn restarts_stored_terminal(
    transaction: &Transaction<'_>,
    card: CardId,
    terminal: &TerminalSession,
) -> Result<bool> {
    let Some(origin) = terminal.recovery_origin else {
        return Ok(false);
    };
    Ok(transaction
        .prepare_cached(
            "SELECT 1 FROM terminal_recipes
             WHERE card_id = ?1 AND coalesce(recovery_origin, terminal_id) = ?2
               AND predecessor IS NOT ?3",
        )?
        .exists(params![
            card.to_string(),
            origin.to_string(),
            terminal.id.to_string()
        ])?)
}

/// Kind changes are restricted to an exact conversation handoff, within the
/// same workspace/card CAS transaction as the following payload write. Only an
/// agent's own console and the agent's chat take each other's place freely.
fn validate_card_conversion(
    transaction: &Transaction<'_>,
    card: &CardState,
    previous: &ExistingCard,
) -> Result<()> {
    let invalid = || invalid_state!("card {} has an invalid chat/terminal conversion", card.id);
    match (previous.kind, &card.kind) {
        (PersistedCardKind::Terminal, CardKind::Chat(_))
            if holds_own_console(transaction, card.id)? => {}
        (PersistedCardKind::Chat, CardKind::Terminal(terminal))
            if is_own_console(card.id, &terminal.launch) => {}
        (PersistedCardKind::Terminal, CardKind::Chat(session)) => {
            let source = session.terminal.as_deref();
            if source.is_some_and(|source| {
                source.id != session.id
                    || !(source_chat_launch_matches(source, session)
                        || codex_cli_view(session, source))
            }) || exact_chat_resume(session).is_none()
            {
                return Err(invalid());
            }
            // The conversation must have started from the terminal stored
            // for the card.
            let stored = transaction
                .query_row(
                    "SELECT terminal_id, recipe_json, continuity_json FROM terminal_recipes WHERE card_id = ?1",
                    [card.id.to_string()],
                    |row| Ok((column_bytes(row, 0)?, column_bytes(row, 1)?, column_bytes(row, 2)?)),
                )
                .optional()?;
            let Some((id, recipe, continuity)) = stored else {
                // A terminal card restores from its recipe, so one that could
                // not be restored may have none left to compare.
                return if previous.unreadable && source.is_some() {
                    Ok(())
                } else {
                    Err(rusqlite::Error::QueryReturnedNoRows.into())
                };
            };
            if id != session.id.to_string().as_bytes() {
                return Err(invalid());
            }
            let recipe = checked_content::<crate::model::LaunchRecipe>(
                card.id,
                "terminal recipe",
                &recipe,
                previous,
            )?;
            if let Some(source) = source {
                if recipe.is_some_and(|recipe| recipe != source.launch) {
                    return Err(invalid());
                }
            } else {
                let continuity =
                    checked_content(card.id, "terminal continuity", &continuity, previous)?;
                if !recipe.zip(continuity).is_some_and(|(recipe, continuity)| {
                    retained_claude_replaces_terminal(session, &recipe, &continuity)
                }) {
                    return Err(invalid());
                }
            }
        }
        (PersistedCardKind::Chat, CardKind::Terminal(terminal)) => {
            let content = stored_chat_content(transaction, card.id)?;
            // Restore can reject a decoded chat's native continuity too.
            let Some(session) =
                checked_content::<crate::chat::Session>(card.id, "chat card", &content, previous)?
                    .filter(|session| {
                        previous.verified_handoff_source.is_none()
                            || session.has_valid_native_continuity()
                    })
            else {
                return recover_unreadable_chat_handoff(
                    transaction,
                    card.id,
                    &content,
                    terminal,
                    previous.verified_handoff_source,
                );
            };
            let proof = terminal.continuity.live_proof();
            let reattach = session.launch.provider == crate::agent::Provider::Codex
                && proof.is_some()
                && match &session.terminal {
                    Some(source) => {
                        terminal.id == source.id
                            && terminal.launch == source.launch
                            && proof == source.continuity.live_proof()
                    }
                    None => codex_cli_view(&session, terminal),
                };
            if !reattach
                && (terminal.id == session.id
                    || !session.launch.resumes_in_terminal(&terminal.launch))
            {
                return Err(invalid());
            }
            if session
                .terminal
                .as_ref()
                .is_some_and(|source| source.transcript_path != terminal.transcript_path)
            {
                return Err(invalid());
            }
            if terminal.id != session.id {
                rekey_terminal_handoff(transaction, card.id, session.id, terminal.id)?;
            }
            // Once the chat has gone on under another ID, the row the card
            // still has is that of a terminal from before.
            release_prior_terminal(transaction, card.id, terminal.id)?;
        }
        _ => return Err(invalid()),
    }
    Ok(())
}

/// These fields can still be readable when another field in the saved chat
/// uses an unknown variant.
#[derive(serde::Deserialize)]
pub(super) struct ChatHandoffSource {
    pub(super) id: TerminalId,
    pub(super) launch: crate::chat::Launch,
    pub(super) terminal: ChatHandoffTerminal,
}

#[derive(serde::Deserialize)]
pub(super) struct ChatHandoffTerminal {
    id: TerminalId,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    transcript_path: Option<PathBuf>,
}

impl ChatHandoffSource {
    pub(super) fn decode(content: &[u8]) -> Option<Self> {
        let source: Self = serde_json::from_slice(content).ok()?;
        source.launch.session_id.as_ref()?;
        Some(source)
    }
}

fn recover_unreadable_chat_handoff(
    transaction: &Transaction<'_>,
    card: CardId,
    content: &[u8],
    terminal: &TerminalSession,
    verified_source: Option<TerminalId>,
) -> Result<()> {
    let source = match ChatHandoffSource::decode(content) {
        Some(source) => {
            if source.id != source.terminal.id
                || source.terminal.transcript_path != terminal.transcript_path
                || !source.launch.resumes_in_terminal(&terminal.launch)
            {
                return Ok(());
            }
            Some(source.id)
        }
        None => verified_source,
    };
    let Some(source) = source.filter(|source| *source != terminal.id) else {
        return Ok(());
    };
    // Recheck the exact owner and transcript path under the same transaction
    // as the card save, even when the host confirmed the handoff.
    let path = transaction
        .query_row(
            "SELECT m.path_json FROM terminal_recipes r
             LEFT JOIN transcript_metadata m ON m.terminal_id = r.terminal_id
             WHERE r.card_id = ?1 AND r.terminal_id = ?2",
            params![card.to_string(), source.to_string()],
            |row| match row.get_ref(0)? {
                rusqlite::types::ValueRef::Null => Ok(None),
                _ => column_bytes(row, 0).map(Some),
            },
        )
        .optional()?;
    let Some(path) = path else {
        return Ok(());
    };
    let path = path
        .as_deref()
        .map(serde_json::from_slice::<PathBuf>)
        .transpose();
    if path
        .as_ref()
        .is_ok_and(|path| *path == terminal.transcript_path)
    {
        rekey_terminal_handoff(transaction, card, source, terminal.id)?;
    }
    // If any evidence is absent, the regular payload identity check still
    // refuses a different terminal ID.
    Ok(())
}

fn rekey_terminal_handoff(
    transaction: &Transaction<'_>,
    card: CardId,
    source: TerminalId,
    destination: TerminalId,
) -> Result<()> {
    let owned: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM terminal_recipes WHERE terminal_id = ?1)",
        [destination.to_string()],
        |row| row.get(0),
    )?;
    if owned {
        return Err(invalid_state!(
            "card {card} has an invalid chat/terminal conversion"
        ));
    }
    // Move the terminal key and its transcript metadata together.
    // Deferral preserves offsets instead of deleting transcript evidence.
    transaction.pragma_update(None, "defer_foreign_keys", true)?;
    let moved = transaction.execute(
        "UPDATE terminal_recipes SET terminal_id = ?1 WHERE card_id = ?2 AND terminal_id = ?3",
        params![
            destination.to_string(),
            card.to_string(),
            source.to_string()
        ],
    )?;
    if moved == 1 {
        transaction.execute(
            "UPDATE transcript_metadata SET terminal_id = ?1 WHERE terminal_id = ?2",
            params![destination.to_string(), source.to_string()],
        )?;
    }
    Ok(())
}

/// Frees the terminal row of `card` for `next`, unless it is already that
/// terminal's. What the terminal before it wrote stays claimed.
fn release_prior_terminal(
    transaction: &Transaction<'_>,
    card: CardId,
    next: TerminalId,
) -> Result<()> {
    let Some((prior, output)) = transaction
        .query_row(
            "SELECT recipe.terminal_id, transcript.path_json
             FROM terminal_recipes AS recipe
             LEFT JOIN transcript_metadata AS transcript ON recipe.terminal_id = transcript.terminal_id
             WHERE recipe.card_id = ?1 AND recipe.terminal_id != ?2",
            params![card.to_string(), next.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?
    else {
        return Ok(());
    };
    let output: Option<PathBuf> = output
        .as_deref()
        .map(|path| from_json("transcript path", path))
        .transpose()?;
    save_prior_terminal_output(
        transaction,
        Some(card),
        parse_id("terminal", &prior)?,
        output.as_deref(),
    )?;
    transaction.execute(
        "DELETE FROM transcript_metadata WHERE terminal_id = ?1",
        [&prior],
    )?;
    transaction.execute(
        "DELETE FROM terminal_recipes WHERE terminal_id = ?1",
        [&prior],
    )?;
    Ok(())
}

fn source_chat_launch_matches(source: &TerminalSession, session: &crate::chat::Session) -> bool {
    if let Some(recipe) = source.agent_resume_recipe() {
        return recipe == session.launch.recipe
            && crate::model::agent_recovery::resume_recipe(&recipe)
                == session.launch.terminal_recipe();
    }
    source
        .resume_hint
        .as_deref()
        .and_then(crate::model::agent_recovery::observed_launch_from_hint)
        .as_ref()
        == Some(&session.launch.recipe)
        || source.launch == session.launch.recipe
}

/// A retained Claude actor has already stopped its exact CLI. Its saved chat
/// has no paired terminal, so verify the named source from the window's row.
fn retained_claude_replaces_terminal(
    session: &crate::chat::Session,
    recipe: &crate::model::LaunchRecipe,
    continuity: &crate::model::TerminalContinuity,
) -> bool {
    use crate::{
        agent::Provider,
        model::{TerminalContinuity, agent_recovery::resume_recipe},
    };

    let provider = Provider::Claude;
    if session.launch.provider != provider
        || !session.native_continuity.is_retained_actor()
        || !session.has_valid_native_continuity()
        || Provider::from_program(&recipe.program) != Some(provider)
    {
        return false;
    }
    let source_matches = match continuity {
        // The exit event can reach the window before the confirmed chat.
        // The saved terminal still names the exact recipe the chat took over.
        TerminalContinuity::RelaunchAvailable {
            recipe: ended,
            last_exit: Some(_),
        } => ended == recipe,
        TerminalContinuity::Exited { .. } => true,
        _ => continuity.live_proof() == session.proof,
    };
    if !source_matches {
        return false;
    }
    let Some((mut expected, mut actual)) =
        resume_recipe(recipe).zip(resume_recipe(&session.launch.recipe))
    else {
        return false;
    };
    if provider.resume_id(&expected.arguments) != session.launch.session_id.as_deref() {
        return false;
    }
    // The daemon captures the foreground CLI's runtime search path and shell.
    // Provider selection, permissions and account configuration must agree.
    for recipe in [&mut expected, &mut actual] {
        recipe.environment.remove("PATH");
        recipe.environment.remove("SHELL");
    }
    expected == actual
}

fn exact_chat_resume(session: &crate::chat::Session) -> Option<crate::model::LaunchRecipe> {
    session.launch.terminal_recipe()
}

/// Whether `view` is the CLI the daemon opened for a native Codex thread.
///
/// A native thread has no CLI until its return asks for one, and the daemon
/// then opens it under the chat's own identity, running the chat's exact
/// resume, in the host session the chat was proven live in. That view is
/// the one source a chat may gain after it was saved, and the card may move
/// between the two like any chat and the CLI it came from.
fn codex_cli_view(session: &crate::chat::Session, view: &TerminalSession) -> bool {
    let proof = view.continuity.live_proof();
    session.launch.provider == crate::agent::Provider::Codex
        && view.id == session.id
        && view.owned_codex_listener == session.owned_codex_listener
        && session.launch.resumes_in_terminal(&view.launch)
        && proof.is_some()
        && proof == session.proof
}

pub(super) fn validate_chat_identity(
    transaction: &Transaction<'_>,
    card: CardId,
    session: &crate::chat::Session,
    previous: Option<&ExistingCard>,
) -> Result<()> {
    validate_chat_identity_with_stored(transaction, card, session, previous).map(|_| ())
}

fn validate_chat_identity_with_stored(
    transaction: &Transaction<'_>,
    card: CardId,
    session: &crate::chat::Session,
    previous: Option<&ExistingCard>,
) -> Result<Option<(Vec<u8>, crate::chat::Session)>> {
    if !session.has_valid_native_continuity() {
        return Err(invalid_state!(
            "chat card {card} has invalid native continuity evidence"
        ));
    }
    if session.owned_codex_listener.is_some() && !session.owns_codex_listener() {
        return Err(invalid_state!(
            "chat card {card} has invalid owned listener evidence"
        ));
    }
    if session
        .terminal
        .as_ref()
        .is_some_and(|source| source.id != session.id)
    {
        return Err(invalid_state!("chat card {card} changed source identity"));
    }
    if let Some(previous) = previous.filter(|previous| previous.kind == PersistedCardKind::Chat) {
        let content = stored_chat_content(transaction, card)?;
        if let Some(stored) =
            checked_content::<crate::chat::Session>(card, "chat card", &content, previous)?
        {
            if let Some(check) = chat_identity_change(&stored, session) {
                return Err(StoreError::InvalidState(Violation::new(
                    check,
                    check.replace("{card}", &card.to_string()),
                )));
            }
            return Ok(Some((content, stored)));
        }
    }
    Ok(None)
}

fn stored_chat_content(transaction: &Transaction<'_>, card: CardId) -> Result<Vec<u8>> {
    Ok(transaction
        .prepare_cached("SELECT content_json FROM cards WHERE card_id = ?1")?
        .query_row(
            [card.to_string()],
            // A missing payload is as undecodable as a malformed one.
            |row| nullable_chat_content(row, 0),
        )?)
}

fn stored_card_content(transaction: &Transaction<'_>, card: CardId) -> Result<Option<String>> {
    let Some(bytes) = transaction
        .prepare_cached("SELECT content_json FROM cards WHERE card_id = ?1")?
        .query_row([card.to_string()], |row| nullable_chat_content(row, 0))
        .optional()?
    else {
        return Ok(None);
    };
    if bytes.is_empty() {
        return Ok(None);
    }
    Ok(String::from_utf8(bytes).ok())
}

/// Preserves unknown JSON fields from the stored card row (or `terminal_recipes`
/// row for terminal cards) in `write`, returning `true` if any serialized JSON
/// in `write` changed.
fn merge_stored_card_unknown(
    transaction: &Transaction<'_>,
    card: &CardState,
    stored_chat: Option<(Vec<u8>, crate::chat::Session)>,
    write: &mut CardWrite<'_>,
) -> Result<bool> {
    match &card.kind {
        CardKind::Chat(session) => {
            let Some((stored_bytes, stored_session)) = stored_chat else {
                return Ok(false);
            };
            let Ok(stored_str) = std::str::from_utf8(&stored_bytes) else {
                return Ok(false);
            };
            let merged = keep_unknown_with(stored_str, &stored_session, session)?;
            let changed = write.content_json.as_deref() != Some(merged.as_str());
            if changed {
                write.content_json = Some(merged);
            }
            Ok(changed)
        }
        CardKind::PullRequests(view) => {
            let Some(stored_str) = stored_card_content(transaction, card.id)? else {
                return Ok(false);
            };
            let merged = keep_unknown(&stored_str, view)?;
            let changed = write.content_json.as_deref() != Some(merged.as_str());
            if changed {
                write.content_json = Some(merged);
            }
            Ok(changed)
        }
        CardKind::Repository(view) => {
            let Some(stored_str) = stored_card_content(transaction, card.id)? else {
                return Ok(false);
            };
            let merged = keep_unknown(&stored_str, view)?;
            let changed = write.content_json.as_deref() != Some(merged.as_str());
            if changed {
                write.content_json = Some(merged);
            }
            Ok(changed)
        }
        CardKind::Terminal(terminal) => {
            let CardPayloadWrite::Terminal {
                recipe_json,
                continuity_json,
                owned_codex_listener,
                ..
            } = &mut write.payload
            else {
                return Ok(false);
            };
            let Some((stored_id, stored_recipe, stored_continuity, stored_listener)) = transaction
                .prepare_cached(
                    "SELECT terminal_id, recipe_json, continuity_json, owned_codex_listener
                     FROM terminal_recipes WHERE card_id = ?1",
                )?
                .query_row([card.id.to_string()], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .optional()?
            else {
                return Ok(false);
            };
            if stored_id != terminal.id.to_string() {
                return Ok(false);
            }
            let mut updated = false;
            let merged_recipe = keep_unknown(&stored_recipe, &terminal.launch)?;
            if merged_recipe != *recipe_json {
                *recipe_json = merged_recipe;
                updated = true;
            }
            let merged_continuity = keep_unknown(&stored_continuity, &terminal.continuity)?;
            if merged_continuity != *continuity_json {
                *continuity_json = merged_continuity;
                updated = true;
            }
            if let (Some(stored_listener), Some(listener), Some(written_listener)) = (
                stored_listener.as_deref(),
                terminal.owned_codex_listener.as_ref(),
                owned_codex_listener.as_mut(),
            ) {
                let merged_listener = keep_unknown(stored_listener, listener)?;
                if merged_listener != *written_listener {
                    *written_listener = merged_listener;
                    updated = true;
                }
            }
            Ok(updated)
        }
        CardKind::Browser(_)
        | CardKind::Settings
        | CardKind::Accounts
        | CardKind::Automations
        | CardKind::Work => Ok(false),
    }
}

pub(super) fn nullable_chat_content(
    row: &rusqlite::Row<'_>,
    column: usize,
) -> rusqlite::Result<Vec<u8>> {
    match row.get_ref(column)? {
        rusqlite::types::ValueRef::Null => Ok(Vec::new()),
        _ => column_bytes(row, column),
    }
}

/// Decodes stored content that a write of `card` is checked against.
///
/// A row storage could not restore ([`ExistingCard::unreadable`]) may hold
/// content that does not decode. Then there is nothing to check the write
/// against, and `None` lets the write replace the row: the window never held
/// the card, and refusing the copy it is now offered, such as a shared view's
/// pane, would refuse it on every flush. Content that does decode is checked
/// as for any other row, and so is every row the window restored.
fn checked_content<T: DeserializeOwned>(
    card: CardId,
    kind: &str,
    content: &[u8],
    previous: &ExistingCard,
) -> Result<Option<T>> {
    match from_json_bytes(kind, content) {
        Ok(content) => Ok(Some(content)),
        Err(error) if previous.unreadable => {
            tracing::warn!(
                %card,
                %error,
                "replacing a card row that could not be restored without checking it"
            );
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// What about the conversation chat payload `stored` binds would change if
/// `session` replaced it, which only an explicit replacement may do, as the
/// [`Violation`] check an ordinary write of `session` breaks, with `{card}`
/// standing for the card. `None` when an ordinary write can take `session`.
pub fn chat_identity_change(
    stored: &crate::chat::Session,
    session: &crate::chat::Session,
) -> Option<&'static str> {
    if stored.id != session.id {
        Some("chat card {card} changed conversation identity (identity)")
    } else if stored.launch.provider != session.launch.provider {
        Some("chat card {card} changed conversation identity (provider)")
    } else if stored.owned_codex_listener != session.owned_codex_listener
        && !(stored.owned_codex_listener.is_none()
            && session.owns_codex_listener()
            && session
                .proof
                .as_ref()
                .is_some_and(HostSessionProof::is_complete))
    {
        Some("chat card {card} changed conversation identity (owned listener)")
    } else if stored.launch.recipe != session.launch.recipe
        // Before it begins, a chat's recipe holds only launch options -
        // account, model, permissions - and no conversation to protect.
        && !(stored.is_unstarted() && session.is_unstarted())
        // The daemon gives a new Codex thread its own listener as it
        // starts it, so the started thread comes back naming that
        // endpoint where it had asked for one.
        && !stored.resolved_to_owned_codex_listener(session)
    {
        Some("chat card {card} changed conversation identity (launch recipe)")
    } else if stored.terminal != session.terminal
        && !session.retains_native_pair_from(stored)
        && !(stored.terminal.is_none()
            && session
                .terminal
                .as_ref()
                .is_some_and(|view| codex_cli_view(session, view)))
    {
        Some("chat card {card} changed conversation identity (source terminal)")
    } else if stored.launch.session_id != session.launch.session_id
        && (stored.launch.session_id.is_some() || stored.has_unnamed_retained_actor())
        && (stored.proof.is_none() || stored.proof != session.proof)
    {
        Some("chat card {card} changed conversation identity (provider conversation)")
    } else {
        None
    }
}

/// Everything a card write binds, materialized once.
///
/// The content fingerprint is derived from exactly these values, which is what
/// makes skipping an unchanged card provably equivalent to writing it: a field
/// that would change the stored bytes cannot fail to change the fingerprint,
/// because the fingerprint is computed from the stored bytes themselves rather
/// than from a hand-maintained list of [`CardState`] fields.
pub(super) struct CardWrite<'card> {
    pub(super) ordinal: i64,
    pub(super) existence_json: String,
    pub(super) content_json: Option<String>,
    pub(super) payload: CardPayloadWrite<'card>,
    pub(super) content_hash: i64,
}

#[cfg(test)]
thread_local! {
    /// How many [`CardWrite`]s this thread has built: what a flush pays per
    /// card it offers to storage, whether or not the card is then written.
    pub(super) static CARD_WRITES_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) enum CardPayloadWrite<'card> {
    Terminal {
        terminal_id: String,
        recovery_origin: Option<String>,
        predecessor: Option<String>,
        owned_codex_listener: Option<String>,
        recipe_json: String,
        continuity_json: String,
        resume_hint: Option<&'card str>,
        transcript_path_json: Option<String>,
    },
    Browser {
        browser_id: String,
        current_url: String,
        history_json: String,
        history_index: i64,
        scroll_x: f64,
        scroll_y: f64,
        fidelity: &'static str,
    },
    /// Chat, pull-request and repository cards keep their whole payload in the
    /// `cards.content_json` column, and the utility panes have none, so there
    /// is no side table to write.
    Inline,
}

impl<'card> CardWrite<'card> {
    pub(super) fn build(
        workspace_id: &str,
        card_id: &str,
        ordinal: usize,
        card: &'card CardState,
        kind: PersistedCardKind,
    ) -> Result<Self> {
        #[cfg(test)]
        CARD_WRITES_BUILT.with(|built| built.set(built.get() + 1));
        let ordinal = usize_to_i64(ordinal, "card ordinal")?;
        if let CardKind::Terminal(terminal) = &card.kind
            && terminal.owned_codex_listener.is_some()
            && !terminal.owns_codex_listener()
        {
            return Err(invalid_state!(
                "terminal card {card_id} has invalid owned listener evidence"
            ));
        }
        let existence_json = to_json(&card.existence)?;
        let content_json = match &card.kind {
            CardKind::Chat(session) => Some(to_json(session)?),
            CardKind::PullRequests(view) => Some(to_json(view)?),
            CardKind::Repository(view) => Some(to_json(view)?),
            CardKind::Terminal(_)
            | CardKind::Browser(_)
            | CardKind::Settings
            | CardKind::Accounts
            | CardKind::Automations
            | CardKind::Work => None,
        };
        let payload = match &card.kind {
            CardKind::Terminal(terminal) => CardPayloadWrite::Terminal {
                terminal_id: terminal.id.to_string(),
                recovery_origin: terminal.recovery_origin.map(|id| id.to_string()),
                predecessor: terminal.predecessor.map(|id| id.to_string()),
                owned_codex_listener: terminal
                    .owned_codex_listener
                    .as_ref()
                    .map(to_json)
                    .transpose()?,
                recipe_json: to_json(&terminal.launch)?,
                continuity_json: to_json(&terminal.continuity)?,
                resume_hint: terminal.resume_hint.as_deref(),
                transcript_path_json: terminal.transcript_path.as_ref().map(to_json).transpose()?,
            },
            CardKind::Browser(browser) => {
                let descriptor = browser.durable_descriptor();
                validate_browser_descriptor(&descriptor)?;
                CardPayloadWrite::Browser {
                    browser_id: descriptor.id.to_string(),
                    current_url: descriptor.current_url.as_str().to_owned(),
                    history_json: to_json(&descriptor.history)?,
                    history_index: usize_to_i64(descriptor.history_index, "browser history index")?,
                    scroll_x: descriptor.scroll_x,
                    scroll_y: descriptor.scroll_y,
                    fidelity: match descriptor.fidelity {
                        BrowserRestoreFidelity::HistoryAndScroll => "history_and_scroll",
                        BrowserRestoreFidelity::UrlOnly => "url_only",
                        BrowserRestoreFidelity::ExactLive => {
                            return Err(invalid_state!(
                                "exact-live browser fidelity is not durable"
                            ));
                        }
                    },
                }
            }
            CardKind::Chat(_)
            | CardKind::PullRequests(_)
            | CardKind::Repository(_)
            | CardKind::Settings
            | CardKind::Accounts
            | CardKind::Automations
            | CardKind::Work => CardPayloadWrite::Inline,
        };

        let mut write = Self {
            ordinal,
            existence_json,
            content_json,
            payload,
            content_hash: 0,
        };
        write.rehash(workspace_id, card_id, card, kind);
        Ok(write)
    }

    fn rehash(
        &mut self,
        workspace_id: &str,
        card_id: &str,
        card: &CardState,
        kind: PersistedCardKind,
    ) {
        let mut hasher = ContentHasher::new();
        hasher
            .text(workspace_id)
            .text(card_id)
            .integer(self.ordinal.cast_unsigned())
            .text(&card.title)
            .real(f64::from(card.width_fraction))
            .text(&self.existence_json)
            .text(kind.as_str())
            .optional_text(self.content_json.as_deref());
        match &self.payload {
            CardPayloadWrite::Terminal {
                terminal_id,
                recovery_origin,
                predecessor,
                owned_codex_listener,
                recipe_json,
                continuity_json,
                resume_hint,
                transcript_path_json,
            } => {
                hasher
                    .text("terminal")
                    .text(terminal_id)
                    .optional_text(recovery_origin.as_deref())
                    .optional_text(predecessor.as_deref())
                    .optional_text(owned_codex_listener.as_deref())
                    .text(recipe_json)
                    .text(continuity_json)
                    .optional_text(*resume_hint)
                    .optional_text(transcript_path_json.as_deref());
            }
            CardPayloadWrite::Browser {
                browser_id,
                current_url,
                history_json,
                history_index,
                scroll_x,
                scroll_y,
                fidelity,
            } => {
                hasher
                    .text("browser")
                    .text(browser_id)
                    .text(current_url)
                    .text(history_json)
                    .integer(history_index.cast_unsigned())
                    .real(*scroll_x)
                    .real(*scroll_y)
                    .text(fidelity);
            }
            CardPayloadWrite::Inline => {
                hasher.text("inline");
            }
        }
        self.content_hash = hasher.finish();
    }
}

/// A deterministic 64-bit content fingerprint.
///
/// The value is persisted in `cards.content_hash`, so the algorithm has to stay
/// byte-identical across builds and toolchains; `std`'s `DefaultHasher`
/// explicitly makes no such promise. FNV-1a plus a splitmix64 avalanche costs a
/// few instructions per byte and diffuses well enough that two distinct card
/// payloads collide with probability around 2^-64, and the only consequence of
/// a collision would be one skipped rewrite.
struct ContentHasher(u64);

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

impl ContentHasher {
    fn new() -> Self {
        Self(FNV_OFFSET_BASIS)
    }

    fn byte(&mut self, byte: u8) {
        self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(FNV_PRIME);
    }

    fn integer(&mut self, value: u64) -> &mut Self {
        for byte in value.to_le_bytes() {
            self.byte(byte);
        }
        self
    }

    fn real(&mut self, value: f64) -> &mut Self {
        self.integer(value.to_bits())
    }

    /// Length-prefixed so that field boundaries cannot alias: `("ab", "c")` must
    /// not fingerprint the same as `("a", "bc")`.
    fn text(&mut self, value: &str) -> &mut Self {
        self.integer(value.len() as u64);
        for byte in value.as_bytes() {
            self.byte(*byte);
        }
        self
    }

    fn optional_text(&mut self, value: Option<&str>) -> &mut Self {
        match value {
            Some(value) => self.integer(1).text(value),
            None => self.integer(0),
        }
    }

    fn finish(&self) -> i64 {
        let mut value = self.0;
        value ^= value >> 30;
        value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value ^= value >> 27;
        value = value.wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^= value >> 31;
        value.cast_signed()
    }
}

fn save_card_payload(
    transaction: &Transaction<'_>,
    card_id: &str,
    write: &CardWrite<'_>,
    generation: u64,
    timestamp: i64,
) -> Result<()> {
    match &write.payload {
        CardPayloadWrite::Terminal {
            terminal_id,
            recovery_origin,
            predecessor,
            owned_codex_listener,
            recipe_json,
            continuity_json,
            resume_hint,
            transcript_path_json,
        } => {
            ensure_payload_identity(
                transaction,
                &TERMINAL_PAYLOAD_IDENTITY,
                terminal_id,
                card_id,
            )?;
            transaction
                .prepare_cached(UPSERT_TERMINAL_RECIPE)?
                .execute(params![
                    terminal_id,
                    card_id,
                    u64_to_i64(generation, "terminal recipe generation")?,
                    recipe_json,
                    continuity_json,
                    resume_hint,
                    timestamp,
                    recovery_origin,
                    owned_codex_listener,
                    predecessor,
                ])?;
            if let Some(path_json) = transcript_path_json {
                transaction
                    .prepare_cached(UPSERT_TRANSCRIPT_PATH)?
                    .execute(params![terminal_id, 0_i64, path_json, timestamp])?;
            }
        }
        CardPayloadWrite::Browser {
            browser_id,
            current_url,
            history_json,
            history_index,
            scroll_x,
            scroll_y,
            fidelity,
        } => {
            ensure_payload_identity(transaction, &BROWSER_PAYLOAD_IDENTITY, browser_id, card_id)?;
            transaction
                .prepare_cached(UPSERT_BROWSER_RESTORE)?
                .execute(params![
                    browser_id,
                    card_id,
                    u64_to_i64(generation, "browser generation")?,
                    current_url,
                    history_json,
                    history_index,
                    scroll_x,
                    scroll_y,
                    fidelity,
                    timestamp,
                ])?;
        }
        CardPayloadWrite::Inline => {}
    }
    Ok(())
}

pub(super) fn replace_chat_identity_transaction(
    transaction: &Transaction<'_>,
    card_id: CardId,
    expected_id: TerminalId,
    replacement: &crate::chat::Session,
) -> Result<()> {
    let Some((kind, content)) = transaction
        .query_row(
            "SELECT kind_tag, content_json FROM cards WHERE card_id = ?1",
            [card_id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?
    else {
        // The card has not reached storage yet; the snapshot following this
        // operation stores it with the replacement as its first conversation.
        return Ok(());
    };
    if kind != PersistedCardKind::Chat.as_str() {
        return Err(invalid_state!("card {card_id} is not a chat card"));
    }
    let content = content.ok_or_else(|| {
        StoreError::corrupt_row("chat payload", format!("card {card_id} has no payload"))
    })?;
    let stored: crate::chat::Session = from_json("chat card", &content)?;
    if &stored == replacement {
        return Ok(());
    }
    if stored.id != expected_id {
        return Err(invalid_state!(
            "chat card {card_id} expected conversation {expected_id}, found {}",
            stored.id
        ));
    }
    // Only a conversation that has not begun replaces another this way. One
    // that names a native session, or a daemon that proved it, has to reach
    // storage through a snapshot, which checks that proof.
    if replacement.launch.session_id.is_some() || replacement.proof.is_some() {
        return Err(invalid_state!(
            "chat card {card_id} can only be replaced by a conversation that has not begun"
        ));
    }
    // It may keep the CLI the card already pairs with, launched the same way
    // under the same identity, but never gain one.
    if replacement.terminal.is_some()
        && (replacement.terminal != stored.terminal
            || replacement.id != stored.id
            || replacement.launch.provider != stored.launch.provider
            || replacement.launch.recipe != stored.launch.recipe)
    {
        return Err(invalid_state!(
            "chat card {card_id} cannot take a source terminal with a new conversation"
        ));
    }
    let merged = keep_unknown_with(&content, &stored, replacement)?;
    transaction.execute(
        "UPDATE cards SET content_json = ?1, updated_at_unix_ms = ?2 WHERE card_id = ?3",
        params![merged, now_unix_ms(), card_id.to_string()],
    )?;
    // As with a terminal relaunch, the payload changed behind the snapshot
    // lane's back, so the next snapshot must take the full write path.
    transaction.execute(INVALIDATE_CARD_HASH, [card_id.to_string()])?;
    Ok(())
}

pub(super) fn adopt_chat_identity_transaction(
    transaction: &Transaction<'_>,
    card_id: CardId,
    expected_id: TerminalId,
    canonical: &crate::chat::Session,
) -> Result<()> {
    let Some((kind, content)) = transaction
        .query_row(
            "SELECT kind_tag, content_json FROM cards WHERE card_id = ?1",
            [card_id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?
    else {
        // The snapshot following this operation stores the card as it is.
        return Ok(());
    };
    if kind != PersistedCardKind::Chat.as_str() {
        if holds_own_console(transaction, card_id)? {
            // The chat this console gave way to was never saved. The snapshot
            // that follows stores the one the agent went on in.
            return Ok(());
        }
        return Err(invalid_state!("card {card_id} is not a chat card"));
    }
    let content = content.ok_or_else(|| {
        StoreError::corrupt_row("chat payload", format!("card {card_id} has no payload"))
    })?;
    let stored: crate::chat::Session = from_json("chat card", &content)?;
    if chat_identity_change(&stored, canonical).is_none() {
        // Already there, or this window's own writes reached that
        // conversation: the snapshot that follows may make what remains.
        return Ok(());
    }
    if stored.id != expected_id {
        return Err(invalid_state!(
            "chat card {card_id} expected conversation {expected_id}, found {}",
            stored.id
        ));
    }
    // The canonical conversation carries the same evidence a new card would.
    validate_chat_identity(transaction, card_id, canonical, None)?;
    let merged = keep_unknown_with(&content, &stored, canonical)?;
    transaction.execute(
        "UPDATE cards SET content_json = ?1, updated_at_unix_ms = ?2 WHERE card_id = ?3",
        params![merged, now_unix_ms(), card_id.to_string()],
    )?;
    transaction.execute(INVALIDATE_CARD_HASH, [card_id.to_string()])?;
    Ok(())
}

/// Turns a closed chat or non-archived terminal card's stored close into the
/// one a snapshot that left the card out would have stored, so a returning
/// chat can reopen it (still subject to `validate_card_conversion`). The
/// generation stays, as with an adopted identity: it is the base the next
/// snapshot is written against.
pub(super) fn retract_chat_close_transaction(
    transaction: &Transaction<'_>,
    card_id: CardId,
) -> Result<()> {
    let Some((kind, existence, has_content)) = transaction
        .query_row(
            "SELECT kind_tag, existence_json, content_json IS NOT NULL FROM cards WHERE card_id = ?1",
            [card_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()?
    else {
        // The snapshot following this operation stores the card as it is.
        return Ok(());
    };
    let kind = PersistedCardKind::parse(&kind)?;
    let eligible =
        kind == PersistedCardKind::Chat || (kind == PersistedCardKind::Terminal && !has_content);
    if !eligible || StoredExistence::parse(&existence)? != StoredExistence::Closed {
        return Ok(());
    }
    let timestamp = now_unix_ms();
    let left_out = Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: timestamp,
            reason: Some(SNAPSHOT_ABSENCE_REASON.into()),
        },
    };
    transaction.execute(
        "UPDATE cards SET existence_json = ?1, updated_at_unix_ms = ?2 WHERE card_id = ?3",
        params![to_json(&left_out)?, timestamp, card_id.to_string()],
    )?;
    transaction.execute(INVALIDATE_CARD_HASH, [card_id.to_string()])?;
    Ok(())
}

fn archived_terminal_compatibility_fields() -> Result<String> {
    #[derive(Serialize)]
    struct CompatibilityFields {
        launch: crate::model::LaunchRecipe,
        continuity: TerminalContinuity,
    }

    // v0.2.4 decodes a full TerminalSession when it counts transcript claims.
    // The closed archive row has no executable or recoverable process.
    to_json(&CompatibilityFields {
        launch: crate::model::LaunchRecipe {
            program: String::new(),
            arguments: Vec::new(),
            working_directory: PathBuf::new(),
            environment: BTreeMap::new(),
            unset_environment: BTreeSet::new(),
        },
        continuity: TerminalContinuity::Failed {
            typed_error: crate::model::RuntimeError {
                code: "archived_transcript".into(),
                message: "Archived transcript has no process to resume".into(),
            },
            retryable: false,
        },
    })
}

pub(super) fn save_prior_terminal_output(
    transaction: &Transaction<'_>,
    origin_card_id: Option<CardId>,
    terminal_id: TerminalId,
    path: Option<&Path>,
) -> Result<()> {
    use sha2::Digest;

    #[derive(Serialize)]
    struct PriorTerminalOutput<'a> {
        id: TerminalId,
        transcript_path: Option<&'a Path>,
        #[serde(skip_serializing_if = "Option::is_none")]
        origin_card_id: Option<CardId>,
    }
    let payload = to_json(&PriorTerminalOutput {
        id: terminal_id,
        transcript_path: path,
        origin_card_id,
    })?;
    let mut hash = sha2::Sha256::new();
    hash.update(b"cagents archived terminal transcript\0");
    hash.update(payload.as_bytes());
    let digest = hash.finalize();
    let mut card_bytes = [0; 16];
    card_bytes.copy_from_slice(&digest[..16]);
    let card_id = uuid::Builder::from_custom_bytes(card_bytes).into_uuid();

    let timestamp = now_unix_ms();
    let closed = to_json(&Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: timestamp,
            reason: Some("prior terminal output".into()),
        },
    })?;
    transaction
        .prepare_cached(
            "INSERT INTO workspaces
                 (workspace_id, generation, schema_version, existence_json, updated_at_unix_ms)
             VALUES (?1, 0, 1, ?2, ?3)
             ON CONFLICT(workspace_id) DO NOTHING",
        )?
        .execute(params![TRANSCRIPT_ARCHIVE_WORKSPACE, closed, timestamp])?;
    // Keep the archive ID stable across payload changes so a retry can reuse it.
    transaction
        .prepare_cached(
            "INSERT INTO cards
                 (card_id, workspace_id, ordinal, generation, title, width_fraction,
                  existence_json, kind_tag, content_json, updated_at_unix_ms)
             VALUES (?1, ?2, 0, 0, '', 1.0, ?3, 'terminal', json_patch(?4, ?5), ?6)
             ON CONFLICT(card_id) DO NOTHING",
        )?
        .execute(params![
            card_id.to_string(),
            TRANSCRIPT_ARCHIVE_WORKSPACE,
            closed,
            payload,
            archived_terminal_compatibility_fields()?,
            timestamp,
        ])?;
    Ok(())
}

fn save_prior_terminal_outputs(
    transaction: &Transaction<'_>,
    card: CardId,
    outputs: &[PriorTerminalTranscript],
) -> Result<()> {
    for output in outputs {
        save_prior_terminal_output(
            transaction,
            Some(card),
            output.terminal_id,
            output.path.as_deref(),
        )?;
    }
    Ok(())
}

pub(super) fn backfill_prior_terminal_output(transaction: &Transaction<'_>) -> Result<()> {
    let repairable = {
        // The claim only depends on the payload. A raw SQLite row ID lets us
        // repair it even if its synthetic card ID is unreadable.
        let mut statement = transaction.prepare(&format!(
            "SELECT rowid, content_json FROM cards
             WHERE workspace_id = ?1 AND {COMPACT_TERMINAL_ARCHIVE}"
        ))?;
        let mut rows = statement.query([TRANSCRIPT_ARCHIVE_WORKSPACE])?;
        let mut cards = Vec::new();
        while let Some(row) = rows.next()? {
            if from_json_bytes::<ArchivedTerminalTranscript>(
                "archived terminal",
                &column_bytes(row, 1)?,
            )
            .is_ok()
            {
                cards.push(row.get::<_, i64>(0)?);
            }
        }
        cards
    };
    if !repairable.is_empty() {
        let fields = archived_terminal_compatibility_fields()?;
        let mut update = transaction.prepare_cached(
            "UPDATE cards SET content_json = json_patch(content_json, ?1) WHERE rowid = ?2",
        )?;
        for card in repairable {
            update.execute(params![fields, card])?;
        }
    }
    let mut migrated = Vec::new();
    {
        let mut statement =
            transaction.prepare("SELECT key, value FROM metadata WHERE key GLOB ?1")?;
        let mut rows = statement.query([format!("{PRIOR_TERMINAL_OUTPUT_PREFIX}*")])?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let prior = match from_json_bytes::<SavedPriorTerminalOutput>(
                "prior terminal output",
                &column_bytes(row, 1)?,
            ) {
                Ok(prior) => prior,
                Err(_) => {
                    tracing::warn!(%key, "could not read prior terminal output");
                    continue;
                }
            };
            let origin_card_id = key
                .strip_prefix(PRIOR_TERMINAL_OUTPUT_PREFIX)
                .and_then(|ids| ids.split_once(':'))
                .and_then(|(card, _)| card.parse().ok());
            if prior.paths.is_empty() {
                save_prior_terminal_output(transaction, origin_card_id, prior.terminal_id, None)?;
            }
            for path in &prior.paths {
                save_prior_terminal_output(
                    transaction,
                    origin_card_id,
                    prior.terminal_id,
                    Some(path),
                )?;
            }
            migrated.push(key);
        }
    }
    let mut delete = transaction.prepare_cached("DELETE FROM metadata WHERE key = ?1")?;
    for key in migrated {
        delete.execute([key])?;
    }
    Ok(())
}

pub(super) fn backfill_peer_prior_terminal_output(path: &Path) -> Result<()> {
    let mut connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::from_millis(100))?;
    connection.pragma_update(None, "foreign_keys", true)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: u32 = transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version != CURRENT_SCHEMA_VERSION {
        return Err(invalid_state!(
            "prior terminal output backfill requires the current store schema"
        ));
    }
    backfill_prior_terminal_output(&transaction)?;
    transaction.commit()?;
    Ok(())
}

pub(super) fn replace_terminal_identity_transaction(
    transaction: &Transaction<'_>,
    card_id: CardId,
    expected_terminal_id: TerminalId,
    replacement: &TerminalSession,
    previous_output: &[PriorTerminalTranscript],
) -> Result<()> {
    if replacement.id == expected_terminal_id {
        return Err(invalid_state!(
            "terminal relaunch for card {card_id} must use a fresh terminal identity"
        ));
    }
    let TerminalContinuity::RelaunchAvailable { recipe, .. } = &replacement.continuity else {
        return Err(invalid_state!(
            "replacement terminal {} must be relaunchable",
            replacement.id
        ));
    };
    if recipe != &replacement.launch {
        return Err(invalid_state!(
            "replacement terminal {} has mismatched launch recipes",
            replacement.id
        ));
    }

    let archived_owner = if let Some((existing_card, existence)) = transaction
        .query_row(
            "SELECT t.card_id, c.existence_json FROM terminal_recipes t
             JOIN cards c ON c.card_id = t.card_id WHERE t.terminal_id = ?1",
            [replacement.id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
        && existing_card != card_id.to_string()
    {
        let existence: Existence = from_json("card existence", &existence)?;
        if !matches!(existence, Existence::Closed { .. }) {
            return Err(invalid_state!(
                "terminal_id {} already belongs to card {existing_card}",
                replacement.id
            ));
        }
        Some(parse_id::<CardId>("card", &existing_card)?)
    } else {
        None
    };

    let Some(kind) = transaction
        .query_row(
            "SELECT kind_tag FROM cards WHERE card_id = ?1",
            [card_id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    else {
        if archived_owner.is_some() {
            return Err(invalid_state!(
                "terminal card {card_id} must be saved before adopting a closed card's terminal"
            ));
        }
        // A terminal can exit before its first debounced workspace snapshot.
        // The following snapshot establishes the fresh identity. This write
        // can still preserve the outputs from attempts that preceded it.
        return save_prior_terminal_outputs(transaction, card_id, previous_output);
    };
    if kind != PersistedCardKind::Terminal.as_str() {
        return Err(invalid_state!("card {card_id} is not a terminal card"));
    }

    let (actual_terminal_id, generation) = transaction
        .query_row(
            "SELECT terminal_id, generation FROM terminal_recipes WHERE card_id = ?1",
            [card_id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?
        .ok_or_else(|| {
            StoreError::corrupt_row(
                "terminal payload",
                format!("card {card_id} has no terminal payload"),
            )
        })?;
    if actual_terminal_id == replacement.id.to_string() {
        return save_prior_terminal_outputs(transaction, card_id, previous_output);
    }
    if actual_terminal_id != expected_terminal_id.to_string() {
        return Err(invalid_state!(
            "terminal card {card_id} expected identity {expected_terminal_id}, found {actual_terminal_id}"
        ));
    }
    let recipe_json = to_json(&replacement.launch)?;
    let continuity_json = to_json(&replacement.continuity)?;
    let timestamp = now_unix_ms();
    if let Some(owner) = archived_owner {
        let archived = load_terminal_record(transaction, owner)?;
        transaction.execute(
            "UPDATE cards SET content_json = ?1, content_hash = NULL, updated_at_unix_ms = ?2
             WHERE card_id = ?3",
            params![to_json(&archived)?, timestamp, owner.to_string()],
        )?;
    }
    release_prior_terminal(transaction, card_id, replacement.id)?;
    save_prior_terminal_outputs(transaction, card_id, previous_output)?;
    // A closed historical owner has just been archived. Updating this same
    // terminal row transfers ownership without dropping its transcript metadata.
    transaction.execute(
        UPSERT_TERMINAL_RECIPE,
        params![
            replacement.id.to_string(),
            card_id.to_string(),
            generation,
            recipe_json,
            continuity_json,
            replacement.resume_hint,
            timestamp,
            replacement.recovery_origin.map(|id| id.to_string()),
            replacement
                .owned_codex_listener
                .as_ref()
                .map(to_json)
                .transpose()?,
            replacement.predecessor.map(|id| id.to_string()),
        ],
    )?;
    if let Some(path) = &replacement.transcript_path {
        transaction.execute(
            UPSERT_TRANSCRIPT_PATH,
            params![
                replacement.id.to_string(),
                generation,
                to_json(path)?,
                timestamp
            ],
        )?;
    }
    // This path rewrote the card's terminal payload behind the snapshot lane's
    // back, so the card's fingerprint no longer describes what is stored.
    // Clearing it forces the next snapshot to take the full write path, which
    // is what makes `ensure_payload_identity` still reject a snapshot that is
    // carrying the superseded terminal identity.
    transaction.execute(INVALIDATE_CARD_HASH, [card_id.to_string()])?;
    Ok(())
}
