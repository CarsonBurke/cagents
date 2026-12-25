//! Wire payload structs, envelopes, and terminal descriptors shared across daemon IPC.

use super::*;

/// Read-only invalidations for the SSH bridge and the desktop's phone control. They do not confer window
/// presence, assign notification destinations or make a surface visible.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub enum MobileWatch {
    Sessions,
    Notifications,
    Conversation(TerminalId),
    BridgePresence,
}

/// The two SSH addresses used to describe a connected phone's route.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileBridgeEndpoints {
    pub from: std::net::IpAddr,
    pub to: std::net::IpAddr,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneChatStart {
    pub registry: uuid::Uuid,
    pub card: crate::model::CardId,
    pub source: crate::chat::Session,
    /// A deliberately local pane need not wait for a shared descriptor. An
    /// existing canonical pane still takes precedence over this client hint.
    pub allow_local: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneResumeOrigin {
    pub registry: uuid::Uuid,
    pub card: CardId,
    pub source: crate::chat::Session,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeCursor {
    pub terminal_id: TerminalId,
    /// Last applied presentation revision, or [`SUPPRESS_GRID_REPLAY`] to
    /// omit grid replay while retaining finite presentation continuity.
    pub generation: u64,
    pub event_sequence: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSpawnOptions {
    pub columns: u16,
    pub rows: u16,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
    /// Ghostty history page budget in bytes. The legacy JSON name also meant bytes.
    #[serde(alias = "max_scrollback")]
    pub max_scrollback_bytes: usize,
    pub initially_visible: bool,
    pub theme: TerminalTheme,
    #[serde(
        default,
        skip_serializing_if = "super::before_terminal_minimum_contrast",
        deserialize_with = "super::terminal_minimum_contrast_wire"
    )]
    pub minimum_contrast: crate::terminal::TerminalMinimumContrast,
}

impl Default for TerminalSpawnOptions {
    fn default() -> Self {
        Self {
            columns: 80,
            rows: 24,
            cell_width_px: 9,
            cell_height_px: 18,
            max_scrollback_bytes: TerminalConfig::DEFAULT_SCROLLBACK_BYTES,
            initially_visible: true,
            theme: TerminalTheme::default(),
            minimum_contrast: crate::terminal::TerminalMinimumContrast::default(),
        }
    }
}

impl From<TerminalConfig> for TerminalSpawnOptions {
    fn from(value: TerminalConfig) -> Self {
        Self {
            columns: value.columns,
            rows: value.rows,
            cell_width_px: value.cell_width_px,
            cell_height_px: value.cell_height_px,
            max_scrollback_bytes: value.max_scrollback_bytes,
            initially_visible: value.initially_visible,
            theme: value.theme,
            minimum_contrast: value.minimum_contrast,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireTerminalSize {
    pub columns: u16,
    pub rows: u16,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
}

impl From<WireTerminalSize> for TerminalSize {
    fn from(value: WireTerminalSize) -> Self {
        Self {
            columns: value.columns,
            rows: value.rows,
            cell_width_px: value.cell_width_px,
            cell_height_px: value.cell_height_px,
        }
    }
}

impl From<TerminalSize> for WireTerminalSize {
    fn from(value: TerminalSize) -> Self {
        Self {
            columns: value.columns,
            rows: value.rows,
            cell_width_px: value.cell_width_px,
            cell_height_px: value.cell_height_px,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalVisibility {
    Visible,
    Hidden,
    Hibernated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalScroll {
    Lines(i64),
    Top,
    Bottom,
    Row(u64),
    /// By this many shell prompts, back when negative. Without a prompt that
    /// way, back stays and on goes to the bottom.
    Prompts(i64),
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ServerEnvelope {
    pub version: u16,
    pub request_id: Option<u64>,
    pub proof: HostSessionProof,
    pub message: ServerMessage,
}

/// Encoded as its [`ServerEnvelopeRef`] is, so an envelope in an older
/// client's version encodes its message as that client decodes it.
impl Serialize for ServerEnvelope {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ServerEnvelopeRef {
            version: self.version,
            request_id: self.request_id,
            proof: &self.proof,
            message: &self.message,
        }
        .serialize(serializer)
    }
}

/// A host reply whose transcript may already be encoded by a retained helper.
#[cfg(feature = "host")]
// Never stored: delivery unpacks each reply at once, so boxing would only add an allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum PreparedResponse {
    Decoded(ServerResponse),
    EncodedChat { chat_id: TerminalId, bytes: Vec<u8> },
}
#[cfg(feature = "host")]
impl From<ServerResponse> for PreparedResponse {
    fn from(response: ServerResponse) -> Self {
        Self::Decoded(response)
    }
}
#[cfg(feature = "host")]
impl PreparedResponse {
    pub fn decode(self) -> Result<ServerResponse, String> {
        match self {
            Self::Decoded(response) => Ok(response),
            Self::EncodedChat { bytes, .. } => {
                postcard::from_bytes(&bytes).map_err(|e| e.to_string())
            }
        }
    }
}

/// A borrowed, serialize-only view of [`ServerEnvelope`].
///
/// The daemon fans one broadcast out to every subscriber of a terminal, and the
/// session proof is three `String`s. Cloning the owned envelope per subscriber
/// made a redraw edge allocate proportionally to the subscriber count, so the
/// per-client queue keeps the proof behind an `Arc` and the writer serializes
/// through this view instead.
///
/// The field order, names and types are exactly [`ServerEnvelope`]'s, so the
/// postcard encoding is byte-identical; `borrowed_envelope_encodes_identically`
/// pins that. An envelope in an older client's version encodes its message as
/// that client decodes it.
#[derive(Debug)]
pub struct ServerEnvelopeRef<'envelope> {
    pub version: u16,
    pub request_id: Option<u64>,
    pub proof: &'envelope HostSessionProof,
    pub message: &'envelope ServerMessage,
}

impl Serialize for ServerEnvelopeRef<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        peer_encoding::encoding_for(self.version, || {
            let mut envelope = serializer.serialize_struct("ServerEnvelopeRef", 4)?;
            envelope.serialize_field("version", &self.version)?;
            envelope.serialize_field("request_id", &self.request_id)?;
            envelope.serialize_field("proof", self.proof)?;
            envelope.serialize_field("message", self.message)?;
            envelope.end()
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct TerminalDescriptor {
    /// The process survived an unplanned daemon loss, but its old screen did not.
    #[serde(default)]
    pub screen_lost_after_crash: bool,
    pub session: TerminalSession,
    pub generation: u64,
    pub event_sequence: u64,
    /// The first semantic-event sequence still available for reconnect replay.
    /// A cursor below this value must treat the descriptor/snapshot as the
    /// source of truth rather than assuming that every transient event exists.
    pub oldest_event_sequence: u64,
    pub attached: bool,
    pub transcript: Option<TranscriptMetadata>,
    pub activity: Option<TerminalOutputActivity>,
    #[serde(serialize_with = "crate::agent::absent_where_unknown")]
    pub agent_activity: Option<crate::agent::Activity>,
    /// Historical evidence from an older peer, local recovery, or a scoped
    /// proof read. Routine inventory from a matched daemon leaves it empty.
    #[serde(default)]
    pub upgrade_sources: Vec<TerminalSession>,
    #[serde(default)]
    pub upgrade_relaunches: Vec<UpgradeRelaunch>,
    /// Last observed native terminal title; absent before any title event.
    /// This display metadata never authorizes process/session recovery.
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "before_terminal_lineage")]
    pub lineage: Option<TerminalLineage>,
}

fn before_terminal_lineage(_: &Option<TerminalLineage>) -> bool {
    encoding_before(TERMINAL_LINEAGE_PROTOCOL)
}

impl Serialize for TerminalDescriptor {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for TerminalDescriptor {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if decoding_before(TERMINAL_LINEAGE_PROTOCOL) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 1));
        }
        Self::deserialize(deserializer)
    }
}

/// Changes whenever the host publishes a different lineage for this allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalLineage {
    pub token: uuid::Uuid,
    pub relaunched: bool,
    /// Binds durable recovery witnesses to the exact history this token names.
    pub digest: [u8; 32],
}

impl TerminalLineage {
    pub fn from_history(
        token: uuid::Uuid,
        sources: &[TerminalSession],
        relaunches: &[UpgradeRelaunch],
    ) -> Result<Self, postcard::Error> {
        use sha2::{Digest, Sha256};
        let digest = encoding_for(TERMINAL_LINEAGE_PROTOCOL, || {
            postcard::to_io(
                &(sources, relaunches),
                crate::digest::DigestWriter(Sha256::new()),
            )
        })?
        .0
        .finalize();
        Ok(Self {
            token,
            relaunched: !relaunches.is_empty(),
            digest: digest.into(),
        })
    }
}

/// The closest matching issued source and its accepted current launch, if any.
/// The authenticated request identifies one source and one current allocation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TerminalLineageEvidence {
    pub source: Option<TerminalSession>,
    pub relaunch: Option<UpgradeRelaunch>,
}

impl TerminalLineageEvidence {
    /// These checks grow weaker from exact evidence to saved-pane recovery,
    /// which relies on launch identity and complete prior ownership.
    pub fn source_match(query: &TerminalSession, issued: &TerminalSession) -> Option<u8> {
        let proof = query.continuity.live_proof()?;
        if query.id != issued.id
            || !issued.continuity.can_resume_live(&proof)
            || query.launch != issued.launch
        {
            return None;
        }
        if query == issued {
            return Some(4);
        }
        if query.owned_codex_listener != issued.owned_codex_listener
            || query.recovery_origin != issued.recovery_origin
            || query.predecessor != issued.predecessor
        {
            return Some(0);
        }
        if query.transcript_path != issued.transcript_path {
            return Some(1);
        }
        if query.resume_hint != issued.resume_hint {
            return Some(2);
        }
        Some(3)
    }

    pub fn apply(self, inventory: &mut TerminalDescriptor, source: &TerminalSession) -> bool {
        if self
            .source
            .as_ref()
            .is_some_and(|issued| Self::source_match(source, issued).is_none())
            || self.relaunch.as_ref().is_some_and(|accepted| {
                Self::source_match(source, &accepted.source).is_none()
                    || accepted.recipe != inventory.session.launch
            })
        {
            return false;
        }
        if let Some(issued) = self.source
            && !inventory.upgrade_sources.contains(&issued)
        {
            inventory.upgrade_sources.push(issued);
        }
        if let Some(accepted) = self.relaunch
            && !inventory.upgrade_relaunches.contains(&accepted)
        {
            inventory.upgrade_relaunches.push(accepted);
        }
        true
    }
}

/// Explicitly accepted resume-picker or fresh agent launches, bound to the
/// exact former daemon source.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UpgradeRelaunch {
    pub source: TerminalSession,
    pub recipe: LaunchRecipe,
}

