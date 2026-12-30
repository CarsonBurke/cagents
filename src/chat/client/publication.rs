//! Snapshot publication, source clocks, upgrade recovery state, and publication policy.

use super::*;

/// A daemon timestamp paired with local receipt time. It survives delayed UI
/// hydration and advances while the provider is quiet without relying on the
/// display machine's wall clock.
#[derive(Clone, Copy, Debug)]
pub struct SourceClock {
    pub(super) sampled_at: u64,
    pub(super) received_at: Instant,
}

impl SourceClock {
    pub(super) fn from_sample(sampled_at: Option<u64>, received_at: Instant) -> Option<Self> {
        sampled_at.map(|sampled_at| Self {
            sampled_at,
            received_at,
        })
    }

    pub(super) fn observe(clock: &mut Option<Self>, sampled_at: Option<u64>, received_at: Instant) {
        if let Some(mut next) = Self::from_sample(sampled_at, received_at) {
            // Network jitter and wall-clock adjustments must not make a live
            // duration count backwards on the next publication.
            if let Some(previous) = clock {
                next.sampled_at = next.sampled_at.max(previous.at(received_at));
            }
            *clock = Some(next);
        }
    }

    pub fn now(self) -> u64 {
        self.at(Instant::now())
    }

    pub fn at(self, now: Instant) -> u64 {
        self.sampled_at.saturating_add(
            u64::try_from(now.saturating_duration_since(self.received_at).as_millis())
                .unwrap_or(u64::MAX),
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(sampled_at: u64, received_at: Instant) -> Self {
        Self {
            sampled_at,
            received_at,
        }
    }
}

/// An exact recovery authenticated on one daemon stream and confirmed by its
/// grant-bound attachment. This is deliberately neither serializable nor
/// constructible from descriptors outside the handshake.
#[derive(Clone, Debug)]
pub struct UpgradeRecovery {
    pub(super) sessions: (Session, Session),
    pub(super) kind: UpgradeRecoveryKind,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum UpgradeRecoveryKind {
    Exact,
    FirstIdentity,
    BoundRetainedReset,
    StoppedHistory,
}

impl UpgradeRecovery {
    /// Shape alone authorizes only an exact lineage query, never activation or
    /// persistence. Only the authenticated handshake can produce a witness.
    pub fn is_candidate(source: &Session, replacement: &Session) -> bool {
        Self::candidate(source, replacement).is_some()
    }

    pub(super) fn candidate(
        source: &Session,
        replacement: &Session,
    ) -> Option<UpgradeRecoveryKind> {
        if crate::chat::is_upgrade_recovery(source, replacement) {
            return Some(UpgradeRecoveryKind::Exact);
        }
        if crate::chat::is_upgrade_identity_learning(source, replacement) {
            return Some(UpgradeRecoveryKind::FirstIdentity);
        }
        // A shared view can echo the live descriptor before the provider
        // names its conversation. A stopped history projection changes the
        // host proof or switches a retained session to reconnect-only.
        if (source.native_continuity.retains_provider() || source.launch.session_id.is_none())
            && (source.proof != replacement.proof
                || source.native_continuity != replacement.native_continuity)
            && source.has_valid_native_continuity()
            && replacement.is_saved_history_projection_of(source)
        {
            return Some(UpgradeRecoveryKind::StoppedHistory);
        }
        if !source.native_continuity.is_supported_retained_actor()
            || !source.has_valid_native_continuity()
            || source.launch.session_id.is_none()
            || replacement.launch.session_id.is_none()
            || source.launch.session_id == replacement.launch.session_id
        {
            return None;
        }
        // Shape validation alone grants no authority. The HOST must resolve
        // the exact issued alias and bind this stream's attachment to that
        // helper, including its actor identity and attachment epoch.
        let mut normalized = source.clone();
        normalized.launch.session_id = replacement.launch.session_id.clone();
        crate::chat::is_upgrade_recovery(&normalized, replacement)
            .then_some(UpgradeRecoveryKind::BoundRetainedReset)
    }

    pub(super) fn confirmed(
        source: Session,
        replacement: Session,
        attached: &Session,
        snapshot: &Snapshot,
    ) -> Result<Self, StartFailure> {
        if attached != &replacement || snapshot.session_id != replacement.launch.session_id {
            return Err(
                "The attached conversation did not confirm the daemon's exact upgrade replacement"
                    .into(),
            );
        }
        let kind = Self::candidate(&source, &replacement)
            .ok_or("The authenticated upgrade changed the saved conversation configuration")?;
        if matches!(kind, UpgradeRecoveryKind::StoppedHistory)
            && (!snapshot.exited || snapshot.read_only_reason.is_none())
        {
            return Err("The daemon did not confirm a stopped, read-only conversation".into());
        }
        Ok(Self {
            sessions: (source, replacement),
            kind,
        })
    }

    pub fn source(&self) -> &Session {
        &self.sessions.0
    }
    pub fn replacement(&self) -> &Session {
        &self.sessions.1
    }

    pub fn validate(&self) -> bool {
        matches!(
            (
                self.kind,
                Self::candidate(self.source(), self.replacement())
            ),
            (UpgradeRecoveryKind::Exact, Some(UpgradeRecoveryKind::Exact))
                | (
                    UpgradeRecoveryKind::FirstIdentity,
                    Some(UpgradeRecoveryKind::FirstIdentity)
                )
                | (
                    UpgradeRecoveryKind::BoundRetainedReset,
                    Some(UpgradeRecoveryKind::BoundRetainedReset)
                )
                | (
                    UpgradeRecoveryKind::StoppedHistory,
                    Some(UpgradeRecoveryKind::StoppedHistory)
                )
        )
    }
}

/// One immutable, coherent presentation. Append evidence owns only bounded
/// Weak item edges; neither hidden state nor lineage keeps transcript bodies.
pub(super) struct Publication {
    pub(super) owned: Option<Box<RetiredPublication>>,
    pub(super) retirement: Arc<ClientRetirement>,
    // One exact connection reader, registered inside its owned thread. This
    // preserves producer-side destruction backpressure without labeling callers
    // or trusting the thread which happened to construct the attach snapshot.
    pub(super) source_thread: Arc<std::sync::OnceLock<std::thread::ThreadId>>,
}

pub(super) struct PublicationPayload {
    pub(super) snapshot: Arc<Snapshot>,
    pub(super) clock: Option<SourceClock>,
    pub(super) resident: bool,
    // Also counted before installation, for whoever keeps hidden bodies
    // within a budget.
    pub(super) body_bytes: usize,
    pub(super) lineage: append::Lineage,
    // Ready before installation: hide performs no body/metadata derivation.
    // Metadata nodes have no pair and own no body or append authority.
    pub(super) hidden: Option<Arc<Publication>>,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) retirement_complete: Mutex<Option<std::sync::mpsc::Sender<std::thread::ThreadId>>>,
}

impl std::ops::Deref for Publication {
    type Target = PublicationPayload;

    fn deref(&self) -> &Self::Target {
        &self
            .owned
            .as_ref()
            .expect("held until Publication::drop")
            .payload
    }
}

impl Drop for Publication {
    fn drop(&mut self) {
        if let Some(retired) = self.owned.take() {
            // ArcSwap guards can become last owners on a presentation reader.
            // Retire on EVERY final Publication path, not only hide/swap paths.
            if self
                .source_thread
                .get()
                .is_some_and(|id| *id == thread::current().id())
            {
                // Ordinary producer swaps keep their existing disposal cost;
                // only a different final owner hands this work to the reaper.
                retired.finish();
            } else {
                self.retirement.enqueue(RetirementJob::Publication(retired));
            }
        }
    }
}

pub(super) struct RetiredPublication {
    pub(super) payload: PublicationPayload,
    pub(super) next: Option<RetirementJob>,
}

impl RetiredPublication {
    pub(super) fn finish(self: Box<Self>) {
        debug_assert!(self.next.is_none());
        #[cfg(any(test, feature = "test-support"))]
        let complete = self
            .payload
            .retirement_complete
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        // Snapshot/control vectors, weak lineage and ready metadata ownership
        // all belong to this same node, regardless of the last Arc's thread.
        drop(self);
        #[cfg(any(test, feature = "test-support"))]
        if let Some(complete) = complete {
            let _ = complete.send(thread::current().id());
        }
    }
}

impl Publication {
    pub(super) fn owned(
        snapshot: Snapshot,
        clock: Option<SourceClock>,
        resident: bool,
        lineage: append::Lineage,
        hidden: Option<Arc<Publication>>,
        source_thread: Arc<std::sync::OnceLock<std::thread::ThreadId>>,
    ) -> Arc<Self> {
        // The connection starts this owner before any handshake/body admission.
        // Direct test constructors use the same fallible process initialization.
        let retirement = ClientRetirement::shared()
            .expect("client retirement must prestart before body admission");
        let body_bytes = if resident {
            snapshot.transcript_bytes()
        } else {
            0
        };
        Arc::new(Self {
            owned: Some(Box::new(RetiredPublication {
                payload: PublicationPayload {
                    snapshot: Arc::new(snapshot),
                    clock,
                    resident,
                    body_bytes,
                    lineage,
                    hidden,
                    #[cfg(any(test, feature = "test-support"))]
                    retirement_complete: Mutex::new(None),
                },
                next: None,
            })),
            retirement,
            source_thread,
        })
    }

    pub(super) fn initial(snapshot: Snapshot) -> Arc<Self> {
        let clock = SourceClock::from_sample(snapshot.sampled_at, Instant::now());
        Self::resident(
            snapshot,
            clock,
            append::Lineage::default(),
            Arc::new(std::sync::OnceLock::new()),
        )
    }

    pub(super) fn resident(
        snapshot: Snapshot,
        clock: Option<SourceClock>,
        lineage: append::Lineage,
        source_thread: Arc<std::sync::OnceLock<std::thread::ThreadId>>,
    ) -> Arc<Self> {
        let mut metadata = snapshot.clone();
        metadata.evict_transcript();
        let hidden = Self::owned(
            metadata,
            clock,
            false,
            append::Lineage::default(),
            None,
            source_thread.clone(),
        );
        Self::owned(snapshot, clock, true, lineage, Some(hidden), source_thread)
    }

    pub(super) fn next(
        base: &Self,
        mut snapshot: Snapshot,
        resident: bool,
        lineage: append::Lineage,
    ) -> Arc<Self> {
        snapshot.active_model = base.snapshot.active_model.clone();
        snapshot.active_model_revision = base.snapshot.active_model_revision;
        let mut clock = base.clock;
        SourceClock::observe(&mut clock, snapshot.sampled_at, Instant::now());
        if resident {
            Self::resident(snapshot, clock, lineage, base.source_thread.clone())
        } else {
            Self::owned(
                snapshot,
                clock,
                false,
                append::Lineage::default(),
                None,
                base.source_thread.clone(),
            )
        }
    }
}

// Local readability ownership, independent of daemon/provider ownership and
// ordinary offscreen interest. A frozen UI projection replaces the client's
// final-body fallback only for this exact connection.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum BodyOwner {
    #[default]
    Client,
    FrozenProjection,
}

#[derive(Default)]
pub(super) struct PublicationPolicy {
    pub(super) revision: u64,
    pub(super) body_owner: BodyOwner,
}

pub(super) struct Publications {
    pub(super) current: ArcSwap<Publication>,
    // Only writers use this gate. All body derivation and destruction happens
    // outside it; UI presentation readers never acquire a producer lock.
    pub(super) commit: Mutex<PublicationPolicy>,
}

impl Publications {
    pub(super) fn new(snapshot: Snapshot) -> Self {
        Self {
            current: ArcSwap::from(Publication::initial(snapshot)),
            commit: Mutex::new(PublicationPolicy::default()),
        }
    }

