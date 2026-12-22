use super::*;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Census {
    pub terminals: Vec<TerminalSession>,
    pub chats: Vec<Session>,
    pub snapshots: Vec<super::super::floor::StoppedSnapshot>,
    #[serde(default)]
    pub aliases: Vec<Session>,
    #[serde(default)]
    pub presentations: Vec<super::super::floor::Presentation>,
    /// The conversations with work in flight when the census was taken.
    /// Absent from censuses taken before it was recorded, and empty when
    /// nothing was under way, so their bytes are unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub in_flight: Vec<crate::update::in_flight::InFlight>,
}

/// A census embedded in durable JSON evidence. Carry the original JSON value
/// through receipts and records so every reader verifies the same bytes.
#[derive(Clone)]
pub struct StoredCensus {
    pub(super) value: Census,
    pub(super) original: Option<Arc<serde_json::value::RawValue>>,
}

impl std::fmt::Debug for StoredCensus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.value, formatter)
    }
}

impl From<Census> for StoredCensus {
    fn from(value: Census) -> Self {
        Self {
            value,
            original: None,
        }
    }
}

impl StoredCensus {
    pub(super) fn hash(&self) -> Result<String, serde_json::Error> {
        match &self.original {
            Some(original) => Ok(digest(original.get().as_bytes())),
            None => serde_json::to_vec(&self.value).map(|bytes| digest(&bytes)),
        }
    }

    pub(crate) fn same_bytes(&self, other: &Self) -> Result<bool, serde_json::Error> {
        match (&self.original, &other.original) {
            (Some(left), Some(right)) => Ok(left.get() == right.get()),
            _ => Ok(self.hash()? == other.hash()?),
        }
    }

    pub(super) fn freeze(&mut self) -> Result<(), serde_json::Error> {
        if self.original.is_none() {
            self.original = Some(serde_json::value::to_raw_value(&self.value)?.into());
        }
        Ok(())
    }
}

impl Deref for StoredCensus {
    type Target = Census;

    fn deref(&self) -> &Census {
        &self.value
    }
}

impl DerefMut for StoredCensus {
    fn deref_mut(&mut self) -> &mut Census {
        self.original = None;
        &mut self.value
    }
}

