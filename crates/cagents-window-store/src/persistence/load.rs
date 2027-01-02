use super::*;

/// What every workspace snapshot has to satisfy before any of it is written.
pub fn validate_workspace(state: &WorkspaceState) -> Result<()> {
    let mut cards = HashMap::with_capacity(state.cards.len());
    for card in &state.cards {
        if !card.width_fraction.is_finite() || card.width_fraction <= 0.0 {
            return Err(invalid_state!(
                "card {} has invalid width fraction {}",
                card.id,
                card.width_fraction
            ));
        }
        if cards.insert(card.id, (card, None)).is_some() {
            return Err(invalid_state!(
                "workspace {} contains duplicate card {}",
                state.id,
                card.id
            ));
        }
    }
    if let Some(focused) = state.focused
        && !cards
            .get(&focused)
            .is_some_and(|(card, _)| card.existence.is_open())
    {
        return Err(invalid_state!(
            "workspace {} focuses missing or closed card {}",
            state.id,
            focused
        ));
    }
    let mut channel_ids = BTreeSet::new();
    for channel in &state.channels {
        if !channel_ids.insert(channel.id) {
            return Err(invalid_state!("duplicate channel {}", channel.id));
        }
        for id in &channel.cards {
            match cards.get_mut(id) {
                Some((_, owner)) if owner.is_none() => *owner = Some(channel.id),
                _ => {
                    return Err(invalid_state!(
                        "channel {} references missing or multiply owned card {id}",
                        channel.id
                    ));
                }
            }
        }
        if channel.focused.is_some_and(|id| {
            !cards
                .get(&id)
                .is_some_and(|(card, owner)| *owner == Some(channel.id) && card.existence.is_open())
        }) {
            return Err(invalid_state!("channel {} has invalid focus", channel.id));
        }
    }
    if state
        .active_channel
        .is_some_and(|id| !channel_ids.contains(&id))
    {
        return Err(invalid_state!("active channel is missing"));
    }
    let mut card_ids: HashSet<CardId> = cards.into_keys().collect();
    for (device, layout) in &state.device_layouts {
        validate_device_layout(*device, layout, &card_ids, &channel_ids)?;
        card_ids.extend(layout.cards.iter().map(|card| card.id));
        channel_ids.extend(layout.channels.iter().map(|channel| channel.id));
    }
    Ok(())
}

/// What another device's layout has to satisfy, given the panes and channels
/// the window already holds as `taken_cards` and `taken_channels`: none of
/// its own may be among them, since a pane or channel shown for two devices
/// would be classified as either. Within the layout every pane is filed in
/// exactly one of its channels, and each channel lists and focuses only its
/// own panes. A window's focus and active channel are the primary's, so
/// nothing here may be named by them.
fn validate_device_layout(
    device: crate::device::DeviceId,
    layout: &crate::model::DeviceLayout,
    taken_cards: &HashSet<CardId>,
    taken_channels: &BTreeSet<ChannelId>,
) -> Result<()> {
    let mut owners: HashMap<CardId, (&CardState, Option<ChannelId>)> =
        HashMap::with_capacity(layout.cards.len());
    for card in &layout.cards {
        if !card.width_fraction.is_finite() || card.width_fraction <= 0.0 {
            return Err(invalid_state!(
                "device {device} card {} has invalid width fraction {}",
                card.id,
                card.width_fraction
            ));
        }
        if taken_cards.contains(&card.id) || owners.insert(card.id, (card, None)).is_some() {
            return Err(invalid_state!("device {device} repeats card {}", card.id));
        }
    }
    let mut channels = BTreeSet::new();
    for channel in &layout.channels {
        if taken_channels.contains(&channel.id) || !channels.insert(channel.id) {
            return Err(invalid_state!(
                "device {device} repeats channel {}",
                channel.id
            ));
        }
        for id in &channel.cards {
            match owners.get_mut(id) {
                Some((_, owner)) if owner.is_none() => *owner = Some(channel.id),
                _ => {
                    return Err(invalid_state!(
                        "device {device} channel {} references missing or multiply owned card {id}",
                        channel.id
                    ));
                }
            }
        }
        if channel.focused.is_some_and(|id| {
            !owners
                .get(&id)
                .is_some_and(|(card, owner)| *owner == Some(channel.id) && card.existence.is_open())
        }) {
            return Err(invalid_state!(
                "device {device} channel {} has invalid focus",
                channel.id
            ));
        }
    }
    if let Some((id, _)) = owners.iter().find(|(_, (_, owner))| owner.is_none()) {
        return Err(invalid_state!("device {device} card {id} is in no channel"));
    }
    Ok(())
}

/// Repairs the navigation references a dropped card leaves dangling.
///
/// Restoring a workspace without one of its cards is only useful if the result
/// is still *savable*: [`validate_workspace`] rejects a focus or a channel
/// membership that names a card the workspace does not contain, so leaving
/// them behind would trade one lost card for a workspace that can never be
/// written again.
pub(super) fn retarget_dropped_cards(state: &mut WorkspaceState) {
    let open: HashSet<CardId> = state
        .cards
        .iter()
        .filter(|card| card.existence.is_open())
        .map(|card| card.id)
        .collect();
    if state
        .focused
        .is_some_and(|focused| !open.contains(&focused))
    {
        state.focused = state
            .cards
            .iter()
            .find(|card| card.existence.is_open())
            .map(|card| card.id);
    }
    normalize_project_channels(&mut state.channels, &mut state.active_channel, &open);
}

/// Which [`Existence`] state a stored card row is in, without the tombstone
/// it carries.
///
/// The save path reads this for every row a workspace owns on every flush, and
/// nearly all of those rows are closed. It needs the state alone, so it reads
/// the state alone: an open row is recognized by its bytes, and any other row
/// is checked for well-formed JSON naming a known state rather than decoded
/// into a tombstone nothing on that path looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StoredExistence {
    Open,
    Closing,
    Closed,
}