impl TerminalDescriptor {
    /// A current row by itself carries no historical source authority.
    pub fn read_lineage<E>(
        inventory: &mut [Self],
        sources: impl IntoIterator<Item = impl std::borrow::Borrow<TerminalSession>>,
        mut request: impl FnMut(ClientRequest) -> Result<ServerResponse, E>,
        invalid: impl Fn() -> E,
    ) -> Result<(), E> {
        let mut rows: std::collections::BTreeMap<_, _> = inventory
            .iter_mut()
            .filter(|row| row.lineage.is_some())
            .map(|row| (row.session.id, row))
            .collect();
        for source in sources {
            let source = source.borrow();
            let Some(current) = rows.get_mut(&source.id) else {
                continue;
            };
            let response = request(ClientRequest::ReadTerminalLineage {
                lineage: current.lineage.expect("rows with lineage").token,
                source: Box::new(source.clone()),
            })?;
            let ServerResponse::TerminalLineage(evidence) = response else {
                return Err(invalid());
            };
            if !evidence.apply(current, source) {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub fn relaunchable(
        terminal_id: TerminalId,
        recipe: LaunchRecipe,
        transcript_path: Option<PathBuf>,
    ) -> Self {
        Self {
            session: TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: terminal_id,
                launch: recipe.clone(),
                transcript_path,
                resume_hint: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe,
                    last_exit: None,
                },
            },
            generation: 0,
            screen_lost_after_crash: false,
            event_sequence: 0,
            oldest_event_sequence: 1,
            attached: false,
            transcript: None,
            activity: None,
            agent_activity: None,
            upgrade_sources: Vec::new(),
            upgrade_relaunches: Vec::new(),
            lineage: None,
            title: None,
        }
    }
}

/// Whether a `ListedPage` continues a listing whose last terminal was `after`:
/// its identities ascend strictly from past `after`, and only the final page
/// may be empty. A listing that accepts only such pages ends and holds each
/// terminal once.
pub fn page_follows(
    after: Option<TerminalId>,
    page: &[TerminalDescriptor],
    complete: bool,
) -> bool {
    let mut previous = after;
    for terminal in page {
        if previous.is_some_and(|previous| terminal.session.id <= previous) {
            return false;
        }
        previous = Some(terminal.session.id);
    }
    complete || !page.is_empty()
}