    pub(super) fn bind_source_thread(&self) {
        self.current
            .load()
            .source_thread
            .set(thread::current().id())
            .expect("one owned reader per publication lineage");
    }

    /// Pair the installed identity with body-policy revision before deriving
    /// any proposal. Metadata can be the base of a full response, so identity
    /// alone cannot fence a hide/show cycle while that response is built.
    pub(super) fn capture(&self) -> (Arc<Publication>, u64) {
        let revision = self.commit.lock().unwrap_or_else(|p| p.into_inner());
        (self.current.load_full(), revision.revision)
    }

    pub(super) fn replace(
        &self,
        mut snapshot: Snapshot,
        body: &AtomicBool,
        sample_clock: bool,
        final_body: bool,
    ) -> Option<bool> {
        let (base, revision) = self.capture();
        snapshot.active_model = base.snapshot.active_model.clone();
        snapshot.active_model_revision = base.snapshot.active_model_revision;
        let mut clock = base.clock;
        if sample_clock {
            SourceClock::observe(&mut clock, snapshot.sampled_at, Instant::now());
        }
        // A full snapshot over a body this client kept shares every item that
        // did not change, so the interface keeps what it prepared from them.
        let mut lineage = append::Lineage::default();
        if base.resident {
            lineage = base.lineage.clone();
            lineage.adopt(&base.snapshot, &mut snapshot);
        }
        let full = Publication::resident(snapshot, clock, lineage, base.source_thread.clone());
        let metadata = full
            .hidden
            .as_ref()
            .expect("resident publication has ready metadata")
            .clone();
        #[cfg(test)]
        tests::pause_before_replacement(self as *const Self as usize);
        self.publish(&base, revision, body, Some(full), metadata, final_body)
    }