impl StoredExistence {
    pub(super) fn parse(json: &str) -> Result<Self> {
        /// `Existence`'s external tags, with the content of each skipped.
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Tag {
            Open,
            Closing(serde::de::IgnoredAny),
            Closed(serde::de::IgnoredAny),
        }
        if json == OPEN_EXISTENCE_JSON {
            return Ok(Self::Open);
        }
        Ok(match from_json::<Tag>("card existence", json)? {
            Tag::Open => Self::Open,
            Tag::Closing(_) => Self::Closing,
            Tag::Closed(_) => Self::Closed,
        })
    }

    pub(super) fn is_open(self) -> bool {
        self == Self::Open
    }
}

/// How `Existence::Open` is stored, which `list_workspaces` also counts by.
pub(super) const OPEN_EXISTENCE_JSON: &str = "\"open\"";

/// The stored shape of a card, as far as the save path needs to know it.
pub(super) struct ExistingCard {
    pub(super) kind: PersistedCardKind,
    pub(super) existence: StoredExistence,
    /// Closed by the snapshot's omission rule, without a close operation.
    pub(super) snapshot_absence: bool,
    pub(super) generation: u64,
    /// Whether the row holds `content_json`. A terminal row that does holds the
    /// archived descriptor of a terminal another card has taken over.
    pub(super) has_content: bool,
    /// `None` for rows written before schema v3, and for rows whose content was
    /// changed by a path that does not maintain the fingerprint. Either way it
    /// never matches a computed fingerprint, so the card is simply rewritten.
    pub(super) content_hash: Option<i64>,
    /// Whether this is a row storage could not decode when it restored the
    /// workspace ([`UnrestoredCard`]). Its fingerprint describes content that
    /// cannot be read, so it does not show that an offer is already stored,
    /// and what it holds cannot be compared with an offer that replaces it.
    pub(super) unreadable: bool,
    /// The host confirmed this source maps to the immutable snapshot's offered terminal.
    /// Only set for an unreadable row while saving that snapshot.
    pub(super) verified_handoff_source: Option<TerminalId>,
}

pub(super) fn existing_cards(
    transaction: &Transaction<'_>,
    workspace_id: &str,
) -> Result<BTreeMap<CardId, ExistingCard>> {
    let mut statement = transaction.prepare_cached(
        "SELECT card_id, kind_tag, existence_json, generation, content_hash,
                content_json IS NOT NULL
         FROM cards WHERE workspace_id = ?1",
    )?;
    let rows = statement.query_map([workspace_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<i64>>(4)?,
            row.get::<_, bool>(5)?,
        ))
    })?;
    let mut cards = BTreeMap::new();
    for row in rows {
        let (id, kind, existence_json, generation, content_hash, has_content) = row?;
        let existence = StoredExistence::parse(&existence_json)?;
        let snapshot_absence = existence == StoredExistence::Closed
            && existence_json.contains(SNAPSHOT_ABSENCE_REASON)
            && from_json("card existence", &existence_json)
                .is_ok_and(|state| is_snapshot_absence(&state));
        cards.insert(
            parse_id("card", &id)?,
            ExistingCard {
                kind: PersistedCardKind::parse(&kind)?,
                existence,
                snapshot_absence,
                generation: i64_to_u64(generation, "card generation")?,
                has_content,
                content_hash,
                unreadable: false,
                verified_handoff_source: None,
            },
        );
    }
    Ok(cards)
}

pub(super) fn ensure_payload_identity(
    transaction: &Transaction<'_>,
    identity: &PayloadIdentity,
    payload_id: &str,
    card_id: &str,
) -> Result<()> {
    if let Some(existing_card) = transaction
        .prepare_cached(identity.card_by_payload)?
        .query_row([payload_id], |row| row.get::<_, String>(0))
        .optional()?
        && existing_card != card_id
    {
        return Err((identity.claimed)(payload_id, &existing_card));
    }

    if let Some(existing_id) = transaction
        .prepare_cached(identity.payload_by_card)?
        .query_row([card_id], |row| row.get::<_, String>(0))
        .optional()?
        && existing_id != payload_id
    {
        return Err((identity.replaced)(card_id, &existing_id, payload_id));
    }
    Ok(())
}