impl PartialEq for StoredCensus {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl Serialize for StoredCensus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.original {
            Some(original) => original.serialize(serializer),
            None => self.value.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for StoredCensus {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let original = Box::<serde_json::value::RawValue>::deserialize(deserializer)?;
        // As bytes, which is how every other record is read: `from_str` would
        // compile the whole census again for a second reader.
        let value =
            serde_json::from_slice(original.get().as_bytes()).map_err(serde::de::Error::custom)?;
        Ok(Self {
            value,
            original: Some(original.into()),
        })
    }
}

#[cfg(all(feature = "host", any(test, target_os = "macos")))]
impl Census {
    pub(super) fn can_park_carried_work(&self) -> bool {
        !self.terminals.is_empty()
            && self.chats.iter().all(|chat| {
                chat.launch.provider == crate::agent::Provider::Codex
                    && chat.terminal.is_none()
                    && chat.native_continuity.retains_provider()
            })
    }
}

/// Transcript pages captured before preparation. [`Census::fit_pages`] fits
/// their total to the evidence; a long conversation is never refused.
#[derive(Default)]
pub struct SnapshotCapture {
    pub(super) snapshots: Vec<super::super::floor::StoppedSnapshot>,
    pub(super) pages: Vec<super::super::floor::Page>,
}

/// Pages beyond this many bytes are shortened while capture continues, so a
/// daemon with hundreds of long chats is never held in memory at once.
pub(super) const CAPTURE_COMPACTION: usize = 2 * SNAPSHOT_LIMIT;

impl SnapshotCapture {
    pub fn push(
        &mut self,
        source: Session,
        mut snapshot: crate::chat::Snapshot,
    ) -> Result<(), String> {
        if [&source.launch.session_id, &snapshot.session_id]
            .into_iter()
            .flatten()
            .any(|identity| identity.is_empty() || identity.len() > 1024)
        {
            return Err(
                "The captured conversation identity is invalid; the source was not prepared".into(),
            );
        }
        if let (Some(known), Some(captured)) = (&source.launch.session_id, &snapshot.session_id)
            && known != captured
        {
            return Err("The captured conversation changed from its reviewed identity; the source was not prepared".into());
        }
        super::super::floor::retain_reader_fields(&mut snapshot);
        let continuation = super::super::floor::paused_continuation(&source);
        let saved = super::super::floor::StoppedSnapshot {
            source,
            snapshot,
            limitation: Some(format!(
                "Paused after an incomplete update. This page was captured before preparation; later output may remain in the provider's conversation storage. The original provider could not be reattached, and no replacement was started. {continuation}"
            )),
        };
        self.pages
            .push(super::super::floor::Page::of(&saved.snapshot)?);
        self.snapshots.push(saved);
        if self
            .pages
            .iter()
            .map(super::super::floor::Page::bytes)
            .sum::<usize>()
            > CAPTURE_COMPACTION
        {
            // No fitting grants pages more than the whole transcript budget
            // between them, so their fair shares of it bound what each keeps.
            super::super::floor::keep_fair_shares(
                &mut self.snapshots,
                &mut self.pages,
                SNAPSHOT_LIMIT,
            );
        }
        Ok(())
    }
    pub fn finish(self) -> Vec<super::super::floor::StoppedSnapshot> {
        self.snapshots
    }
}

/// Bytes kept free beyond the evidence measured before preparation.
pub(super) const FIT_MARGIN: usize = 64 * 1024;

pub(super) fn encoded_size(value: &impl Serialize, limit: usize) -> Result<usize, String> {
    struct Count {
        used: usize,
        limit: usize,
    }
    impl Write for Count {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.used = self
                .used
                .checked_add(bytes.len())
                .filter(|size| *size <= self.limit)
                .ok_or_else(|| {
                    io::Error::other(format!(
                        "Recovery evidence exceeds its {}-byte limit; the source was not prepared",
                        self.limit
                    ))
                })?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count { used: 0, limit };
    serde_json::to_writer(&mut count, value).map_err(|e| e.to_string())?;
    Ok(count.used)
}

// ChatList retains the terminal descriptor issued to a paired native view;
// List projects attachment state for its own connection and may enrich a
// resume hint. Normalize those observations only while both descriptors still
// prove the same complete live daemon owner. Preserve every identity field.
pub(super) fn same_captured_terminal(
    left: &TerminalSession,
    right: &TerminalSession,
    source: &HostSessionProof,
) -> bool {
    if left == right {
        return true;
    }
    if !source.is_complete()
        || left.continuity.live_proof().as_ref() != Some(source)
        || right.continuity.live_proof().as_ref() != Some(source)
    {
        return false;
    }
    let mut projected = left.clone();
    projected.continuity = right.continuity.clone();
    projected.resume_hint = right.resume_hint.clone();
    projected == *right
}

impl Census {
    pub fn terminal_ids(&self) -> BTreeSet<TerminalId> {
        self.terminals
            .iter()
            .map(|source| source.id)
            .chain(
                self.chats
                    .iter()
                    .filter_map(|source| source.terminal.as_ref().map(|terminal| terminal.id)),
            )
            .collect()
    }
    /// Fit the captured transcript pages into every bound that carries them
    /// unshortened: this census, its stopped-pane record and the preparation
    /// receipt. Each page keeps its newest entries within a fair share of
    /// what the identity and ownership evidence leaves, and says when it lost
    /// older ones. Only that evidence, which is never shortened, can refuse.
    pub(crate) fn fit_pages(
        &mut self,
        source: &HostSessionProof,
        reviewed: &DaemonImpact,
        windows: &[String],
    ) -> Result<(), String> {
        let bounds = self.identity_bounds(source, reviewed, windows)?;
        if let Some(refusal) = self.refusal(&bounds, source, reviewed, windows)? {
            return Err(refusal);
        }
        let budget = bounds
            .iter()
            .map(|bound| bound.room())
            .min()
            .unwrap_or_default();
        let mut pages = self
            .snapshots
            .iter()
            .map(|saved| super::super::floor::Page::of(&saved.snapshot))
            .collect::<Result<Vec<_>, _>>()?;
        super::super::floor::keep_fair_shares(&mut self.snapshots, &mut pages, budget);
        Ok(())
    }

    /// What each bound needs with every page empty. The stopped-pane record
    /// is measured beside evidence already retained for this source, as
    /// recovery saves it; saving shortens pages around it, so it limits the
    /// identity evidence here, never the room left for pages.
    pub(super) fn identity_bounds(
        &self,
        source: &HostSessionProof,
        reviewed: &DaemonImpact,
        windows: &[String],
    ) -> Result<[Bound; 4], String> {
        let mut minimal = self.clone();
        minimal
            .snapshots
            .iter_mut()
            .for_each(super::super::floor::empty_page);
        let receipt = Authority::provisional(source, reviewed, windows, &minimal);
        let mut record = minimal.record(source);
        let captured_floor_size = encoded_size(&record, usize::MAX)?;
        record.confirm_captured_identities()?;
        Ok([
            Bound::pages(encoded_size(&minimal, usize::MAX)?, SNAPSHOT_LIMIT),
            Bound::pages(captured_floor_size, SNAPSHOT_LIMIT),
            Bound::pages(preparation_size(&receipt)?, PREPARATION_LIMIT),
            Bound {
                needed: record.retained_identity_size(&[])?,
                limit: super::super::floor::LIMIT as usize,
                carries_pages: false,
            },
        ])
    }

    /// When identity evidence alone exceeds a bound, say how many chats to
    /// close. Chats dominate that evidence, so estimate each one's share
    /// from the same bound measured without any chat. Several bounds can
    /// fail at once, each with its own share per chat: the advice follows
    /// the one that needs the most chats closed, so following it is enough.
    pub(super) fn refusal(
        &self,
        bounds: &[Bound; 4],
        source: &HostSessionProof,
        reviewed: &DaemonImpact,
        windows: &[String],
    ) -> Result<Option<String>, String> {
        if bounds.iter().all(Bound::fits) {
            return Ok(None);
        }
        let mut without = self.clone();
        without.chats.clear();
        without.snapshots.clear();
        without.aliases.clear();
        without.presentations.clear();
        let mut reviewed = reviewed.clone();
        reviewed
            .sessions
            .retain(|session| session.kind != SessionKind::NativeChat);
        let bases = without.identity_bounds(source, &reviewed, windows)?;
        let chats = self.chats.len();
        // Closing chats cannot resolve a bound (None) ranks above any count.
        let (bound, close) = bounds
            .iter()
            .zip(&bases)
            .filter(|(bound, _)| !bound.fits())
            .map(|(bound, base)| (bound, bound.chats_to_close(chats, base.needed)))
            .max_by_key(|(_, close)| close.map_or(usize::MAX, |close| close))
            .expect("a bound that does not fit");
        Ok(Some(bound.refusal(chats, close)))
    }

    pub(super) fn record(&self, source: &HostSessionProof) -> super::super::floor::Record {
        let mut record = super::super::floor::Record::new(
            source.clone(),
            self.chats.clone(),
            self.terminal_ids().into_iter().collect(),
        );
        record.snapshots = self.snapshots.clone();
        record.aliases = self.aliases.clone();
        record.presentations = self.presentations.clone();
        record
    }

    /// Qualify the original evidence before deriving pages for the stopped
    /// ledger, which can shorten transcript entries around the added pages.
    pub(super) fn historical_recovery_census(
        &self,
        source: &HostSessionProof,
    ) -> Result<(Cow<'_, Self>, Vec<TerminalId>), String> {
        self.validate_captured_evidence(source)?;
        let mut census = Cow::Borrowed(self);
        let mut fallbacks = Vec::new();
        for chat in self
            .chats
            .iter()
            .filter(|chat| !self.snapshots.iter().any(|saved| &saved.source == *chat))
        {
            fallbacks.push(chat.id);
            census.to_mut().snapshots.push(super::super::floor::StoppedSnapshot {
                source: chat.clone(),
                snapshot: crate::chat::Snapshot::default(),
                limitation: Some(format!(
                    "Paused after an incomplete update. No transcript page was captured for this update. No provider was started. {}",
                    super::super::floor::paused_continuation(chat)
                )),
            });
        }
        census.validate_page_coverage()?;
        Ok((census, fallbacks))
    }

    pub(super) fn validate_capture(&self, source: &HostSessionProof) -> Result<(), String> {
        self.validate_evidence(source)?;
        self.validate_floor_identity(source, &[])
    }

    /// Recovery later saves this capture's pages beside the stopped-pane
    /// evidence already retained for its source, shortening pages to fit.
    /// Its identity evidence must fit there unshortened.
    pub(super) fn validate_floor_identity(
        &self,
        source: &HostSessionProof,
        fallback_pages: &[TerminalId],
    ) -> Result<(), String> {
        if self.retained_floor_identity(source, fallback_pages)?
            > super::super::floor::LIMIT as usize
        {
            return Err("Stopped update pane identities exceed their durable limit; the source was not prepared".into());
        }
        Ok(())
    }

    pub(super) fn retained_floor_identity(
        &self,
        source: &HostSessionProof,
        fallback_pages: &[TerminalId],
    ) -> Result<usize, String> {
        let mut record = self.record(source);
        record.confirm_captured_identities()?;
        record.retained_identity_size(fallback_pages)
    }

    pub(super) fn validate_evidence(&self, source: &HostSessionProof) -> Result<(), String> {
        self.validate_page_coverage()?;
        self.validate_captured_evidence(source)
    }

    pub(super) fn validate_page_coverage(&self) -> Result<(), String> {
        if self.snapshots.len() != self.chats.len()
            || self.chats.iter().any(|chat| {
                self.snapshots
                    .iter()
                    .filter(|saved| saved.source == *chat)
                    .count()
                    != 1
            })
        {
            return Err(
                "Recovery preparation requires one exact captured page per source conversation"
                    .into(),
            );
        }
        Ok(())
    }

    pub(super) fn validate_captured_evidence(
        &self,
        source: &HostSessionProof,
    ) -> Result<(), String> {
        let terminals: BTreeSet<_> = self.terminals.iter().map(|item| item.id).collect();
        let chats: BTreeSet<_> = self.chats.iter().map(|item| item.id).collect();
        if !source.is_complete()
            || terminals.len() != self.terminals.len()
            || chats.len() != self.chats.len()
            || self.terminals.iter().any(|item| {
                item.continuity
                    .live_proof()
                    .as_ref()
                    .is_some_and(|proof| proof != source)
            })
            || self.chats.iter().any(|item| {
                item.proof.as_ref() != Some(source)
                    || item.terminal.as_ref().is_some_and(|terminal| {
                        terminal.id != item.id
                            || terminal
                                .continuity
                                .live_proof()
                                .as_ref()
                                .is_some_and(|proof| proof != source)
                            || self.terminals.iter().any(|known| {
                                known.id == terminal.id
                                    && !same_captured_terminal(known, terminal, source)
                            })
                    })
            })
            || self.terminals.iter().any(|item| {
                chats.contains(&item.id)
                    && !self.chats.iter().any(|chat| {
                        chat.terminal
                            .as_ref()
                            .is_some_and(|paired| same_captured_terminal(paired, item, source))
                    })
            })
        {
            return Err(
                "Recovery capture has duplicate, ambiguous, or different source owners".into(),
            );
        }
        self.validate_presentations()?;
        let mut working = BTreeSet::new();
        if self
            .in_flight
            .iter()
            .any(|work| work.is_empty() || !chats.contains(&work.id) || !working.insert(work.id))
        {
            return Err("Recovery capture records work for a conversation it does not hold".into());
        }
        encoded_size(self, SNAPSHOT_LIMIT)?;
        encoded_size(&self.record(source), SNAPSHOT_LIMIT)?;
        Ok(())
    }

    pub(super) fn validate_presentations(&self) -> Result<(), String> {
        if self.aliases.iter().any(|alias| {
            !self
                .chats
                .iter()
                .any(|source| super::super::floor::same_allocation(source, alias))
        }) {
            return Err("Recovery pane alias changed its captured allocation".into());
        }
        let mut owners = BTreeSet::new();
        for presentation in &self.presentations {
            if !self.chats.contains(&presentation.session)
                || presentation.restored
                || presentation.pane.id.as_uuid() != presentation.agent.as_uuid()
                || !owners.insert(presentation.agent)
            {
                return Err("Recovery presentation changed its captured owner".into());
            }
            presentation.pane.validate()?;
            let matches = match &presentation.pane.kind {
                crate::model::CardKind::Chat(saved) => {
                    super::super::floor::same_allocation(&presentation.session, saved)
                }
                crate::model::CardKind::Terminal(saved) => {
                    presentation.session.terminal.as_deref() == Some(saved)
                }
                _ => false,
            };
            if !matches {
                return Err("Recovery presentation changed its captured pane source".into());
            }
        }
        Ok(())
    }
}