    pub(super) fn active_model(
        &self,
        revision: u64,
        model: Option<crate::chat::ActiveModel>,
        body: &AtomicBool,
    ) -> bool {
        loop {
            let (base, policy_revision) = self.capture();
            if revision <= base.snapshot.active_model_revision {
                return false;
            }
            let mut snapshot = (*base.snapshot).clone();
            snapshot.active_model = model.clone();
            snapshot.active_model_revision = revision;
            let next = if base.resident {
                Publication::resident(
                    snapshot,
                    base.clock,
                    base.lineage.clone(),
                    base.source_thread.clone(),
                )
            } else {
                Publication::owned(
                    snapshot,
                    base.clock,
                    false,
                    append::Lineage::default(),
                    None,
                    base.source_thread.clone(),
                )
            };
            let metadata = next.hidden.as_ref().unwrap_or(&next).clone();
            let full = base.resident.then_some(next);
            if self
                .publish(&base, policy_revision, body, full, metadata, false)
                .is_some()
            {
                return true;
            }
        }
    }

    /// The connection reader is the only source writer; visibility is a second
    /// writer. A hide (even followed by show) invalidates any derived body.
    /// Visibility preserves generation/clock, so a validated metadata fallback
    /// can still advance controls. A different source base requires resync.
    pub(super) fn publish(
        &self,
        base: &Arc<Publication>,
        revision: u64,
        body: &AtomicBool,
        mut full: Option<Arc<Publication>>,
        metadata: Arc<Publication>,
        final_body: bool,
    ) -> Option<bool> {
        let (old, current, result) = {
            let current_revision = self.commit.lock().unwrap_or_else(|p| p.into_inner());
            let current = self.current.load_full();
            if !final_body && current.snapshot.generation != base.snapshot.generation {
                (None, current, None)
            } else {
                // A final body is the cold kept-card fallback after ordinary
                // hiding. Only an explicit handoff to an already readable
                // frozen projection relinquishes that fallback. Final control
                // and identity metadata remains authoritative in either mode.
                let resident = full.is_some()
                    && current_revision.body_owner == BodyOwner::Client
                    && (final_body
                        || (current_revision.revision == revision
                            && Arc::ptr_eq(base, &current)
                            && body.load(Ordering::Acquire)));
                let next = if resident {
                    full.take().unwrap()
                } else {
                    metadata
                };
                let old = self.current.swap(next);
                (Some(old), current, Some(resident))
            }
        };
        // ArcSwap can retire the last owner of a large old transcript. Do not
        // let that destruction, or an unused proposal's, run under the gate.
        drop(old);
        drop(current);
        result
    }
}