pub(super) fn load_workspace_manifest_connection(
    connection: &Connection,
    id: WorkspaceId,
) -> Result<Option<WorkspaceManifest>> {
    let workspace = connection
        .query_row(
            "SELECT generation, schema_version, existence_json, focused_card_id,
                    updated_at_unix_ms
             FROM workspaces WHERE workspace_id = ?1",
            [id.to_string()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((generation, schema_version, existence, focused, updated_at)) = workspace else {
        return Ok(None);
    };

    let mut statement = connection.prepare(
        "SELECT card_id, generation, ordinal, title, width_fraction, existence_json, kind_tag
         FROM cards WHERE workspace_id = ?1 ORDER BY ordinal, card_id",
    )?;
    let rows = statement.query_map([id.to_string()], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, f64>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
        ))
    })?;
    let mut cards = Vec::new();
    for row in rows {
        let (card_id, card_generation, ordinal, title, width, card_existence, kind) = row?;
        cards.push(CardSummary {
            id: parse_id("card", &card_id)?,
            generation: i64_to_u64(card_generation, "card generation")?,
            ordinal: i64_to_usize(ordinal, "card ordinal")?,
            title,
            width_fraction: width as f32,
            existence: from_json("card existence", &card_existence)?,
            kind: PersistedCardKind::parse(&kind)?,
        });
    }

    let mut channels = metadata(
        connection,
        &format!("workspace:{id}:navigation:{CHANNELS_FIELD}"),
    )?
    .map(|value| from_json("workspace channels", &value))
    .transpose()?
    .unwrap_or_default();
    let mut active_channel = metadata(
        connection,
        &format!("workspace:{id}:navigation:{ACTIVE_CHANNEL_FIELD}"),
    )?
    .map(|value| from_json("workspace active channel", &value))
    .transpose()?
    .flatten();
    normalize_project_channels(
        &mut channels,
        &mut active_channel,
        &cards
            .iter()
            .filter(|card| card.existence.is_open())
            .map(|card| card.id)
            .collect(),
    );

    let StoredDeviceLayouts {
        readable: device_layouts,
        unread: unread_device_layouts,
    } = load_device_layouts(connection, &id.to_string())?;
    let mut kept_chat_drafts: HashMap<CardId, KeptChatDraft> = metadata(
        connection,
        &format!("workspace:{id}:navigation:kept_chat_drafts"),
    )?
    .map(|value| {
        from_json::<HashMap<CardId, StoredKeptChatDraft>>("workspace closed chat drafts", &value)
            .map(|drafts| {
                drafts
                    .into_iter()
                    .map(|(card, draft)| (card, draft.restore()))
                    .collect()
            })
    })
    .transpose()?
    .unwrap_or_default();
    if let Some(value) = metadata(
        connection,
        &format!("workspace:{id}:navigation:kept_chat_unconfirmed"),
    )? {
        StoredKeptUnconfirmed::restore(
            from_json("workspace closed chats' messages not confirmed", &value)?,
            &mut kept_chat_drafts,
        );
    }
    Ok(Some(WorkspaceManifest {
        id,
        generation: i64_to_u64(generation, "workspace generation")?,
        schema_version: u32::try_from(schema_version)
            .map_err(|_| StoreError::corrupt_row("workspace schema version", schema_version))?,
        existence: from_json("workspace existence", &existence)?,
        focused: focused
            .as_deref()
            .map(|value| parse_id("card", value))
            .transpose()?,
        active_worktree: metadata(
            connection,
            &format!("workspace:{id}:navigation:active_worktree"),
        )?
        .map(|value| from_json("workspace active worktree", &value))
        .transpose()?
        .flatten(),
        worktree_focus: metadata(
            connection,
            &format!("workspace:{id}:navigation:worktree_focus"),
        )?
        .map(|value| from_json("workspace worktree focus", &value))
        .transpose()?
        .unwrap_or_default(),
        project_order: metadata(
            connection,
            &format!("workspace:{id}:navigation:project_order"),
        )?
        .map(|value| from_json("workspace project order", &value))
        .transpose()?
        .unwrap_or_default(),
        card_scopes: metadata(
            connection,
            &format!("workspace:{id}:navigation:card_scopes"),
        )?
        .map(|value| from_json("workspace card scopes", &value))
        .transpose()?
        .unwrap_or_default(),
        workspace_history: metadata(
            connection,
            &format!("workspace:{id}:navigation:workspace_history"),
        )?
        .map(|value| from_json("workspace history", &value))
        .transpose()?
        .unwrap_or_default(),
        bot_pages: metadata(connection, &format!("workspace:{id}:navigation:bot_pages"))?
            .map(|value| from_json("workspace bot pages", &value))
            .transpose()?
            .unwrap_or_default(),
        bot_runs: metadata(connection, &format!("workspace:{id}:navigation:bot_runs"))?
            .map(|value| from_json("workspace bot runs", &value))
            .transpose()?
            .unwrap_or_default(),
        repository_navigation: metadata(
            connection,
            &format!("workspace:{id}:navigation:repository_navigation"),
        )?
        .map(|value| from_json("workspace editor navigation", &value))
        .transpose()?
        .unwrap_or_default(),
        agent_updates: metadata(
            connection,
            &format!("workspace:{id}:navigation:agent_updates"),
        )?
        .map(|value| from_json("workspace unread agent updates", &value))
        .transpose()?
        .unwrap_or_default(),
        chat_drafts: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_drafts"),
        )?
        .map(|value| from_json("workspace chat drafts", &value))
        .transpose()?
        .unwrap_or_default(),
        chat_draft_attachments: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_draft_attachments"),
        )?
        .map(|value| from_json("workspace chat draft attachments", &value))
        .transpose()?
        .unwrap_or_default(),
        chat_draft_deliveries: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_draft_deliveries"),
        )?
        .map(|value| from_json("workspace chat draft deliveries", &value))
        .transpose()?
        .unwrap_or_default(),
        chat_drafts_sending: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_drafts_sending"),
        )?
        .map(|value| from_json("workspace chat drafts being sent", &value))
        .transpose()?
        .unwrap_or_default(),
        chat_draft_models: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_draft_models"),
        )?
        .map(|value| from_json("workspace chat draft models", &value))
        .transpose()?
        .unwrap_or_default(),
        // One this build can't read leaves the chat as it is, which its
        // composer shows.
        chat_next_choices: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_next_choices"),
        )?
        .and_then(|value| {
            from_json("workspace choices for chats' next messages", &value)
                .inspect_err(|error| {
                    tracing::warn!(%error, "left what was chosen for chats' next messages, which this build cannot read");
                })
                .ok()
        })
        .unwrap_or_default(),
        chat_waiting_messages: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_waiting_messages"),
        )?
        .map(|value| {
            from_json::<HashMap<CardId, StoredWaitingQueue>>(
                "workspace chat waiting messages",
                &value,
            )
            .map(|queues| {
                queues
                    .into_iter()
                    .map(|(card, queue)| (card, queue.restore()))
                    .collect()
            })
        })
        .transpose()?
        .unwrap_or_default(),
        chat_update_held: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_update_held"),
        )?
        .map(|value| from_json("workspace prompts held for an update", &value))
        .transpose()?
        .unwrap_or_default(),
        chat_reader_held: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_reader_held"),
        )?
        .and_then(|value| {
            from_json("workspace messages held for the reader", &value)
                .inspect_err(|error| {
                    tracing::warn!(%error, "left held messages this build cannot read in their drafts");
                })
                .ok()
        })
        .unwrap_or_default(),
        chat_unconfirmed: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_unconfirmed"),
        )?
        .map(|value| from_json("workspace messages not confirmed", &value))
        .transpose()?
        .unwrap_or_default(),
        recovered_chat_prompts: metadata(
            connection,
            &format!("workspace:{id}:navigation:recovered_chat_prompts"),
        )?
        .map(|value| from_json("workspace recovered chat prompts", &value))
        .transpose()?
        .unwrap_or_default(),
        kept_chat_drafts,
        unsent_text: metadata(connection, &unsent_text_key(&id.to_string()))?
            .and_then(|value| {
                from_json("workspace unsent text", &value)
                    .inspect_err(|error| {
                        tracing::warn!(%error, "kept unsent text this build cannot read");
                    })
                    .ok()
            })
            .unwrap_or_default(),
        stopping_chats: metadata(
            connection,
            &format!("workspace:{id}:navigation:stopping_chats"),
        )?
        .map(|value| from_json("closed chats still stopping", &value))
        .transpose()?
        .unwrap_or_default(),
        device_layouts,
        unread_device_layouts,
        pending_chat_close_acknowledgements: metadata(
            connection,
            &format!("workspace:{id}:navigation:pending_chat_close_acknowledgements"),
        )?
        .map(|value| from_json("pending chat close acknowledgements", &value))
        .transpose()?
        .unwrap_or_default(),
        closed_card_devices: metadata(
            connection,
            &format!("workspace:{id}:navigation:closed_card_devices"),
        )?
        .map(|value| from_json("closed card devices", &value))
        .transpose()?
        .unwrap_or_default(),
        pending_chat_pane_removals: metadata(
            connection,
            &format!("workspace:{id}:navigation:pending_chat_pane_removals"),
        )?
        .map(|value| from_json("pending chat pane removals", &value))
        .transpose()?
        .unwrap_or_default(),
        pending_pane_closes: metadata(
            connection,
            &format!("workspace:{id}:navigation:pending_pane_closes"),
        )?
        .map(|value| from_json("pending pane closes", &value))
        .transpose()?
        .unwrap_or_default(),
        releasing_terminals: metadata(
            connection,
            &format!("workspace:{id}:navigation:releasing_terminals"),
        )?
        .map(|value| from_json("terminals still releasing", &value))
        .transpose()?
        .unwrap_or_default(),
        deferred_pane_removals: metadata(
            connection,
            &format!("workspace:{id}:navigation:deferred_pane_removals"),
        )?
        .map(|value| from_json("pane removals waiting for their views", &value))
        .transpose()?
        .unwrap_or_default(),
        local_only_cards: metadata(
            connection,
            &format!("workspace:{id}:navigation:local_only_cards"),
        )?
        .map(|value| from_json("local-only pane identities", &value))
        .transpose()?
        .unwrap_or_default(),
        history_chat_readers: metadata(
            connection,
            &format!("workspace:{id}:navigation:history_chat_readers"),
        )?
        .map(|value| from_json("read-only chat readers", &value))
        .transpose()?
        .unwrap_or_default(),
        pending_chat_admissions: metadata(
            connection,
            &format!("workspace:{id}:navigation:pending_chat_admissions"),
        )?
        .map(|value| from_json("pending shared chat admission", &value))
        .transpose()?
        .unwrap_or_default(),
        pending_terminal_creations: metadata(
            connection,
            &format!("workspace:{id}:navigation:pending_terminal_creations"),
        )?
        .map(|value| from_json("pending terminal creation identities", &value))
        .transpose()?
        .unwrap_or_default(),
        workspace_model_identity: metadata(
            connection,
            &format!("workspace:{id}:navigation:workspace_model_identity"),
        )?
        .map(|value| from_json("workspace model identity", &value))
        .transpose()?
        .unwrap_or_default(),
        channels,
        active_channel,
        cards,
        updated_at_unix_ms: updated_at,
    }))
}

pub(super) fn load_card_connection(
    connection: &Connection,
    id: CardId,
    current_boot: &BootId,
    proof: Option<&HostSessionProof>,
) -> Result<Option<CardState>> {
    let row = connection
        .query_row(
            "SELECT generation, title, width_fraction, existence_json, kind_tag, content_json
             FROM cards WHERE card_id = ?1",
            [id.to_string()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, f64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((generation, title, width, existence, kind, content)) = row else {
        return Ok(None);
    };
    let existence = from_json("card existence", &existence)?;
    let archived = matches!(existence, Existence::Closed { .. }) && content.is_some();
    let kind = load_card_kind(
        connection,
        id,
        PersistedCardKind::parse(&kind)?,
        archived,
        content.as_deref(),
    )?;
    let kind = match kind {
        CardKind::Terminal(mut terminal) if !archived => {
            terminal.continuity =
                continuity_for_restore(terminal.continuity, &terminal.launch, current_boot, proof);
            CardKind::Terminal(terminal)
        }
        kind => kind,
    };
    Ok(Some(CardState {
        id,
        generation: i64_to_u64(generation, "card generation")?,
        title,
        width_fraction: width as f32,
        existence,
        kind,
    }))
}

pub(super) fn load_card_kind(
    connection: &Connection,
    id: CardId,
    kind: PersistedCardKind,
    archived: bool,
    content: Option<&str>,
) -> Result<CardKind> {
    Ok(match kind {
        PersistedCardKind::Terminal => CardKind::Terminal(match content.filter(|_| archived) {
            Some(content) => from_json("archived terminal", content)?,
            None => load_terminal_record(connection, id)?,
        }),
        PersistedCardKind::Chat => {
            let session: crate::chat::Session = from_json(
                "chat card",
                content.ok_or_else(|| {
                    StoreError::corrupt_row(format!("chat card {id}"), "missing payload")
                })?,
            )?;
            if !session.has_valid_native_continuity() {
                return Err(StoreError::corrupt_row(
                    format!("chat card {id}"),
                    "invalid native continuity evidence",
                ));
            }
            CardKind::Chat(session)
        }
        PersistedCardKind::Browser => CardKind::Browser(load_browser(connection, id)?),
        PersistedCardKind::PullRequests => CardKind::PullRequests(from_json(
            "pull request card",
            content.ok_or_else(|| {
                StoreError::corrupt_row(format!("pull request card {id}"), "missing payload")
            })?,
        )?),
        PersistedCardKind::Repository => CardKind::Repository(from_json(
            "repository card",
            content.ok_or_else(|| {
                StoreError::corrupt_row(format!("repository card {id}"), "missing payload")
            })?,
        )?),
        PersistedCardKind::Settings => CardKind::Settings,
        PersistedCardKind::Accounts => CardKind::Accounts,
        PersistedCardKind::Automations => CardKind::Automations,
        PersistedCardKind::Work => CardKind::Work,
    })
}

pub(super) fn load_terminal_record(
    connection: &Connection,
    card_id: CardId,
) -> Result<TerminalSession> {
    load_terminal_record_at_schema(connection, card_id, CURRENT_SCHEMA_VERSION)
}

// Read-only upgrade inspection must not run DDL against old window copies.
// Missing historical fields mean no recorded provenance, never new authority.
pub(super) fn terminal_provenance_columns(
    version: u32,
) -> (&'static str, &'static str, &'static str) {
    (
        if version >= 5 {
            "r.recovery_origin"
        } else {
            "NULL"
        },
        if version >= 8 {
            "r.owned_codex_listener"
        } else {
            "NULL"
        },
        if version >= 11 {
            "r.predecessor"
        } else {
            "NULL"
        },
    )
}

pub(super) fn load_terminal_record_at_schema(
    connection: &Connection,
    card_id: CardId,
    version: u32,
) -> Result<TerminalSession> {
    let (origin, listener, predecessor) = terminal_provenance_columns(version);
    // `.optional()` rather than `?`: a terminal card whose recipe row is gone
    // is a per-card restore failure the caller can report, not a raw
    // `QueryReturnedNoRows` that used to abort the whole workspace restore.
    let recipe = connection
        .query_row(
            &format!("SELECT r.terminal_id, r.recipe_json, r.continuity_json, r.resume_hint, {origin}, {listener}, {predecessor}
             FROM terminal_recipes r WHERE r.card_id = ?1"),
            [card_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((
        terminal_id,
        recipe_json,
        continuity_json,
        resume_hint,
        recovery_origin,
        owned_codex_listener,
        predecessor,
    )) = recipe
    else {
        return Err(StoreError::corrupt_row(
            format!("terminal card {card_id}"),
            "missing launch recipe",
        ));
    };
    let terminal_id: TerminalId = parse_id("terminal", &terminal_id)?;
    let launch = from_json("terminal recipe", &recipe_json)?;
    let continuity = from_json("terminal continuity", &continuity_json)?;
    let transcript_path = connection
        .query_row(
            "SELECT path_json FROM transcript_metadata WHERE terminal_id = ?1",
            [terminal_id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|path| from_json("transcript path", &path))
        .transpose()?;

    let terminal = TerminalSession {
        owned_codex_listener: owned_codex_listener
            .map(|value| from_json("owned Codex listener", &value))
            .transpose()?,
        recovery_origin: recovery_origin
            .map(|id| parse_id("terminal recovery origin", &id))
            .transpose()?,
        predecessor: predecessor
            .map(|id| parse_id("terminal predecessor", &id))
            .transpose()?,
        id: terminal_id,
        launch,
        transcript_path,
        resume_hint,
        continuity,
    };
    if terminal.owned_codex_listener.is_some() && !terminal.owns_codex_listener() {
        return Err(StoreError::corrupt_row(
            format!("terminal card {card_id}"),
            "invalid owned listener evidence",
        ));
    }
    Ok(terminal)
}

fn continuity_for_restore(
    continuity: TerminalContinuity,
    recipe: &crate::model::LaunchRecipe,
    current_boot: &BootId,
    proof: Option<&HostSessionProof>,
) -> TerminalContinuity {
    match continuity {
        TerminalContinuity::Live {
            host_session_id,
            boot_id,
            host_incarnation,
        }
        | TerminalContinuity::DetachedSameBoot {
            host_session_id,
            boot_id,
            host_incarnation,
        } => {
            if &boot_id != current_boot {
                return TerminalContinuity::RelaunchAvailable {
                    recipe: recipe.clone(),
                    last_exit: None,
                };
            }
            let exact_match = proof.is_some_and(|proof| {
                proof.is_complete()
                    && proof.host_session_id == host_session_id
                    && proof.boot_id == boot_id
                    && proof.host_incarnation == host_incarnation
            });
            if exact_match {
                TerminalContinuity::Live {
                    host_session_id,
                    boot_id,
                    host_incarnation,
                }
            } else {
                TerminalContinuity::DetachedSameBoot {
                    host_session_id,
                    boot_id,
                    host_incarnation,
                }
            }
        }
        TerminalContinuity::RelaunchAvailable { last_exit, .. } => {
            TerminalContinuity::RelaunchAvailable {
                recipe: recipe.clone(),
                last_exit,
            }
        }
        other @ (TerminalContinuity::Exited { .. } | TerminalContinuity::Failed { .. }) => other,
    }
}

fn load_browser(connection: &Connection, card_id: CardId) -> Result<BrowserSession> {
    // Optional for the same reason as the terminal recipe: a missing payload
    // row is a diagnosable per-card failure, not a bare `QueryReturnedNoRows`.
    let row = connection
        .query_row(
            "SELECT browser_id, current_url, history_json, history_index, scroll_x, scroll_y,
                    fidelity
             FROM browser_restore WHERE card_id = ?1",
            [card_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, f64>(4)?,
                    row.get::<_, f64>(5)?,
                    row.get::<_, String>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((browser_id, current_url, history_json, history_index, scroll_x, scroll_y, fidelity)) =
        row
    else {
        return Err(StoreError::corrupt_row(
            format!("browser card {card_id}"),
            "missing restore state",
        ));
    };
    let fidelity = match fidelity.as_str() {
        "history_and_scroll" => BrowserRestoreFidelity::HistoryAndScroll,
        "url_only" => BrowserRestoreFidelity::UrlOnly,
        other => {
            return Err(StoreError::corrupt_row(
                "browser restore fidelity",
                format!("invalid value `{other}`"),
            ));
        }
    };
    let mut history: Vec<url::Url> = from_json("browser history", &history_json)?;
    let mut history_index = i64_to_usize(history_index, "browser history index")?;
    // A vector written by a build that predates the cap is trimmed on the way
    // in, so an oversized history is reclaimed instead of carried forever.
    crate::model::trim_browser_history(&mut history, &mut history_index);
    let browser = BrowserSession {
        id: parse_id("browser", &browser_id)?,
        current_url: url::Url::parse(&current_url)
            .map_err(|error| StoreError::corrupt_row("browser URL", error))?,
        history,
        history_index,
        scroll_x,
        scroll_y,
        fidelity,
    };
    validate_browser_descriptor(&browser)
        .map_err(|error| StoreError::corrupt_row(format!("browser card {card_id}"), error))?;
    Ok(browser)
}

pub(super) fn validate_browser_descriptor(browser: &BrowserSession) -> Result<()> {
    if browser.history.is_empty() {
        return Err(invalid_state!(
            "browser {} has empty durable history",
            browser.id
        ));
    }
    if browser.history_index >= browser.history.len() {
        return Err(invalid_state!(
            "browser {} history index {} exceeds history length {}",
            browser.id,
            browser.history_index,
            browser.history.len()
        ));
    }
    if !browser.scroll_x.is_finite() || !browser.scroll_y.is_finite() {
        return Err(invalid_state!(
            "browser {} has non-finite scroll coordinates",
            browser.id
        ));
    }
    Ok(())
}

pub(super) fn card_kind(kind: &CardKind) -> PersistedCardKind {
    match kind {
        CardKind::Terminal(_) => PersistedCardKind::Terminal,
        CardKind::Chat(_) => PersistedCardKind::Chat,
        CardKind::Browser(_) => PersistedCardKind::Browser,
        CardKind::PullRequests(_) => PersistedCardKind::PullRequests,
        CardKind::Repository(_) => PersistedCardKind::Repository,
        CardKind::Settings => PersistedCardKind::Settings,
        CardKind::Accounts => PersistedCardKind::Accounts,
        CardKind::Automations => PersistedCardKind::Automations,
        CardKind::Work => PersistedCardKind::Work,
    }
}

/// Reads one stored generation. Takes a connection rather than a transaction so
/// the save path's checks and the rebase path's plain read share it; a
/// `Transaction` derefs to its `Connection`.
pub(super) fn select_generation(
    connection: &Connection,
    sql: &'static str,
    id: &str,
) -> Result<Option<u64>> {
    connection
        .prepare_cached(sql)?
        .query_row([id], |row| row.get::<_, i64>(0))
        .optional()?
        .map(|value| i64_to_u64(value, "stored generation"))
        .transpose()
}

pub(super) fn select_existence(
    transaction: &Transaction<'_>,
    sql: &'static str,
    id: &str,
) -> Result<Option<Existence>> {
    transaction
        .prepare_cached(sql)?
        .query_row([id], |row| row.get::<_, String>(0))
        .optional()?
        .map(|value| from_json("entity existence", &value))
        .transpose()
}

/// Refuses, with `refusal`, to reopen what storage holds closed.
pub(super) fn reject_tombstone_resurrection(
    stored: Option<Existence>,
    incoming: &Existence,
    refusal: impl FnOnce() -> StoreError,
) -> Result<()> {
    if matches!(stored, Some(Existence::Closed { .. }))
        && !matches!(incoming, Existence::Closed { .. })
    {
        return Err(refusal());
    }
    Ok(())
}

pub(super) fn check_generation(
    kind: &str,
    id: impl std::fmt::Display,
    expected: u64,
    actual: Option<u64>,
) -> Result<()> {
    let actual = actual.unwrap_or(0);
    if expected != actual {
        return Err(StoreError::StaleGeneration {
            entity: format!("{kind} {id}"),
            expected,
            actual,
        });
    }
    Ok(())
}

pub(super) fn next_generation(
    expected: u64,
    kind: &'static str,
    id: impl std::fmt::Display,
) -> Result<u64> {
    expected.checked_add(1).ok_or_else(|| {
        StoreError::InvalidState(Violation::of_kind(
            "{kind} {id} exhausted its generation counter",
            kind,
            format!("{kind} {id} exhausted its generation counter"),
        ))
    })
}

/// Where a workspace keeps what was typed outside its chats and not sent.
pub(super) fn unsent_text_key(workspace_id: &str) -> String {
    format!("workspace:{workspace_id}:navigation:unsent_text")
}

/// Where a workspace keeps what it shows of other devices.
pub(super) fn device_layouts_key(workspace_id: &str) -> String {
    format!("workspace:{workspace_id}:device_layouts")
}

/// What a workspace stores of other devices' layouts, as this build reads it.
struct StoredDeviceLayouts {
    /// Each readable, non-empty layout.
    readable: BTreeMap<crate::device::DeviceId, crate::model::DeviceLayout>,
    /// How many devices' layouts could not be read.
    unread: usize,
}

/// What workspace `workspace_id` shows of other devices. Each device's layout
/// is read on its own, so one that a newer build wrote, or that is damaged,
/// costs only where that device's panes were shown: the window opens without
/// them rather than without every device's, and the stored layout stays for
/// a build that can read it (see [`save_device_layouts`]). An entry under a
/// key that names no device, or a stored value that is not a map of layouts
/// at all, is no build's: it is discarded.
fn load_device_layouts(connection: &Connection, workspace_id: &str) -> Result<StoredDeviceLayouts> {
    let mut layouts = StoredDeviceLayouts {
        readable: BTreeMap::new(),
        unread: 0,
    };
    let Some(value) = metadata(connection, &device_layouts_key(workspace_id))? else {
        return Ok(layouts);
    };
    let stored = match serde_json::from_str::<serde_json::Map<String, Value>>(&value) {
        Ok(stored) => stored,
        Err(error) => {
            tracing::error!(%error, "discarded other devices' saved layouts");
            layouts.unread = 1;
            return Ok(layouts);
        }
    };
    for (device, layout) in stored {
        if device.parse::<crate::device::DeviceId>().is_err() {
            // No window can hold a layout under it, so no build can let go
            // of it: it is dropped here, and by the next save.
            tracing::error!(%device, "discarded a saved layout of no device");
            continue;
        }
        match read_device_layout(&device, &layout) {
            Ok((_, layout)) if layout.is_empty() => {}
            Ok((device, layout)) => {
                layouts.readable.insert(device, layout);
            }
            Err(error) => {
                tracing::warn!(%device, %error, "kept a device's saved layout this build cannot read");
                layouts.unread += 1;
            }
        }
    }
    Ok(layouts)
}

fn read_device_layout(
    device: &str,
    layout: &Value,
) -> std::result::Result<(crate::device::DeviceId, crate::model::DeviceLayout), String> {
    let device = device
        .parse()
        .map_err(|error: uuid::Error| error.to_string())?;
    let layout =
        crate::model::DeviceLayout::deserialize(layout).map_err(|error| error.to_string())?;
    Ok((device, layout))
}

/// Leaves out of `manifest` each other device's layout that does not fit
/// beside the primary's panes and channels, or an earlier device's, and
/// returns how many. Such a layout is no build's to write, so it is not kept.
pub(super) fn admit_device_layouts(manifest: &mut WorkspaceManifest) -> usize {
    let mut cards: HashSet<CardId> = manifest.cards.iter().map(|card| card.id).collect();
    let mut channels: BTreeSet<ChannelId> =
        manifest.channels.iter().map(|channel| channel.id).collect();
    let before = manifest.device_layouts.len();
    manifest.device_layouts.retain(|device, layout| {
        if let Err(error) = validate_device_layout(*device, layout, &cards, &channels) {
            tracing::error!(%error, "left out a device's saved layout");
            return false;
        }
        cards.extend(layout.cards.iter().map(|card| card.id));
        channels.extend(layout.channels.iter().map(|channel| channel.id));
        true
    });
    before - manifest.device_layouts.len()
}

/// Stores what `state` shows of other devices under `key`. Layouts of
/// devices the window holds none for, and that this build could not read,
/// are kept as stored, so a build that can read them still finds them; a
/// layout the window does hold, or has let go of, is the window's to write,
/// preserving unknown fields written by another release. What names no device,
/// or is no map of layouts, is not kept. Empty layouts are not stored. The
/// value is only rewritten when it changes.
pub(super) fn save_device_layouts(
    transaction: &Transaction<'_>,
    key: &str,
    state: &WorkspaceState,
) -> Result<()> {
    use serde_json::value::RawValue;

    let Some(value) = metadata(transaction, key)? else {
        if state
            .device_layouts
            .values()
            .all(crate::model::DeviceLayout::is_empty)
        {
            return Ok(());
        }
        return set_metadata(transaction, key, &to_json(&held_layouts(state)?)?);
    };
    let stored_map =
        serde_json::from_str::<BTreeMap<String, Box<RawValue>>>(&value).unwrap_or_default();
    let mut merged = BTreeMap::new();
    for (device, raw) in &stored_map {
        if device
            .parse::<crate::device::DeviceId>()
            .is_ok_and(|device| !state.device_layouts.contains_key(&device))
            && serde_json::from_str::<crate::model::DeviceLayout>(raw.get()).is_err()
        {
            merged.insert(device.clone(), raw.clone());
        }
    }
    for (device, layout) in &state.device_layouts {
        if layout.is_empty() {
            continue;
        }
        let device_key = device.to_string();
        let json = match stored_map.get(&device_key) {
            Some(stored_raw) => keep_unknown(stored_raw.get(), layout)?,
            None => to_json(layout)?,
        };
        merged.insert(device_key, RawValue::from_string(json)?);
    }
    if merged.is_empty() {
        transaction
            .prepare_cached("DELETE FROM metadata WHERE key = ?1")?
            .execute([key])?;
        return Ok(());
    }
    let merged_json = to_json(&merged)?;
    if merged_json == value {
        return Ok(());
    }
    set_metadata(transaction, key, &merged_json)
}

/// The non-empty layouts `state` holds, keyed as stored.
fn held_layouts(state: &WorkspaceState) -> Result<BTreeMap<String, &crate::model::DeviceLayout>> {
    Ok(state
        .device_layouts
        .iter()
        .filter(|(_, layout)| !layout.is_empty())
        .map(|(device, layout)| (device.to_string(), layout))
        .collect())
}

pub(super) fn metadata(connection: &Connection, key: &str) -> Result<Option<String>> {
    Ok(connection
        .prepare_cached("SELECT value FROM metadata WHERE key = ?1")?
        .query_row([key], |row| row.get(0))
        .optional()?)
}

/// Stores `value` under `key`. A value storage already holds is left alone,
/// so a flush that repeats the window's navigation dirties no page for it.
pub(super) fn set_metadata(transaction: &Transaction<'_>, key: &str, value: &str) -> Result<()> {
    transaction
        .prepare_cached(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value
             WHERE value IS NOT excluded.value",
        )?
        .execute(params![key, value])?;
    Ok(())
}

/// Stores `value` as JSON under `key`, keeping unknown fields from any stored
/// value that decodes as `T`.
pub(super) fn set_json_metadata<T: Serialize + DeserializeOwned>(
    transaction: &Transaction<'_>,
    key: &str,
    value: &T,
) -> Result<()> {
    let new_json = to_json(value)?;
    let Some(stored) = metadata(transaction, key)? else {
        return set_metadata(transaction, key, &new_json);
    };
    if stored == new_json {
        return Ok(());
    }
    let merged = keep_unknown(&stored, value)?;
    if merged == stored {
        return Ok(());
    }
    set_metadata(transaction, key, &merged)
}

/// Stores a map in key order under `key`, keeping unknown fields on each entry
/// already stored under the same key.
pub(super) fn set_map_metadata<'a, K, V>(
    transaction: &Transaction<'_>,
    key: &str,
    entries: impl IntoIterator<Item = (&'a K, &'a V)>,
) -> Result<()>
where
    K: Ord + Serialize + DeserializeOwned + 'a,
    V: Serialize + DeserializeOwned + 'a,
{
    use serde_json::value::RawValue;

    let ordered: BTreeMap<&K, &V> = entries.into_iter().collect();
    let new_json = to_json(&ordered)?;
    let Some(stored) = metadata(transaction, key)? else {
        return set_metadata(transaction, key, &new_json);
    };
    if stored == new_json {
        return Ok(());
    }
    if ordered.is_empty() {
        return set_metadata(transaction, key, &new_json);
    }
    let Ok(stored_map) = serde_json::from_str::<BTreeMap<K, Box<RawValue>>>(&stored) else {
        return set_metadata(transaction, key, &new_json);
    };
    let mut merged = BTreeMap::new();
    for (entry_key, entry_value) in ordered {
        let json = match stored_map.get(entry_key) {
            Some(stored_raw) => keep_unknown(stored_raw.get(), entry_value)?,
            None => to_json(entry_value)?,
        };
        merged.insert(entry_key, RawValue::from_string(json)?);
    }
    let merged_json = to_json(&merged)?;
    if merged_json == stored {
        return Ok(());
    }
    set_metadata(transaction, key, &merged_json)
}

/// Serializes a map in key order. A `HashMap` iterates in an order of its own,
/// so equal navigation would otherwise be stored as different bytes and the
/// unchanged-value check in [`set_metadata`] could never hold.
pub(super) fn ordered_map_json<K: Ord + Serialize, V: Serialize>(
    map: &HashMap<K, V>,
) -> Result<String> {
    to_json(&map.iter().collect::<BTreeMap<_, _>>())
}

/// Serializes a set in order, for the reason [`ordered_map_json`] gives.
pub(super) fn ordered_set_json<T: Ord + Serialize>(set: &HashSet<T>) -> Result<String> {
    to_json(&set.iter().collect::<BTreeSet<_>>())
}

pub(super) fn to_json(value: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

pub(super) fn from_json<T: DeserializeOwned>(kind: &str, value: &str) -> Result<T> {
    serde_json::from_str(value).map_err(|error| StoreError::corrupt_row(kind, error))
}

/// Decodes JSON read with [`column_bytes`].
pub(super) fn from_json_bytes<T: DeserializeOwned>(kind: &str, value: &[u8]) -> Result<T> {
    serde_json::from_slice(value).map_err(|error| StoreError::corrupt_row(kind, error))
}

/// The bytes of a TEXT or BLOB column. SQLite does not check that TEXT is
/// UTF-8, so reading a column as `String` fails on a row that is not, and with
/// it the whole query. Read as bytes, the row is left for its own decode to
/// reject.
pub(super) fn column_bytes(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Vec<u8>> {
    let value = row.get_ref(index)?;
    value.as_bytes().map(<[u8]>::to_vec).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(index, value.data_type(), Box::new(error))
    })
}

pub(super) fn parse_id<T>(kind: &'static str, value: &str) -> Result<T>
where
    T: FromStr<Err = uuid::Error>,
{
    value.parse().map_err(|source| StoreError::InvalidUuid {
        kind,
        value: value.to_owned(),
        source,
    })
}

pub(super) fn now_unix_ms() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    i64::try_from(millis).unwrap_or(i64::MAX)
}

pub(super) fn u64_to_i64(value: u64, kind: &'static str) -> Result<i64> {
    i64::try_from(value).map_err(|_| integer_out_of_range(kind))
}

pub(super) fn usize_to_i64(value: usize, kind: &'static str) -> Result<i64> {
    i64::try_from(value).map_err(|_| integer_out_of_range(kind))
}

fn integer_out_of_range(kind: &'static str) -> StoreError {
    StoreError::InvalidState(Violation::of_kind(
        "{kind} exceeds SQLite INTEGER range",
        kind,
        format!("{kind} exceeds SQLite INTEGER range"),
    ))
}

pub(super) fn i64_to_u64(value: i64, kind: &str) -> Result<u64> {
    u64::try_from(value).map_err(|_| StoreError::corrupt_row(kind, "negative stored value"))
}

pub(super) fn i64_to_usize(value: i64, kind: &str) -> Result<usize> {
    usize::try_from(value)
        .map_err(|_| StoreError::corrupt_row(kind, "stored value outside supported range"))
}
