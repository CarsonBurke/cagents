use std::{
    io::{self, Read, Write},
    path::PathBuf,
    sync::Arc,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;

pub mod capabilities;
pub(crate) mod client_session;
pub mod named;

use crate::{
    instance,
    model::{
        CardId, HostSessionProof, LaunchRecipe, TerminalContinuity, TerminalId,
        TerminalOutputActivity, TerminalSession, TranscriptMetadata,
    },
    terminal::{
        CellSnapshot, CellStyle, CellText, CursorShape, CursorSnapshot, KeyInput, MouseInput,
        PasteOrigin, RenderSnapshot, Rgb, RowSnapshot, ScrollSnapshot, TerminalConfig,
        TerminalEvent, TerminalSize, TerminalTheme, Underline,
    },
};

/// Version 3 replaced the JSON payload codec with postcard and made terminal
/// snapshots row-delta capable.
///
/// Both are breaking changes with no negotiation path. Because the codec itself
/// changed, a frame from a version-2 peer cannot be decoded at all: it fails as
/// `FrameError::InvalidPayload`, not as a version mismatch. The `version` field
/// therefore only diagnoses skew between versions that share a codec, and every
/// reader must treat an undecodable frame as a possible version skew rather than
/// as a corrupt peer.
/// Version 4 adds daemon-owned output activity to descriptors and snapshots.
/// Version 5 adds exact agent recovery identity semantic events.
/// Version 6 adds parser themes, viewport scrolling, and proof-bound native chat.
/// Version 7 adds PTY-owner-checked terminal close decisions.
/// Version 8 adds durable upgrade preparation and restored source linkage.
/// Version 9 adds read-only conversation preview and explicit bound activation.
/// Version 10 adds intentional exits, transient native environments and host-owned CLI returns.
/// Version 11 adds semantic chat items: commands, file changes, web searches, and a
/// commentary/final phase on assistant text. `ItemContent` gained variants ahead of
/// `Tool` and `Image` and a third field on `Text`; postcard is not self-describing, so
/// neither the shifted variant indices nor the added field can be tolerated by a peer
/// that predates them - a `serde(default)` never fires because a missing trailing field
/// is indistinguishable from the next value in the frame.
/// Version 12 adds read-only conversation listing, a provider skill catalog and an
/// observation stamp on every item. The listing request and response sit beside their
/// preview neighbours rather than at the end of their enums, and both `Snapshot` and
/// `Item` gained a field, so a peer that predates this reads the wrong layout at the
/// same advertised version unless the version itself moves.
/// Terminal-inventory observation - `ClientRequest::WatchTerminals` and
/// `ServerMessage::TerminalCreated` - deliberately does not move the version.
/// Both are appended variants, so no existing variant index shifts, and the
/// broadcast only ever reaches a connection that subscribed with a request a
/// peer predating this change cannot issue. Such a peer therefore never has to
/// decode a variant index it does not know.
/// The shared workspace model - `ClientRequest::WatchWorkspaceModel`,
/// `ReadWorkspaceModel` and `EditWorkspaceModel`,
/// `ServerResponse::WorkspaceModel` and `ServerMessage::WorkspaceModelEdited` -
/// deliberately does not move the version either, for the same two reasons
/// terminal-inventory observation did not. Every one of them is appended at the
/// end of its enum, so no existing variant index shifts and no field is added
/// to a type a peer already decodes. And none of them ever reaches a peer that
/// predates them: the edge only goes to a connection that subscribed with a
/// request such a peer cannot issue, and the response only answers a request
/// such a peer cannot issue. A peer therefore never has to decode a variant
/// index it does not know, which is the only thing the version could warn it
/// about.
/// Version 14 distinguishes root process exit from final PTY completion and
/// publishes semantic conversation titles independently of terminal titles.
/// Version 15 adds terminal palettes and durable recovery-origin identity.
/// Version 16 carries the name of the signal that ended a terminal.
/// Version 17 adds `ClientRequest::Paste`, which the PTY owner encodes against
/// the child's own bracketed-paste mode and the paste's origin. It is
/// appended, but unlike the observation requests above a current client issues
/// it on every paste, so a daemon that predates it would be sent a variant
/// index it cannot decode.
/// Version 18 adds `ServerMessage::ChatAccountUsage`. It is appended, but it
/// reaches every chat subscriber unasked, so a client that predates it would
/// be sent a variant index it cannot decode.
/// Version 19 adds the reach of a provider's skills to its chat capabilities.
/// Version 20 says in a chat snapshot whether its provider takes commands.
/// Version 21 carries an explicit project kind in the shared workspace model.
/// Version 22 carries daemon-issued owned Codex listener evidence in chat and
/// terminal descriptors; postcard fields require a matched daemon and UI.
/// Version 23 carries explicit environment removals in launch recipes.
/// Version 24 adds provider-confirmed account recovery and removed-account errors.
/// Version 26 adds daemon-owned durable lifecycle attention and notification control.
/// Version 27 reports screen loss after authenticated crash adoption and adds
/// exact-recipe cleanup for retained completed terminals.
/// Version 28 adds durable agent commands, execution identity, and hosted consoles.
/// Version 29 carries native-provider crash-continuity capabilities.
/// Version 30 makes notification activation and lifecycle identity typed.
/// Version 31 adds explicit user automation management and durable run routing.
/// Version 32 binds update preparation to typed, daemon-owned session impact.
/// Version 33 carries an optional reasoning effort in agent and automation specs.
/// Version 34 answers a test notification request with its own outcome.
/// Version 35 carries row wrapping, OSC 8 links, bracketed-paste state, live cwd,
/// and terminal-owner scrollback search, clearing, and selection copying.
/// Version 38 adds a read-only directory of hosted sessions to agent operations.
/// Version 39 adds transcript items another agent delivered.
/// Version 40 carries provider history-loading state in native chat snapshots.
/// Snapshots require a matched set.
/// Version 41 lets an agent's owner read its requests, answer and interrupt it.
/// Version 42 adds native resume preparation, queue mutation and branching.
/// Version 43 keys delegated ownership to a session lineage and lists each
/// session's lineage.
/// Version 44 adds messages between sessions and reading the messages left
/// for the caller.
/// Version 45 lets a connection act for an agent session, which may then
/// change only the terminals it controls.
/// Version 47 carries native permission denials and scoped permission settings.
/// Version 48 adds device workspace operations.
/// Version 49 carries host-owned account homes and fences idle account handoffs.
/// Version 50 frames device account JSON values as strings for binary IPC.
/// Version 51 carries native chat start timestamps and publication clock samples.
/// Device workspace and account operations require a matched executable set.
/// Version 52 shares durable pane views across clients with revision-fenced edits.
/// Version 53 adds worktree view scopes and durable automatic-terminal reservations.
/// Version 55 carries the delivery and attachments of queued chat messages.
/// Version 56 shares manually arranged worktree and channel navigation.
/// Version 57 distinguishes published device saves with unconfirmed durability.
/// Version 58 acknowledges inbox messages after clients receive their bodies.
/// Version 59 preserves raw Unix selected-file bytes in shared repository panes.
/// Normal UTF-8 paths retain their framing; older readers reject raw paths.
/// Version 60 stops one subagent, says which subagents run in the background
/// and whether the provider's interrupt stops them, reports a stopped one,
/// and carries process-scoped turn generations for cancellation confirmation.
/// Version 61 carries owner-scoped agent names and directory channel membership.
/// Version 62 guards non-UI interrupts and binds stop/update consent to
/// the running background subagents it would terminate.
/// Version 63 carries the daemon-observed completion time of a native turn.
/// Version 64 carries immutable hosted automation proposals and user decisions.
/// Version 65 carries ephemeral provider prompt suggestions in native snapshots.
/// Version 66 adds daemon-fenced optional merged-worktree cleanup.
/// Version 67 carries original-writer transcript location identity receipts.
/// Version 68 adds lineage-scoped terminal mailbox attention.
/// Version 69 adds the reason a native chat is a read-only history viewer to
/// `Snapshot`. Postcard peers require the matched layout even though older
/// JSON snapshots can omit the defaulted field.
/// Version 70 carries native subagent model, waiting state and status detail
/// in sparse events and snapshots.
/// Version 72 carries native fast-mode capabilities/state, its setting command,
/// and separately labeled API-equivalent Codex cost estimates.
/// Version 76 exposes non-secret account usage through delegated execution.
/// Version 77 carries typed delegated-agent view placement and directory scope.
/// Version 78 verifies automatic channel-name refreshes against their shared-view owner.
/// Version 80 carries opt-in semantic notification context and preview privacy.
/// Version 95 combines conversation-title refreshes with notification context.
/// Version 96 preserves version 95 and appends native terminal title metadata
/// to TerminalDescriptor carriers (Connect/List/Spawn/Attach/TerminalCreated).
/// Positional postcard peers require the matched layout; serde(default)
/// preserves older JSON records, not older binary frames.
/// Version 97 preserves version 78 and appends only DeviceOperation::AccountDefault
/// with its Automatic/account-ID selection; all prior tags and layouts remain.
/// Version 98 combines notification context with account-default selection.
/// Version 99 preserves version 98 and adds the version 96 terminal-title
/// descriptor layout, requiring matched positional postcard peers.
/// Version 100 appends native chat capacity and guarded release controls.
/// Version 101 requires atomic adoption of recovered native identities into
/// managed panes and shared admission. The updater must replace older hosts
/// even though the read-only inventory DTO layout remains unchanged.
/// Version 102 preserves version 101 and adds immutable native text-copy
/// sidecars to Snapshot and a requester-specific paged reply. The three
/// executables require this matched positional postcard layout; JSON defaults
/// do not preserve binary compatibility.
/// Version 103 adds retained Claude actor continuity to native descriptors and
/// snapshots. Private actor protocol 2 has a separate authenticated namespace.
/// Version 104 preserves version 103 and appends the Work board request and
/// its response. The Work board subscription - `ClientRequest::WatchWork`,
/// `work::Response::Watching` and `ServerMessage::WorkBoard` - deliberately
/// does not move it, for the reasons terminal-inventory observation did not:
/// each is appended, and none reaches a peer that cannot issue the request.
/// Worktree removal - `work::Request::{RemovalPlan, Remove, Snapshots}` and
/// their responses - is appended under the same policy.
/// Version 105 adds immutable image-reference metadata to Attachment and
/// ItemContent::Image. These are positional postcard fields, so all three
/// executables must be replaced together; JSON omission alone is compatible.
/// Version 110 bounds channel-work projections with independent current/history
/// cursors and adds exact-target and metadata-only home reads for safe recovery.
/// Version 115 appends an explicit recoverable input notice. Older clients
/// cannot decode this unsolicited event, so all three executables must match.
/// Version 116 combines channel-work requests/responses with recoverable input
/// notices. Neither predecessor identifies this combined matched executable set.
/// Version 119 replaces a channel-work caller's incidental whole-view revision
/// with an explicit durable placement_epoch. Matched executables are required;
/// old saved actor requests are refused without rebasing their captured intent.
/// Known private account experiments use 117 and 118 and are not adopted here.
/// Version 122 appends no-run automation notification target identity and fixed
/// pause/block kinds while preserving channel-work placement and input notices.
/// The matched set includes the accepted attention predecessor; schema 19 adds
/// the current-actionable automation outbox without backfilling past audit rows.
/// Version 125 raises terminal history to an explicit byte budget (16 MiB by
/// default, up to 1 GiB). Published protocol-119 hosts reject values above
/// 1,000,000, so their unchanged positional field encoding is not sufficient
/// compatibility: replace the matched daemon before sending the new budgets.
/// Version 127 combines both contracts in the matched set. Version 126 is
/// reserved for the separate native Goal integration and is not adopted here.
/// Version 128 appends the startup-state inspection request and its response.
/// A reopened window sends it to the daemon an update just started, so a
/// same-numbered older daemon that would drop the undecodable frame must be
/// refused at connection instead. Version 128 was published by the install
/// candidate line (0.1.3+local.c68275e94) and is never reissued here. Its
/// daemons are neither peers nor update sources; only its CLI is served.
/// Version 129 is this release's matched set with the same extension.
/// Version 151 appends a conversation's inferred pull requests: the
/// `WatchConversationPullRequests` request, its `work::Response` and the
/// `ConversationPullRequests` push. 147-148 are taken by unmerged branches
/// and are not adopted here.
/// Version 155 appends two agent operations and their replies: the transcript
/// read and the channel member listing. Versions 152 to 154 are reserved for
/// parallel branches and are not adopted.
/// Version 156 appends the exact skipped-occurrence count and range to Firing.
/// An older client is refused the replies holding one.
/// Version 160 appends the `Sessions` and `Send` agent operations and their
/// replies, which report each session's usage limit and account, and extends
/// the gated `Member` with them. It also appends `ServerMessage::ChatLimit`,
/// which reaches every chat subscriber unasked. 157 to 159 are reserved for
/// parallel branches and are not adopted here.
/// Version 165 appends `ChatLostProcesses`, which lists and ends what a dead
/// Cagents helper left running for a conversation, and its reply. 161 to 164
/// are reserved for parallel branches and are not adopted here.
/// Version 166 adds a tool status for an agent waiting on its own background
/// work, which an older client is sent as running.
/// Version 172 appends the worktrees a conversation edited to
/// `ConversationPullRequests`. 167 to 171 are reserved for parallel branches
/// and are not adopted here.
/// Version 173 appends `ServerMessage::ChatAgentAddresses`, which says how a
/// provider addresses a chat's subagents. Snapshots keep their layout, which
/// the update sources share.
/// Version 174 appends the agent operations `Prompt` and `Deliver`, which say
/// whether an existing agent took a prompt or message as a run now or holds
/// it behind its current work, and their replies `Prompted` and `Handed`.
/// Version 175 adds scope revisions, closed pane identities and canonical
/// changed rows to `WorkspaceModelEdited`. Windows apply matching revisions or
/// read only the affected scope with `ReadWorkspaceView`; reconnect snapshots,
/// typed edit receipts and narrow metadata reads have appended requests/replies.
/// The changed watch snapshot and edge shape require matched windows; older
/// carried CLIs retain explicit whole-model reads/edits but cannot watch.
/// Version 176 separates cancelled and skipped Work check counts from failures
/// and passes. Board reads, pins and subscriptions require a matching client.
/// Version 177 appends `ToolStatus::Ended` for earlier delegated runs.
/// Version 178 appends `ServerMessage::AutomationProposalsChanged`, which tells
/// a window watching notifications that a project's pending automation
/// requests changed, so it reads them then rather than polling.
/// Version 179 appends retryable `StoreBusy` errors for mailbox contention.
/// Older clients cannot decode the new error code; replace the matched set.
/// Version 180 appends agent placement context and a narrow read of managed
/// agents' accepted task labels, preserving the carried CLI directory layout.
/// Version 181 appends `RetryPendingTerminalSave` to persist an already
/// running terminal without launching another worker.
/// Version 182 appends provider-confirmed active model status independently of
/// chat snapshots, whose inspector encoding stays frozen for update sources.
/// Version 183 fences shared Close on its original pane and terminal worker,
/// with attachment metadata, captured-source reads and source-checked cleanup.
/// Version 184 adds reset inventories and reported plan display names and
/// tiers to account readings, which older CLIs are sent without, and appends
/// the account-reset and after-sign-in probe device operations, with a
/// JSON-framed reset reply that older CLIs cannot request.
/// Version 185 retires channel work. Its request, response and workspace
/// edit keep their positions as payload-free variants; the daemon refuses the
/// request a carried older CLI can still send and never sends the others.
/// Replace the matched daemon/window set.
/// Version 186 appends `ChatStartInPane`, which admits a pane's first send by
/// its stable pane identity before the provider starts, so a second window's
/// fresh conversation cannot take a pane another window already started.
/// Version 187 lets a transcript query's `before` name its entry by the short
/// cursor `cagents transcript` prints, which a daemon before it cannot match.
/// Version 188 appends `ProtocolErrorCode::NotAdmitted`, which an automatic
/// account switch is refused with when nothing was changed yet. Older clients
/// cannot decode it; an admitted older CLI is sent `InvalidRequest` instead.
/// Version 189 appends `ModelEdit::CloseConfirmedProject`, which `project
/// close` sends with the channels it confirmed so the daemon refuses the close
/// if they changed. A daemon before it could not decode the edit.
/// Version 190 appends `ListPage` and its `ListedPage` reply, which return the
/// terminal inventory in pages that each fit a frame. `List` answers an older
/// CLI as before, or refuses when the whole inventory no longer fits one.
///
/// Version 191 appends `Provider::Antigravity` and `Provider::Muse`, which run
/// as terminals. An older client has no encoding for either: an optional value
/// naming one reaches it as absent, and any other message naming one is
/// refused or withheld.
///
/// Version 193 appends `Member::cache`, the daemon's estimate of when a
/// session's prompt cache expires. Every reply carrying a `Member` is already
/// refused to the candidate line's CLI, so no older client decodes it.
///
/// Version 194 appends `ListResidentTerminals` and its `ResidentTerminals`
/// reply, which name every terminal the daemon holds or is starting, and the
/// transcripts they write, so a window never prunes a transcript whose writer
/// may still append. An older client never sends it.
///
/// Version 195 adds `lines` to `FileChange` and `FileChangePatch`: whether a
/// patch's line numbers are positions in the file, or count from an excerpt
/// such as the text a Claude `Edit` replaces. An older client is sent both
/// without it; one read from an older update source is taken as an excerpt.
///
/// Version 196 appends `ChatDeliver`, a chat command sent under a key, so that
/// sending a message again after an unknown outcome waits on the first send
/// instead of delivering it twice. An older client cannot send it.
///
/// Version 197 appends `MovePane` and its `PaneMoved` reply, which move a
/// pane into an existing or new channel of its project, and let an agent
/// session move its own pane. An older client never sends it.
///
/// Version 198 appends device links: `DeviceTrust`, the peer challenge and
/// authentication through which a linked computer's session acts on this
/// daemon, and `SignDeviceChallenge`, with their replies.
///
/// Version 199 appends `Approval` and `Question` to `ActivityState`: what an
/// agent waiting on the user waits for, where its provider says. An older
/// client is sent `Waiting` for either.
///
/// Version 200 adds `checkout` to `ModelChannel` and `ModelEdit::CreateChannel`:
/// the linked worktree a channel works in. An older client is sent channels
/// without it, and its channel creation is read as one in the main checkout.
///
/// Version 201 appends `compact_limit` to `Usage`: where the provider
/// auto-compacts the conversation, which the context meter measures against.
/// An older client is sent usage without it; usage read from an older update
/// source has none, which leaves the whole window as the budget.
///
/// Version 202 adds `Launch::draft_model`, the model and effort chosen for an
/// unstarted draft, so every window showing the draft shows and starts it on
/// them. An older client is sent launches without it, and its requests are
/// read without it; one read from an older update source has none, and a
/// request to one is written without it.
///
/// Version 203 appends the provider CLI inventory query and reply.
///
/// Version 205 appends `Capabilities::send_queued_now`, `Snapshot::send_now`
/// and `Command::SendQueuedNow`, which hand what is queued to a turn blocked
/// on long work without stopping its subagents. An older client is sent
/// snapshots without both fields; one read from an older update source has
/// neither.
///
/// Version 206 appends `ChatHoldsFollowups`: whether a window holds messages
/// the person wrote for a conversation's next turn, which go before the
/// courier's. An older client never sends it.
///
/// Version 207 appends `queue_holds` to chat capabilities. Earlier clients
/// receive the capabilities they know, and earlier update sources omit it.
/// Version 208 appends connection-scoped mobile watch invalidations.
///
/// Version 209 adds review monitor reports and complete review censuses.
///
/// Version 210 adds exact exited queue reads, resume receipts and acknowledgements.
///
/// Version 211 shares the order of projects: `WorkspaceModel::project_order`
/// and `EditEffects::project_order`, and the `ReorderProjects` and
/// `SeedProjectOrder` edits that change it. An older client is sent the model
/// and effects without it, and cannot send either edit.
///
/// Version 212 adds listing and resuming stopped sessions without a window.
///
/// Version 213 adds the notice that a session did not resume when the computer
/// started. An older client is never sent one.
///
/// Version 214 appends the `CheckWorktreeRemoval` device Git operation, which
/// says whether a worktree's removal would be refused without removing it. A
/// daemon before it could not decode it.
///
/// Version 215 appends `WatchDeviceStats`, its `DeviceStats` answer and the
/// `DeviceStats` readings that follow, for the status bar's view of the
/// device's processors, memory and disk. An older client is never sent one.
///
/// Version 216 appends the `Repository` device operation and reply, which
/// carry a device window's source control as JSON.
///
/// Version 219 appends the Accounts discovery refresh device operation.
///
/// Version 220 appends the per-model ACP reasoning observations to chat snapshots.
///
/// Version 221 adds per-session context usage and idle compaction requests.
///
/// Version 222 appends tracked compaction requests and outcome replies.
///
/// Version 223 adds managed account removal planning, transcript transfer and archival.
///
/// Version 224 appends `ConversationWorktree::last_activity_unix_ms` to
/// order conversation Work rows by local file and commit activity.
///
/// Version 225 adds a chat snapshot's count of history before and after its
/// loaded window, cached or still with the provider, and appends the `Seek`
/// chat command that moves the window to any cached item. An older CLI is sent
/// snapshots without the count, and an older update source is read without it.
///
/// Version 226 adds exact Work card pins and a publication watermark for replies.
///
/// Version 227 appends the mobile relay test request.
///
/// Version 228 adds manual provider CLI installation and update requests.
///
/// Version 229 appends registration and snapshots of live SSH mobile bridges.
/// A presence observer receives the existing mobile invalidation for a new topic.
///
/// Version 230 appends pane-close handoff, outcome and acknowledgement requests.
/// Earlier clients retain the synchronous chat close.
///
/// Version 231 appends codes for daemon and account-lock contention, chat
/// recovery holds, terminal input and source-checked close refusals, and
/// shutdown admission.
///
/// Version 236 appends continuation pages for a chat inventory that exceeds
/// one frame. Inventories that fit still answer ChatList with ChatListed.
///
/// Version 237 appends `side_questions` to chat capabilities,
/// `Command::SideQuestion`, and `ChatSideAnswer`, the answer delivered to the
/// conversation's subscribers. An older client is sent the capabilities it
/// knows and never an answer.
///
/// Version 240 reports a late account-switch publication failure after the
/// original actor stopped, and adds a request to resume or reattach that
/// exact direct actor's conversation. Older clients receive TerminalUnavailable.
///
/// Version 241 lets a window writer verify a chat-to-terminal handoff while
/// recovering an unreadable saved chat.
///
/// Version 242 appends device Git removal that closes sessions and removes
/// the worktree under one daemon reservation.
///
/// Version 243 appends the `StageImagePart` device operation and its
/// `ImageStaging` reply, which carry an image a device window sends from
/// its own computer to the device in parts. A daemon before it could not
/// decode it.
///
/// Version 244 appends the session listing with saved-pane placement
/// annotations and carries a resumed chat's descriptor on a transfer edge.
/// Retained CLIs keep their existing directory replies.
///
/// Version 245 distinguishes a terminal handoff refusal after closing its
/// source when the same conversation can be resumed in chat.
///
/// Version 250 keeps historical terminal recipes out of routine descriptors
/// and provides a source-scoped, read-only lineage request.
/// Version 251 lets windows reserve IDs before saving fresh shell recipes.
/// Version 252 lets an owner continue or close an agent against an exact interruption.
/// Version 253 separates retained queue evidence from input a client can consume.
/// Version 255 appends `choices_only` to a chat request's fields. An older
/// client is sent the fields it knows and still offers a box to type in.
/// Version 256 appends `ClientRequest::Browser` and `ServerResponse::Browser`
/// for the browser panes agent sessions open, and the panes' owners and
/// control as `WorkspaceModel::browser_agents` and `EditEffects::browser_agents`.
/// An older client is sent the model without them.
/// Version 257 lets an update stop an agent's run as its own suspension,
/// recorded before the turn stops, keeping the prompts queued behind it.
/// Version 258 adds plan requests, which an older client is sent as approvals.
/// Version 259 appends `browser_agent::Request::Endpoint` and `Relay` with
/// their replies: an agent asks for a loopback DevTools endpoint, and a window
/// hands the daemon its browser's DevTools, so agents drive the panes they
/// control.
/// Version 262 says when an agent waits for its plan to be reviewed, in its
/// activity and in notifications. An older client is told it waits for
/// permission.
/// Version 263 appends to a pull request when and as whom GitHub was read. An
/// older client is sent it without.
/// Version 264 lets a client pass the graphical session's variables
/// (`instance::GRAPHICAL_SESSION_VARIABLES`) to the native agents it starts,
/// which an older daemon refuses as unrelated to the agent. The messages are
/// unchanged, so an older client is served as before.
/// Version 265 appends the terminal Close proof and retained-close device
/// operations and a spawn bound to the shared terminal pane being retried.
/// Version 266 identifies a removed managed account and whether its home
/// can be checked for restoration. An older client receives AccountRemoved.
/// Version 267 appends device requests and replies for image receipt sizes.
/// Version 270 adds a read-only daemon shutdown state, including failed cleanup.
/// Version 271 appends the correlated saved command request and response.
/// Command runs have their own provenance receipt; agent run frames are unchanged.
/// Command invalidations and approval requests go to notification subscribers.
/// Version 272 appends the candidates request and response.
/// Version 274 appends `ClientRequest::PermissionReviewer` and its reply for
/// the built-in Permission reviewer. An older daemon refuses the request.
/// Version 275 appends the `ConversationHistory` device operation and reply,
/// which list a device's provider histories for a device window's Resume
/// conversation. A window asks an older device nothing, and says to update it.
pub const CONVERSATION_HISTORY_PROTOCOL: u16 = 275;
/// Version 276 appends the `StageFilePart` device operation and its
/// `FileStaging` reply, which carry a file other than an image that a device
/// window sends from its own computer to the device in parts.
///
/// Version 277 appends `GitOperation::RecreateWorktree`, which checks a removed
/// worktree's own branch out again where it was. A window asks an older device
/// nothing, and says to update it.
pub const RECREATE_WORKTREE_PROTOCOL: u16 = 277;
/// Version 278 adds a channel retirement that preserves a concurrent peer rename.
pub const UNNAMED_CHANNEL_RETIREMENT_PROTOCOL: u16 = 278;
/// Version 279 appends the workspace metadata `Sequence` query and its reply.
///
/// The first protocol whose daemon answers the workspace metadata `Sequence`
/// query. A client asks an older daemon for the whole model instead.
pub const WORKSPACE_SEQUENCE_PROTOCOL: u16 = 279;
/// Version 281 appends the `ReadFilePart` device operation and its `FilePart`
/// reply, which carry a file on the device to a device window that opens it in
/// its own computer's app. A window asks an older device nothing, and says to
/// update it.
///
/// Version 282 appends `Member::request`, a line saying what a waiting native
/// chat's first pending request asks, which a phone's Attention list shows.
/// Every reply carrying a `Member` is already refused to the candidate line's
/// CLI, so no older client decodes it.
/// Version 283 adds exact pane ownership to an explicit shared chat resume.
/// Version 284 appends the device folder pages of `DIRECTORY_PAGE_PROTOCOL`.
/// Version 285 appends the device image stamps of `IMAGE_STAMPS_PROTOCOL`.
/// Version 286 appends `QueueDelivery::WithAgent`, restated for older clients;
/// see `QUEUE_WITH_AGENT`.
/// Version 287 appends to a Permission reviewer decision the line its prompt
/// asked, and to a workspace model channel whether it is internal: kept for
/// an automation's own sessions, which windows leave out of their lists. No
/// older client served here can ask the reviewer anything, and one from
/// before it is sent channels without the mark.
/// Version 288 appends `ConversationWorktree::head_comparison` and
/// `Item::head_comparison`, whose `unpushed` and `unpulled` are each unknown
/// until Git has answered; see `WORKTREE_HEAD_COMPARISON`.
/// Version 289 appends `ConversationPullRequests::issues`, the issues a
/// conversation named; see `CONVERSATION_ISSUES`.
/// Version 290 appends `Snapshot::schedule`, what the provider will run in a
/// chat by itself; see `SCHEDULES`.
/// Version 291 appends `ChatReplaceLocalDraft`, which records Start a new
/// conversation in an unpublished pane, and lets `ChatPreparePaneResume`
/// name such a pane.
/// Version 292 appends `Reach::Hooked`, restated for older clients, and the
/// `Hook` agent operation a provider's hook in a terminal makes; see
/// `TERMINAL_HOOKS`.
/// Version 293 appends whether an idle conversation's provider was parked.
/// Version 294 appends `ServerMessage::ChatSchedule`, which tells every
/// subscriber of a chat, shown or not, what the provider will run in it by
/// itself, so its sidebar row can say it is not finished.
/// Version 295 appends the terminal agent's last scheduled run time.
/// Version 296 includes the mailbox state of candidate author feedback.
/// Version 297 gives terminal copy failures the same request ID as successes.
/// Version 298 distinguishes empty conversation lists from unread ones.
/// Version 299 appends reader Stop attribution to chat snapshots.
/// Version 300 appends whether the provider is compacting the conversation
/// to chat snapshots; see `COMPACTION_STATUS`.
/// Version 301 appends `refuses_images` to chat capabilities, which an ACP
/// agent without inline images reports so the composer refuses them early.
/// Version 302 appends `stops_schedule` to chat capabilities and the
/// commands that stop and show the schedule cagents keeps for a native chat;
/// see `OWNED_SCHEDULES`.
/// Version 303 appends `kept` to a chat's schedule, which says that what came
/// due waits for the conversation rather than lapsing, `missed` to its jobs
/// and wakeup, and the `RunMissed` chat command; see `KEPT_SCHEDULES`.
/// Version 304 appends the names agents give panes and channels, ranked
/// below the person's, and the `Rename` request and its `Renamed` reply,
/// which name either for whoever asks; see `AGENT_NAMES`.
/// Version 305 retires `ClientRequest::PermissionReviewer` and its reply,
/// keeping their tags: the Permission reviewer is an automation, managed
/// through `automation.json.v1`. A firing may say an agent's permission
/// prompts started it; see `AUTOMATION_TRIGGERS`.
/// Version 306 appends `ServerMessage::AutomationsChanged`, which tells a
/// window watching notifications that automations, their runs or their
/// receipts changed, so the Automations pane reads them then rather than
/// polling.
pub const PROTOCOL_VERSION: u16 = 306;
const TERMINAL_COPY_ERRORS: u16 = 297;
pub const FILE_DOWNLOAD_PROTOCOL: u16 = 281;
/// Version 284 appends the `ListPage` device operation and its
/// `DirectoryPage` reply, which read a device folder a page at a time.
pub const DIRECTORY_PAGE_PROTOCOL: u16 = 284;
/// Version 285 appends the `ImageStamps` device operation and its reply, which
/// tell a device window which images its transcript shows have changed, so
/// it reads only those again. A window doesn't ask an older device, and
/// reads its images as before.
pub const IMAGE_STAMPS_PROTOCOL: u16 = 285;
pub const CANDIDATES_PROTOCOL: u16 = 272;
/// The first protocol whose daemon moves a pane to another project's channel,
/// and places an agent in one, keeping it at work in its own checkout. A CLI
/// checks it before asking an older daemon, which would refuse.
pub const CROSS_PROJECT_PANE_MOVES: u16 = 273;
pub const DAEMON_STATUS_PROTOCOL: u16 = 270;
/// The first protocol whose daemon takes `Operation::SuspendForUpdate`. An
/// update from an older source stops agent runs as an interrupt does.
pub const UPDATE_SUSPENSION_PROTOCOL: u16 = 257;
pub const TERMINAL_LINEAGE_PROTOCOL: u16 = 250;
pub const TERMINAL_ID_BATCH_SIZE: usize = 8;
/// The refusal of the retired Permission reviewer request.
pub const RETIRED_PERMISSION_REVIEWER: &str = "The Permission reviewer is an automation now: turn it on or edit it with `cagents automations`";
/// The refusal of a retired channel-work request or workspace edit.
pub const RETIRED_CHANNEL_WORK: &str =
    "Channel work was removed; the Work board (`cagents work`) tracks pull requests";
/// The message for daemon contention before request admission.
pub const DAEMON_BUSY: &str = "The daemon is finishing another operation. Wait for it and retry.";
/// An inventory reader must drop every collected page and start again.
pub const TERMINAL_INVENTORY_CHANGED: &str =
    "The terminal inventory changed while it was being read; start the listing again";

/// A correlated refusal issued before source-checked cleanup has any effect.
pub const TERMINAL_CLOSE_SOURCE_CONFLICT: &str =
    "The terminal changed or still owns work; nothing was closed";
/// No resident was selected; disappearance is not a successor publication.
pub const TERMINAL_CLOSE_SOURCE_ABSENT: &str =
    "The captured terminal is no longer resident; nothing was closed";
/// The install candidate line's protocol. Its daemons and windows are never
/// peers, and live updates refuse its daemons as sources (they are not in
/// `update::source::RELEASED_SOURCES`), so an install still on it needs a
/// cold installation. Its CLI, which chats carried across an update keep
/// running, is served by the daemon: the one wire difference, the
/// device account `Restore` operation this release appended, is a request
/// that CLI cannot send.
pub const CANDIDATE_LINE_PROTOCOL: u16 = 128;

mod failure;
pub use failure::{Admission, FailureClass, RetryAdvice};
mod peer_encoding;
pub use peer_encoding::{
    ACP_REASONING_OBSERVATIONS, AGENT_NAMES, ANTIGRAVITY_AND_MUSE, AUTOMATION_TRIGGERS,
    BROWSER_AGENTS, CHANNEL_CHECKOUT, CHOICES_ONLY, COMPACTION_STATUS, CONVERSATION_ISSUES,
    CONVERSATION_TAKING, DRAFT_MODEL_IN_LAUNCH, ENDED_TOOL_STATUS, HISTORY_EXTENTS, IMAGE_REFUSAL,
    INTERNAL_CHANNELS, KEPT_SCHEDULES, NOT_RESUMED_NOTICES, OWNED_SCHEDULES, PATCH_LINE_ORIGIN,
    PLAN_AND_RESET_READINGS, PLAN_REQUESTS, PLAN_WAITS, PROJECT_ORDER, PROVIDER_PARKING,
    PULL_REQUEST_READS, QUEUE_HOLDS, QUEUE_WITH_AGENT, READER_STOP_ATTRIBUTION, RESUMED_PANE_MOVES,
    SCHEDULES, SEND_QUEUED_NOW, SIDE_QUESTIONS, TERMINAL_HOOKS, TERMINAL_SCHEDULED_RUNS,
    USAGE_COMPACT_LIMIT, WAIT_KINDS, WAITING_TOOL_STATUS, WORKTREE_HEAD_COMPARISON,
    WithoutTrailing, before_acp_reasoning_observations, before_agent_names, before_browser_agents,
    before_choices_only, before_compaction_status, before_conversation_issues,
    before_conversation_taking, before_history_extents, before_image_refusal,
    before_kept_schedules, before_owned_schedules, before_project_order, before_provider_parking,
    before_pull_request_reads, before_queue_holds, before_reader_stop_attribution,
    before_resumed_pane_moves, before_schedules, before_send_queued_now, before_side_questions,
    before_terminal_scheduled_runs, before_worktree_head_comparison, decoding_before,
    decoding_from, encoding_before, encoding_for,
};
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod wire_contract;

/// Postcard encodes an 80x24 grid in roughly 20 KiB and a typical single-row
/// delta in a few hundred bytes, but a full repaint of a very large grid after
/// a resize still has to fit, so keep generous headroom.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
/// Retired input can be much larger than an interactive frame. The retained
/// helper and direct providers each bound their receipts. Reserve headroom
/// above the largest admitted direct provider queue (64 MiB).
pub const MAX_EXITED_QUEUE_BYTES: usize = 72 * 1024 * 1024;
/// First daemon protocol exposing a completed chat's exact pending input.
pub const EXITED_QUEUE_PROTOCOL: u16 = 210;
pub const RETIRED_QUEUE_ATTESTATION_PROTOCOL: u16 = 253;
pub const EXITED_QUEUE_PAGE_BYTES: usize = 2 * 1024 * 1024;
/// Client requests carry at most a one-MiB byte vector plus small scalars.
pub const MAX_CLIENT_FRAME_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_INPUT_BYTES: usize = 1024 * 1024;
pub const MAX_RESUME_TERMINALS: usize = 1024;
/// Omit grid replay while attaching a hidden view. This is not an observed
/// presentation revision; the daemon continues above its finite watermark.
pub const SUPPRESS_GRID_REPLAY: u64 = u64::MAX;
/// Encoded descriptor bytes a `ListedPage` fills before it ends, leaving the
/// rest of the frame for the envelope. A descriptor larger than this still
/// gets a page of its own, as every descriptor must fit `Attached`.
pub const LIST_PAGE_BYTES: usize = 1024 * 1024;
/// The first protocol that lists terminals in pages. A client speaking an
/// earlier source's protocol during an update lists with `List`.
pub const LIST_PAGES_PROTOCOL: u16 = 190;
/// The first protocol that can continue a chat inventory beyond one frame.
pub const CHAT_INVENTORY_PAGES_PROTOCOL: u16 = 236;
/// Bound the complete inventory independently of the page and connection limits.
pub const MAX_CHAT_INVENTORY_BYTES: usize = 72 * 1024 * 1024;
/// Maximum scalar values retained in a descriptor's observed terminal title.
pub const MAX_TERMINAL_TITLE_CHARACTERS: usize = 256;
/// Production full and browserless builds retain the runtime namespace; a
/// mismatched daemon is preserved and reported, never automatically replaced.
pub const SOCKET_FILE_NAME: &str = "cagentsd.sock";

/// Returns the current user's cagents daemon socket path.
pub fn daemon_socket_path() -> io::Result<PathBuf> {
    if let Some(path) = crate::device::socket_path()? {
        return Ok(path);
    }
    local_daemon_socket_path()
}

/// This computer's daemon socket, even while another device is selected.
pub fn local_daemon_socket_path() -> io::Result<PathBuf> {
    let runtime = instance::runtime_base()?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "XDG_RUNTIME_DIR is not set to an absolute path",
        )
    })?;
    Ok(runtime
        .join(instance::runtime_subdirectory())
        .join(SOCKET_FILE_NAME))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClientEnvelope {
    pub version: u16,
    pub request_id: u64,
    pub proof: Option<HostSessionProof>,
    pub request: ClientRequest,
}

/// Transport-only execution settings; never embed this in a durable session.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatExecutionEnvironment(pub std::collections::BTreeMap<String, String>);

impl std::fmt::Debug for ChatExecutionEnvironment {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ChatExecutionEnvironment(<redacted>)")
    }
}

// Boxing the large payload would change this public wire type's construction and
// pattern-matching API; keep the stable API intact.
//
// The codec is postcard, which encodes enums externally with a varint variant
// index. Variant *order* is therefore the compatibility surface: append new
// variants at the end and bump `PROTOCOL_VERSION` when removing or reordering.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ClientRequest {
    Connect {
        expected_host: Option<HostSessionProof>,
        resume: Vec<ResumeCursor>,
    },
    List,
    Spawn {
        session: TerminalSession,
        options: TerminalSpawnOptions,
    },
    Attach {
        terminal_id: TerminalId,
        /// Last applied presentation revision, or [`SUPPRESS_GRID_REPLAY`] to
        /// omit grid replay while retaining finite presentation continuity.
        after_generation: u64,
        after_event_sequence: u64,
    },
    Detach {
        terminal_id: TerminalId,
    },
    Input {
        terminal_id: TerminalId,
        bytes: Vec<u8>,
    },
    Key {
        terminal_id: TerminalId,
        input: KeyInput,
    },
    Mouse {
        terminal_id: TerminalId,
        input: MouseInput,
    },
    Focus {
        terminal_id: TerminalId,
        focused: bool,
    },
    Scroll {
        terminal_id: TerminalId,
        scroll: TerminalScroll,
    },
    Resize {
        terminal_id: TerminalId,
        size: WireTerminalSize,
    },
    SetVisibility {
        terminal_id: TerminalId,
        visibility: TerminalVisibility,
    },
    Hibernate {
        terminal_id: TerminalId,
    },
    Resume {
        terminal_id: TerminalId,
        visible: bool,
    },
    Snapshot {
        terminal_id: TerminalId,
        /// Last applied presentation revision; zero requests a full grid and
        /// [`SUPPRESS_GRID_REPLAY`] suppresses the grid entirely.
        after_generation: u64,
    },
    AcknowledgeRedraw {
        terminal_id: TerminalId,
        generation: u64,
    },
    ShutdownTerminal {
        terminal_id: TerminalId,
    },
    Shutdown,
    /// Additive shutdown contract; unsupported revisions never fall back to force.
    ShutdownV1 {
        version: u16,
        operation: ShutdownOperation,
    },
    SetTheme {
        terminal_id: TerminalId,
        theme: TerminalTheme,
    },
    ChatStart {
        session: crate::chat::Session,
        source: Option<HostSessionProof>,
        terminate_source: bool,
        execution_environment: ChatExecutionEnvironment,
    },
    /// Explicitly try the exact saved conversation on a different account.
    /// The reply is gated on provider-confirmed identity, not the launch hint.
    ChatRecoverAccount {
        source: crate::chat::Session,
        replacement: crate::chat::Session,
        /// Automatic handoff fences the exact idle actor before replacing it.
        #[serde(default)]
        idle_generation: Option<u64>,
        execution_environment: ChatExecutionEnvironment,
    },
    ChatAttach {
        session: crate::chat::Session,
    },
    ChatDetach {
        chat_id: TerminalId,
    },
    ChatCommand {
        chat_id: TerminalId,
        command: crate::chat::Command,
    },
    ChatVisibility {
        chat_id: TerminalId,
        visible: bool,
    },
    ChatRead {
        chat_id: TerminalId,
        after_generation: Option<u64>,
    },
    ChatClose {
        chat_id: TerminalId,
    },
    /// Closes only the exact authenticated retained native owner. Used when
    /// restoring its actor is impossible; absence is not teardown evidence.
    ChatCloseRetained {
        session: crate::chat::Session,
    },
    ChatList,
    /// Acknowledge activity without enabling or reading presentation.
    /// Explicit read of an attached conversation. Terminal-output observation
    /// and its replay on reconnect use `TerminalAcknowledge`.
    ChatAcknowledge {
        chat_id: TerminalId,
        epoch: u64,
    },
    /// Inspects at the PTY owner and closes only when the chosen policy permits.
    CloseTerminalChecked {
        terminal_id: TerminalId,
        allow_active: bool,
    },
    /// Retires an ended result once its cleanup is confirmed, with the exact saved recipe.
    /// This grants no authority to stop a live replacement.
    ReleaseCompletedTerminal {
        session: TerminalSession,
        /// Explicit confirmation may also close its exact paired native actor.
        allow_active: bool,
    },
    /// Rearm hidden output observation without granting presentation credit.
    TerminalAcknowledge {
        terminal_id: TerminalId,
        epoch: u64,
    },
    RefreshAgentActivity {
        terminal_id: TerminalId,
    },
    PrepareUpgrade {
        capability: ShutdownCapability,
        relaunch_agents: bool,
    },
    UpgradeImpact {
        policy: crate::update::impact::Policy,
    },
    PrepareConfirmedUpgrade {
        impact: crate::update::impact::DaemonImpact,
        relaunch_agents: bool,
    },
    ResolveUpgradeChat {
        source: crate::chat::Session,
    },
    ChatPreview {
        session: crate::chat::Session,
        source: HostSessionProof,
    },
    /// Read-only listing of the source account's open conversations. It issues
    /// no token, so it cannot stand in for ChatPreview when authorizing.
    ChatCandidates {
        session: crate::chat::Session,
        source: HostSessionProof,
    },
    ChatStartSelected {
        session: crate::chat::Session,
        source: HostSessionProof,
        token: String,
    },
    /// Replace an attached native actor using its host-retained execution context.
    ChatReturnTerminal {
        chat_id: TerminalId,
    },
    /// GUI acknowledgement after the replacement terminal is durably saved.
    ChatCommitTerminal {
        terminal_id: TerminalId,
    },
    /// Subscribe this connection to terminal-inventory edges caused by other
    /// clients. A connection that never asks receives none, so a strict
    /// request/response client - every CLI invocation - can never be surprised
    /// by an unsolicited frame its state machine has no place for.
    WatchTerminals,
    /// Subscribe this connection to shared-workspace-model edges and return the
    /// model in the same response.
    ///
    /// One request does both so a client cannot miss an edge in the gap between
    /// subscribing and reading - the ordering hazard `watch_terminals` then
    /// `list` has to work around with two requests.
    WatchWorkspaceModel,
    /// Read the shared model without subscribing, for a client - every CLI
    /// invocation - whose state machine has no place for an unsolicited frame.
    ReadWorkspaceModel,
    /// Apply one edit and return the resulting model. The originating
    /// connection is not sent its own echo.
    EditWorkspaceModel {
        edit: crate::workspace_model::ModelEdit,
    },
    BuildInfo,
    /// Text to paste, which the PTY owner encodes for the paste mode the child
    /// is in: framed as a bracketed paste when it asked for one, and otherwise
    /// typed, with what `origin` allows to act as keys. Only the owner can
    /// decide this: the mode is the child's, and a snapshot of it would be
    /// stale by the time the paste arrived.
    Paste {
        terminal_id: TerminalId,
        text: String,
        origin: PasteOrigin,
    },
    ObserveReviewRequests {
        observed: crate::notifications::review::ObservedRequests,
    },
    WatchNotifications {
        presence: crate::notifications::Presence,
    },
    NotificationPresence {
        presence: crate::notifications::Presence,
    },
    ReadNotifications,
    NotificationPreferencesChanged {
        preferences: Option<crate::notifications::Preferences>,
    },
    AcknowledgeNotification {
        id: uuid::Uuid,
    },
    Agent {
        authority: crate::agent_execution::Authority,
        operation: crate::agent_execution::Operation,
    },
    Automation {
        authority: crate::agent_execution::Authority,
        operation: crate::automations::Request,
    },
    /// Shows a desktop notification and answers with whether the desktop
    /// accepted it, answered to the requesting connection alone.
    SendTestNotification,
    SearchTerminal {
        terminal_id: TerminalId,
        request: u64,
        query: String,
        case_sensitive: bool,
    },
    ClearTerminalScrollback {
        terminal_id: TerminalId,
    },
    CopyTerminalSelection {
        terminal_id: TerminalId,
        request: uuid::Uuid,
        selection: crate::terminal::SearchMatch,
    },
    /// Authenticate old ownership before allocating a new resume transport.
    ChatPrepareResume {
        source: crate::chat::Session,
    },
    /// Binds an agent session's capability to this connection, which may then
    /// read terminals and change those that session controls. A session on
    /// this computer with Full approvals may also change other sessions, the
    /// shared workspace and the daemon, except what stays the person's as a
    /// consent guardrail; any other session is refused the rest. A
    /// connection that never authenticates acts for the user.
    Authenticate {
        authority: crate::agent_execution::Authority,
    },
    DeviceOperation {
        operation: crate::device_service::Operation,
    },
    /// Complete the daemon's durable intent, using its authoritative recipe.
    CompletePendingTerminal {
        pane: crate::model::CardId,
        terminal_id: TerminalId,
        options: TerminalSpawnOptions,
    },
    /// Resident native handles; this is independent of provider usage quotas.
    ChatCapacityInspect,
    ChatCapacitySet {
        limit: u32,
    },
    ChatReleaseInspect {
        chat_id: TerminalId,
    },
    /// Revalidate the exact inspected actor before releasing its resident handle.
    ChatRelease {
        proof: ChatReleaseProof,
        dry_run: bool,
    },
    /// Reads the Work board or pins one of its cards.
    Work(crate::work::Request),
    /// Subscribes this connection to the whole Work board and returns it in
    /// the same response, as [`crate::work::Response::Watching`]. Each later
    /// change arrives as [`ServerMessage::WorkBoard`].
    WatchWork,
    /// Retired channel work, which protocol 185 removed. It holds the request
    /// position so later requests keep their tags. A carried older CLI's
    /// request decodes as this variant, since postcard reads only the tag of
    /// the envelope's last field and ignores the payload after it, and is
    /// refused.
    #[serde(rename = "ChannelWork")]
    RetiredChannelWork,
    /// Whether startup recovery finished, is still awaiting original owners,
    /// or kept them after a failure. Answered during recovery, unlike every
    /// request that recovery refuses with the same `TerminalUnavailable`.
    StartupState,
    /// Subscribes this connection to the pull requests one conversation
    /// worked on or mentioned and returns them, as
    /// [`crate::work::Response::WatchingConversation`]. Each later change
    /// arrives as [`ServerMessage::ConversationPullRequests`].
    WatchConversationPullRequests {
        conversation: TerminalId,
    },
    /// Lists what still runs for a conversation whose Cagents helper died,
    /// which is what holds its Close. It first ends each process in `end`
    /// that is still the one listed and proved to be the conversation's: the
    /// ones the person was shown and chose to end. Ends nothing while its
    /// helper runs.
    ChatLostProcesses {
        session: crate::chat::Session,
        end: Vec<ProcessStart>,
    },
    /// Read one scope of the shared model, for a watcher that cannot apply an
    /// edge to the copy it holds. Answered with
    /// [`ServerResponse::WorkspaceView`].
    ReadWorkspaceView {
        scope: crate::workspace_model::views::Scope,
    },
    /// Commit an edit and return only its authoritative effects.
    ApplyWorkspaceEdit {
        edit: crate::workspace_model::ModelEdit,
    },
    /// Read a reconnect baseline including closed identities, without subscribing.
    ReadWorkspaceSnapshot,
    /// Read only the metadata needed for an ownership or identity check.
    ReadWorkspaceMetadata {
        query: crate::workspace_model::metadata::Query,
    },
    /// Save only a resident worker's retained automatic-start intent. This
    /// request never allocates or replays a worker after retirement.
    RetryPendingTerminalSave {
        pane: crate::model::CardId,
        terminal_id: TerminalId,
    },
    /// An exact source worker, or an absence stamp captured before Close's
    /// process proof. This never closes, starts or attaches a terminal.
    ReadTerminalRemovalBasis {
        source: TerminalSession,
    },
    /// Close only the worker captured by the original pane gesture. Completed
    /// release and checked live close share the same resident-generation fence.
    CloseTerminalSource {
        session: TerminalSession,
        basis: crate::workspace_model::views::TerminalRemovalBasis,
        completed_only: bool,
        allow_active: bool,
        #[serde(default)]
        capture: Option<crate::workspace_model::views::CapturedTerminalSource>,
    },
    /// Resolve only the canonical generation from the original complete view.
    ReadCapturedTerminalRemovalBasis {
        capture: crate::workspace_model::views::CapturedTerminalSource,
    },
    /// First-send admission is serialized by stable pane identity, before
    /// provider initialization. Later attachments retain the ordinary path.
    ChatStartInPane {
        pane: PaneChatStart,
        session: crate::chat::Session,
        execution_environment: ChatExecutionEnvironment,
    },
    /// Start the terminal inventory with no cursor, then continue in identity
    /// order from the last row. The daemon refuses a continuation if terminal
    /// ownership changed after the first page.
    ListPage {
        after: Option<TerminalId>,
    },
    /// Every terminal and conversation this daemon holds or is starting, and
    /// the transcripts they write, read at one instant. Unlike the inventory
    /// it includes terminals still being spawned, whose transcript writers
    /// may already have created their files.
    ListResidentTerminals,
    /// [`Self::ChatCommand`], sent once under `delivery`: asked again with
    /// the same key, the daemon reports what became of the first send rather
    /// than sending it twice, so a message whose outcome was unknown can be
    /// sent again safely.
    ChatDeliver {
        chat_id: TerminalId,
        command: crate::chat::Command,
        delivery: crate::chat::DeliveryKey,
    },
    /// Moves a pane into a channel of any open project, or into a new channel
    /// made for it, and answers with where it now is. The pane keeps working
    /// where it did: only where it is shown changes. `pane: None` is
    /// the caller's own pane: the one showing the live session its agent
    /// authority was issued to. A connection acting for an agent whose
    /// approvals are limited moves only a session pane its lineage controls,
    /// so this is also the only way such an agent creates a channel; one with
    /// Full approvals moves any pane but another lineage's browser pane. `operation` makes a resent request one move.
    /// `pane` may instead hold a session's ID: that session's one saved
    /// pane moves, or a live conversation no saved pane shows gets a new
    /// pane in the destination, keeping its provider running.
    MovePane {
        pane: Option<crate::model::CardId>,
        destination: crate::workspace_model::PaneDestination,
        operation: uuid::Uuid,
    },
    /// A person's request about this daemon's device links and linked
    /// peers. Refused to a connection that acts for an agent session.
    DeviceTrust {
        request: crate::device_trust::Request,
    },
    /// Asks for the nonce a linked computer signs to act for one of its
    /// sessions on this connection. A new challenge replaces the last.
    PeerChallenge,
    /// Presents the linked computer's proof for the last challenge. It is
    /// answered with a capability for that peer lineage, which lasts while
    /// this connection stays open.
    PeerAuthenticate {
        peer: uuid::Uuid,
        claim: crate::device_trust::Claim,
        proof: [u8; crate::device_trust::SECRET_BYTES],
    },
    /// Signs another device's nonce for the session `authority` was issued
    /// to, when a person allowed sessions here to use `device`.
    SignDeviceChallenge {
        authority: crate::agent_execution::Authority,
        device: String,
        nonce: [u8; crate::device_trust::SECRET_BYTES],
    },
    ProviderStatus,
    /// Whether this attached window holds follow-ups the person wrote for
    /// the chat's next turn, which its provider has no queue to take. The
    /// courier starts no turn ahead of them for a short while once the turn
    /// ends. Detaching or disconnecting withdraws it.
    ChatHoldsFollowups {
        chat_id: TerminalId,
        held: bool,
    },
    /// Watch one mobile projection until this connection disconnects.
    WatchMobile {
        topic: MobileWatch,
    },
    /// Report watcher presence or the boundary of an exact review census.
    ObserveReviewMonitor {
        update: crate::notifications::review::MonitorUpdate,
    },
    /// Prepare this exact resume and return the exited provider's final queue.
    ChatPrepareResumeWithQueue {
        source: crate::chat::Session,
    },
    /// Observe the launch scope of this exact active provider descriptor.
    ChatQueueRecipientScope {
        session: crate::chat::Session,
    },
    /// Read the next part of an authenticated receipt on the same connection.
    ChatReadExitedQueuePage {
        source: TerminalId,
        receipt: uuid::Uuid,
        offset: u32,
    },
    /// Read exact unconsumed input from a completed native actor.
    ChatReadExitedQueue {
        source: crate::chat::Session,
        execution: Option<uuid::Uuid>,
    },
    /// Release exact consumable input after its recipient durably saved it.
    ChatCommitExitedQueue {
        source: crate::chat::Session,
        queue_ids: Vec<String>,
    },
    /// Subscribe this connection to the device's load. The answer is the
    /// latest reading, and [`ServerMessage::DeviceStats`] follows whenever a
    /// figure a window shows moves. The device is read only while some
    /// connection watches.
    WatchDeviceStats,
    /// Ask the daemon mobile relay worker for a test notification.
    SendTestMobileNotification,
    /// Check and, if eligible, update the selected provider CLI on the daemon's computer.
    ProviderUpdate {
        provider: crate::agent::Provider,
    },
    /// Provision a daemon-managed installation of the selected provider CLI.
    ProviderManage {
        provider: crate::agent::Provider,
    },
    /// Count this SSH mobile bridge until its control connection closes.
    RegisterMobileBridge(MobileBridgeEndpoints),
    /// Read local bridge presence, including the endpoints for an open popover.
    ReadMobileBridges {
        include_endpoints: bool,
    },
    /// Hand a closed pane's exact conversation to the daemon. Accepted means
    /// the daemon owns the stop, which can still be refused.
    BeginChatClose {
        receipt: uuid::Uuid,
        session: crate::chat::Session,
    },
    ReadChatClose {
        receipt: uuid::Uuid,
    },
    AcknowledgeChatClose {
        receipt: uuid::Uuid,
    },
    /// Continue the oversized inventory begun by ChatList.
    ChatListPage {
        receipt: uuid::Uuid,
        offset: u32,
    },
    ChatResumeDirect {
        source: crate::chat::Session,
        execution_environment: ChatExecutionEnvironment,
    },
    /// Verify a retained handoff without attaching, acknowledging or starting work.
    VerifyChatTerminalHandoff {
        card: CardId,
        source: TerminalId,
        terminal: TerminalSession,
    },
    ReadTerminalLineage {
        /// The lineage token from the current inventory row.
        lineage: uuid::Uuid,
        source: Box<TerminalSession>,
    },
    /// Preallocate a batch of durable IDs for fresh window shells.
    ReserveTerminalIds,
    /// Read immutable evidence from an exact retired actor for recovery.
    ChatReadRetiredQueueAttestation {
        source: crate::chat::Session,
    },
    /// Opens, lists, closes or hands over a browser pane an agent session
    /// opened: see [`crate::browser_agent`]. Answered with
    /// [`ServerResponse::Browser`].
    Browser(crate::browser_agent::Request),
    /// Start a replacement only while this exact source still owns its pane.
    SpawnTerminalRetry {
        capture: Box<crate::workspace_model::views::CapturedTerminalSource>,
        session: TerminalSession,
        options: TerminalSpawnOptions,
    },
    DaemonStatus,
    Command {
        authority: crate::agent_execution::Authority,
        operation: crate::commands::Request,
    },
    Candidates {
        authority: crate::agent_execution::Authority,
        request: crate::candidates::Request,
    },
    /// The Permission reviewer's own request, which protocol 305 removed
    /// when the reviewer became an automation. It holds the request position
    /// so later requests keep their tags; a carried older CLI's request
    /// decodes as this variant and is refused with
    /// [`RETIRED_PERMISSION_REVIEWER`].
    #[serde(rename = "PermissionReviewer")]
    RetiredPermissionReviewer,
    /// Prepare a resume only while its exact source still owns the pane.
    /// History reopening uses the unscoped requests above.
    ChatPreparePaneResume {
        origin: Box<PaneResumeOrigin>,
        source: crate::chat::Session,
        with_queue: bool,
    },
    /// Start a new conversation in an unpublished pane that shows the stopped
    /// `source`. The reply names the new draft; the source can then reopen
    /// only from History, outside this pane.
    ChatReplaceLocalDraft {
        registry: uuid::Uuid,
        card: CardId,
        source: crate::chat::Session,
    },
    /// Names a pane or channel, or with an empty `name` removes the name
    /// the caller gave it, which shows the one below again. The daemon
    /// gives a person's connection the person's name and an agent's the
    /// agent's, which never replaces the person's. Appended in
    /// [`AGENT_NAMES`]; an older daemon cannot read it.
    Rename {
        target: crate::workspace_model::RenameTarget,
        name: String,
    },
}

impl ClientRequest {
    /// The session authority the request acts under, when it carries one,
    /// for the daemon to record who presented it.
    pub fn authority_mut(&mut self) -> Option<&mut crate::agent_execution::Authority> {
        match self {
            Self::Agent { authority, .. }
            | Self::Automation { authority, .. }
            | Self::Authenticate { authority }
            | Self::SignDeviceChallenge { authority, .. }
            | Self::Command { authority, .. }
            | Self::Candidates { authority, .. } => Some(authority),
            _ => None,
        }
    }
}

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

// Boxing the large payload would change this public wire type's construction and
// pattern-matching API; keep the stable API intact.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerMessage {
    Response {
        response: ServerResponse,
    },
    Redraw {
        terminal_id: TerminalId,
        generation: u64,
    },
    Snapshot {
        terminal_id: TerminalId,
        snapshot: TerminalSnapshot,
    },
    Event {
        terminal_id: TerminalId,
        sequence: u64,
        #[serde(serialize_with = "WireTerminalEvent::serialize_for_peer")]
        event: WireTerminalEvent,
    },
    Synchronized {
        terminal_id: TerminalId,
        generation: u64,
        event_sequence: u64,
    },
    HostShuttingDown,
    Error(ProtocolError),
    ChatChanged {
        chat_id: TerminalId,
    },
    /// An observed provider update, coalesced until this subscriber acknowledges.
    /// Unlike ChatChanged, this never authorizes a presentation read.
    ChatObserved {
        chat_id: TerminalId,
        epoch: u64,
    },
    /// First actual output in this subscriber's hidden observation epoch.
    /// This never authorizes a snapshot read or a redraw acknowledgement.
    TerminalObserved {
        terminal_id: TerminalId,
        epoch: u64,
    },
    /// Replaceable native work state, independent of presentation and unread ACKs.
    ChatActivity {
        chat_id: TerminalId,
        state: crate::agent::ActivityState,
        generation: u64,
    },
    /// A terminal some other client created, delivered only to a connection
    /// that subscribed with [`ClientRequest::WatchTerminals`].
    ///
    /// The descriptor is the one an unattached observer is given, so a receiver
    /// holds the launch recipe and the continuity proof it needs to decide
    /// whether it cares and to attach, without listing the whole inventory.
    TerminalCreated {
        terminal: TerminalDescriptor,
    },
    /// One shared-model edit some other client applied, delivered only to a
    /// connection that subscribed with [`ClientRequest::WatchWorkspaceModel`].
    ///
    /// The edit travels rather than the whole model so an edge stays the size
    /// of what changed, and `sequence` is the registry's value after applying
    /// it, which is what lets a receiver tell an edge it has already seen from
    /// one it has not. `effects` names each scope the edit changed with its
    /// revision before and after, the panes it closed, and the channel and
    /// agent rows it changed beyond what the edit says, so a receiver can
    /// apply the edit to its copy instead of reading the model.
    WorkspaceModelEdited {
        sequence: u64,
        edit: crate::workspace_model::ModelEdit,
        effects: crate::workspace_model::delta::EditEffects,
    },
    /// What a native chat's provider reported about the account the chat runs
    /// on, delivered to every subscriber whatever its visibility. It names no
    /// account: the subscriber maps the chat's launch environment to one.
    ChatAccountUsage {
        chat_id: TerminalId,
        report: crate::account::LiveReport,
        /// Unix milliseconds at which the daemon read the report.
        observed_at: u64,
    },
    NotificationsChanged,
    NotificationActivated {
        target: crate::notifications::Target,
    },
    /// The whole Work board after a change, delivered only to a connection
    /// that subscribed with [`ClientRequest::WatchWork`]. `revision` grows with
    /// every board the daemon sends, so a receiver keeps the newest of a board
    /// pushed while its subscription was being answered and the answer.
    WorkBoard {
        revision: u64,
        board: Box<crate::work::Board>,
    },
    /// A conversation's pull requests after a change, delivered only to a
    /// connection that subscribed with
    /// [`ClientRequest::WatchConversationPullRequests`].
    ConversationPullRequests {
        conversation: TerminalId,
        revision: u64,
        pull_requests: Box<crate::work::ConversationPullRequests>,
    },
    /// The usage limit that stops a native chat now, or none: the daemon's one
    /// judgement of it, which `cagents sessions` reports too. Delivered to
    /// every subscriber whatever its visibility, whenever the judgement
    /// changes and once to each new subscriber.
    ChatLimit {
        chat_id: TerminalId,
        limit: Option<crate::agent_execution::directory::UsageLimit>,
    },
    /// Every address the provider gave a native chat's subagents, such as the
    /// agent IDs Claude Code's `SendMessage` names them by, with the ID its
    /// snapshot lists each under. Addresses only accumulate, so a receiver
    /// keeps every one it was sent. Delivered to every subscriber whatever its
    /// visibility, whenever one is learned and once to each new subscriber.
    ChatAgentAddresses {
        chat_id: TerminalId,
        addresses: Vec<crate::chat::AgentAddress>,
    },
    /// The project gained or resolved a pending automation request.
    /// Notification subscribers read the pending requests again.
    AutomationProposalsChanged {
        repository: std::path::PathBuf,
    },
    /// Provider-confirmed model and effort, independently of a staged model
    /// selection. Each subscriber receives the current revision on attachment.
    ChatActiveModel {
        chat_id: TerminalId,
        revision: u64,
        model: Option<crate::chat::ActiveModel>,
    },
    /// Exact attachment metadata, separate from the frozen descriptor used by
    /// historical update sources. This UUID never authorizes process cleanup.
    TerminalWorker {
        terminal_id: TerminalId,
        instance: uuid::Uuid,
    },
    /// Reread the projection, or end a conversation watch on removal.
    MobileChanged {
        topic: MobileWatch,
    },
    /// A completed native owner may have recoverable input. This edge is
    /// independent of transcript visibility, and contains no queued messages.
    ChatQueueEnded {
        source: crate::chat::Session,
        execution: uuid::Uuid,
        /// This is the subscriber's attached execution, rather than an
        /// earlier archived execution with the same pane ID.
        current: bool,
    },
    /// A newer reading of the device's load, for a connection that sent
    /// [`ClientRequest::WatchDeviceStats`]. Each supersedes every earlier
    /// revision.
    DeviceStats {
        revision: u64,
        stats: crate::device_stats::DeviceStats,
    },
    /// The answer to a side question asked of a native chat, delivered to
    /// every subscriber whatever its visibility. Only the surface that asked
    /// knows the question's ID; the others ignore it. Nothing keeps it.
    ChatSideAnswer {
        chat_id: TerminalId,
        answer: crate::chat::SideAnswer,
    },
    /// Notification subscribers invalidate their saved command list.
    CommandsChanged,
    /// Notification subscribers invalidate their pending command proposals.
    CommandProposalsChanged,
    /// A browser command needs a person's decision before it can run.
    CommandRunConfirmation {
        run: Box<crate::commands::RunSummary>,
    },
    /// What the provider will run in a native chat by itself, as its
    /// [`crate::chat::Schedule::outline`], so a surface that does not show
    /// the conversation can still say it is not finished. Delivered to every
    /// subscriber whatever its visibility, whenever it changes; a subscriber
    /// starts from its attachment snapshot's. `generation` is the snapshot
    /// generation it was sampled at, so a receiver keeps the latest.
    ChatSchedule {
        chat_id: TerminalId,
        generation: u64,
        schedule: crate::chat::Schedule,
    },
    /// An automation, one of its runs, or what was recorded about them
    /// changed. Notification subscribers showing automations read them again.
    AutomationsChanged,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerResponse {
    Connected {
        proof: HostSessionProof,
        resumed: Vec<TerminalDescriptor>,
    },
    Listed {
        terminals: Vec<TerminalDescriptor>,
    },
    Spawned {
        terminal: TerminalDescriptor,
    },
    Attached {
        terminal: TerminalDescriptor,
    },
    Detached,
    Accepted,
    Snapshot {
        terminal_id: TerminalId,
        snapshot: Option<TerminalSnapshot>,
    },
    ShutdownAccepted,
    ShutdownPreflight(ShutdownPreflight),
    UpgradeImpact(crate::update::impact::DaemonImpact),
    ShutdownOutcome(ShutdownOutcome),
    ChatAttached {
        session: crate::chat::Session,
        snapshot: crate::chat::Snapshot,
    },
    ChatSnapshot {
        chat_id: TerminalId,
        snapshot: Option<crate::chat::Snapshot>,
    },
    ChatListed {
        sessions: Vec<crate::chat::Session>,
    },
    ChatClosed {
        chat_id: TerminalId,
        snapshot: crate::chat::Snapshot,
    },
    TerminalCloseChecked {
        terminal_id: TerminalId,
        outcome: TerminalCloseResult,
    },
    AgentActivity {
        terminal_id: TerminalId,
        #[serde(serialize_with = "crate::agent::absent_where_unknown")]
        activity: Option<crate::agent::Activity>,
    },
    UpgradePrepared {
        terminals: u64,
        chats: u64,
    },
    UpgradeChatResolved {
        session: crate::chat::Session,
    },
    ChatPreviewed {
        preview: crate::chat::BindingPreview,
    },
    ChatCandidates {
        candidates: Vec<crate::chat::BindingCandidate>,
    },
    ChatTerminal {
        chat_id: TerminalId,
        session: TerminalSession,
        snapshot: crate::chat::Snapshot,
    },
    WorkspaceModel {
        model: crate::workspace_model::WorkspaceModel,
    },
    BuildInfo {
        version: String,
    },
    Notifications {
        snapshot: crate::notifications::Snapshot,
    },
    Agent(crate::agent_execution::Reply),
    Automation(crate::automations::Response),
    NotificationTest {
        outcome: crate::notifications::TestOutcome,
    },
    ChatResumePrepared {
        session: crate::chat::Session,
    },
    ChatUpdate {
        chat_id: TerminalId,
        update: crate::chat::presentation::Presentation,
    },
    DeviceOperation {
        reply: crate::device_service::Reply,
    },
    /// Cache-query replies go only to the requesting connection and request ID.
    ChatFileChanges {
        chat_id: TerminalId,
        summary: crate::chat::FileChangesSummary,
    },
    ChatFileChangePatches {
        chat_id: TerminalId,
        page: crate::chat::FileChangePage,
    },
    ChatCapacity {
        capacity: ChatCapacity,
        persistence_warning: Option<String>,
    },
    ChatReleaseInspected {
        inspection: ChatReleaseInspection,
    },
    ChatReleased {
        inspection: ChatReleaseInspection,
        dry_run: bool,
    },
    ChatTextCopy {
        chat_id: TerminalId,
        page: crate::chat::TextCopyPage,
    },
    Work(crate::work::Response),
    /// Retired with [`ClientRequest::RetiredChannelWork`]; never sent. It holds
    /// the response position so later responses keep their tags.
    #[serde(rename = "channel_work")]
    RetiredChannelWork,
    StartupState(StartupState),
    /// What [`ClientRequest::ChatLostProcesses`] found still running, after
    /// ending what it ended.
    ChatLostProcesses {
        processes: Vec<LostProcess>,
    },
    /// One scope of the shared model and the model sequence it is consistent
    /// with. `view` is `None` when the registry has no such scope.
    WorkspaceView {
        view: Option<crate::workspace_model::views::View>,
        sequence: u64,
    },
    /// Initial subscriber state and the closed identities that fence adoption.
    WorkspaceSnapshot {
        model: crate::workspace_model::WorkspaceModel,
        closed: Vec<crate::model::CardId>,
    },
    WorkspaceEdit(crate::workspace_model::delta::EditReceipt),
    WorkspaceMetadata(crate::workspace_model::metadata::Reply),
    TerminalRemovalBasis(crate::workspace_model::views::TerminalRemovalBasis),
    /// One page of a `ListPage` listing; `complete` when nothing follows its
    /// last terminal.
    ListedPage {
        terminals: Vec<TerminalDescriptor>,
        complete: bool,
    },
    /// The reply to `ListResidentTerminals`. `transcripts` names every
    /// transcript path those terminals and conversations write or carry,
    /// which is not always the one named for the terminal: a terminal
    /// returned from a conversation appends to its predecessor's.
    ResidentTerminals {
        terminals: Vec<TerminalId>,
        transcripts: Vec<PathBuf>,
    },
    /// The reply to `MovePane`.
    PaneMoved(crate::workspace_model::PaneMove),
    DeviceTrust(crate::device_trust::Reply),
    PeerChallenge {
        nonce: [u8; crate::device_trust::SECRET_BYTES],
    },
    /// The capability a peer's session uses on this connection.
    PeerAuthenticated {
        authority: crate::agent_execution::Authority,
    },
    /// This computer's signature of a device's nonce for the caller's
    /// lineage and permission ceiling.
    DeviceProof {
        peer: uuid::Uuid,
        claim: crate::device_trust::Claim,
        proof: [u8; crate::device_trust::SECRET_BYTES],
    },
    ProviderStatus(Vec<crate::account::provider_install::ProviderStatus>),
    ChatResumePreparedWithQueue {
        source: TerminalId,
        queued: Option<ExitedQueuePage>,
        prepared: Result<crate::chat::Session, ProtocolError>,
    },
    ChatQueueRecipientScope {
        source: TerminalId,
        account_scope: Option<[u8; 32]>,
    },
    ChatExitedQueuePage {
        source: TerminalId,
        page: ExitedQueuePage,
    },
    ChatExitedQueue {
        source: TerminalId,
        queued: Option<ExitedQueuePage>,
    },
    /// The answer to [`ClientRequest::WatchDeviceStats`]: the latest reading,
    /// or none while the first is still being taken.
    DeviceStats {
        revision: u64,
        stats: Option<crate::device_stats::DeviceStats>,
    },
    /// The current count and the endpoints, if requested.
    MobileBridges {
        count: usize,
        endpoints: Vec<MobileBridgeEndpoints>,
    },
    ChatCloseOutcome(ChatCloseOutcome),
    ChatListedPage(ChatInventoryPage),
    TerminalLineage(TerminalLineageEvidence),
    TerminalIdsReserved(Vec<TerminalId>),
    Browser(crate::browser_agent::Reply),
    DaemonStatus(DaemonStatus),
    Command(crate::commands::Response),
    Candidates(Box<crate::candidates::Response>),
    /// Retired with [`ClientRequest::RetiredPermissionReviewer`]; never
    /// sent. It holds the response position so later responses keep their
    /// tags.
    #[serde(rename = "PermissionReviewer")]
    RetiredPermissionReviewer,
    ChatLocalDraftReplaced(TerminalId),
    /// The reply to `Rename`.
    Renamed(crate::workspace_model::Renamed),
}

/// Part of the immutable inventory captured by the first ChatList request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatInventoryPage {
    pub receipt: uuid::Uuid,
    pub offset: u32,
    pub sessions: Vec<crate::chat::Session>,
    pub complete: bool,
}

impl ChatInventoryPage {
    /// Collect the snapshot over the same authenticated connection. Offsets
    /// preserve the original list's order, including any ambiguous identities
    /// its consumers need to detect.
    pub fn collect<E>(
        mut request: impl FnMut(ClientRequest) -> Result<ServerResponse, E>,
        invalid: impl Fn(&'static str) -> E,
    ) -> Result<Vec<crate::chat::Session>, E> {
        let mut page = match request(ClientRequest::ChatList)? {
            ServerResponse::ChatListed { sessions } => return Ok(sessions),
            ServerResponse::ChatListedPage(page) => page,
            _ => return Err(invalid("The daemon did not return a chat inventory")),
        };
        let receipt = page.receipt;
        let mut sessions = Vec::new();
        let mut encoded_bytes = 0;
        loop {
            if receipt.is_nil()
                || page.receipt != receipt
                || page.offset as usize != sessions.len()
                || (page.sessions.is_empty() && !page.complete)
            {
                return Err(invalid(
                    "The daemon returned an invalid chat inventory page",
                ));
            }
            for session in &page.sessions {
                encoded_bytes += postcard::experimental::serialized_size(session)
                    .map_err(|_| invalid("Could not measure the chat inventory page"))?;
            }
            if encoded_bytes > MAX_CHAT_INVENTORY_BYTES {
                return Err(invalid("The chat inventory exceeds the listing size limit"));
            }
            sessions.extend(page.sessions);
            if page.complete {
                return Ok(sessions);
            }
            page = match request(ClientRequest::ChatListPage {
                receipt,
                offset: sessions.len() as u32,
            })? {
                ServerResponse::ChatListedPage(page) => page,
                _ => return Err(invalid("The daemon did not continue the chat inventory")),
            };
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatCloseOutcome {
    Missing,
    Pending,
    Finished(Result<(), String>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitedQueuePage {
    pub receipt: uuid::Uuid,
    pub total: u32,
    pub offset: u32,
    pub bytes: Vec<u8>,
}

/// One exact transfer, validated before its payload can reach a surface.
pub(crate) struct ExitedQueueCollector {
    source: TerminalId,
    receipt: uuid::Uuid,
    total: usize,
    bytes: Vec<u8>,
}

impl ExitedQueueCollector {
    pub(crate) fn start(source: TerminalId, first: ExitedQueuePage) -> Result<Self, ()> {
        let total = first.total as usize;
        if first.receipt.is_nil() || total == 0 || total > MAX_EXITED_QUEUE_BYTES {
            return Err(());
        }
        let mut collector = Self {
            source,
            receipt: first.receipt,
            total,
            bytes: Vec::new(),
        };
        collector.append(source, first)?;
        Ok(collector)
    }

    pub(crate) fn append(&mut self, source: TerminalId, page: ExitedQueuePage) -> Result<(), ()> {
        if source != self.source
            || page.receipt != self.receipt
            || page.total as usize != self.total
            || page.offset as usize != self.bytes.len()
            || self.bytes.len() == self.total
            || page.bytes.len() != (self.total - self.bytes.len()).min(EXITED_QUEUE_PAGE_BYTES)
        {
            return Err(());
        }
        if self.bytes.is_empty() {
            self.bytes.try_reserve_exact(self.total).map_err(|_| ())?;
        }
        self.bytes.extend(page.bytes);
        Ok(())
    }

    pub(crate) fn next_request(&self) -> Option<ClientRequest> {
        (self.bytes.len() < self.total).then_some(ClientRequest::ChatReadExitedQueuePage {
            source: self.source,
            receipt: self.receipt,
            offset: self.bytes.len() as u32,
        })
    }

    pub(crate) fn finish(self) -> Result<crate::chat::ExitedQueue, ()> {
        if self.bytes.len() != self.total {
            return Err(());
        }
        let (queue, trailing): (crate::chat::ExitedQueue, _) =
            postcard::take_from_bytes(&self.bytes).map_err(|_| ())?;
        if trailing.is_empty() && queue.messages.len() <= crate::chat::QueuedMessage::LIMIT {
            return Ok(queue);
        }
        Err(())
    }
}

/// Assemble one immutable queue before handing it to a caller.
pub(crate) fn collect_exited_queue<E>(
    source: TerminalId,
    first: ExitedQueuePage,
    mut read: impl FnMut(ClientRequest) -> Result<ServerResponse, E>,
    invalid: impl Fn() -> E,
) -> Result<crate::chat::ExitedQueue, E> {
    let mut collector = ExitedQueueCollector::start(source, first).map_err(|()| invalid())?;
    while let Some(request) = collector.next_request() {
        match read(request)? {
            ServerResponse::ChatExitedQueuePage { source, page } => {
                collector.append(source, page).map_err(|()| invalid())?;
            }
            _ => return Err(invalid()),
        }
    }
    collector.finish().map_err(|()| invalid())
}

/// The daemon's startup recovery, as [`ClientRequest::StartupState`] reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupState {
    /// Startup finished; ordinary requests are admitted.
    Ready,
    /// Adopted original owners whose startup outcome is still pending.
    Restoring { awaiting: u64 },
    /// Startup failed and kept original ownership. This does not resolve by
    /// waiting: only inspection and explicit Close are admitted.
    Retained { detail: String },
}

/// Whether ordinary exit is underway or retained after failed owner cleanup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownState {
    Running,
    Draining,
    CleanupFailed { failed_attempts: u8 },
}

/// A read-only snapshot of the serving daemon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub version: String,
    pub startup: StartupState,
    /// Absent for an older source observed through the legacy status requests.
    pub shutdown: Option<ShutdownState>,
}

/// Maximum compact inventory rows in one capacity response.
pub const MAX_CHAT_CAPACITY_ROWS: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatCapacity {
    /// Distinct admission slots; recovery can reserve an already resident ID.
    pub used: u32,
    /// Residents that hold a slot. Read-only history readers, and writers
    /// whose provider stopped with nothing unsettled, are listed in
    /// `residents` but hold none.
    pub resident: u32,
    pub spawning: u32,
    pub limit: u32,
    pub residents: Vec<ChatCapacityResident>,
    pub omitted_residents: u32,
}

/// Cheap resident inventory; eligibility still requires a per-ID inspection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatCapacityResident {
    pub chat_id: TerminalId,
    pub provider: crate::agent::Provider,
    pub status: String,
    /// None means verification is still required, never permission to release.
    pub release_blocked: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatReleaseProof {
    pub session: crate::chat::Session,
    pub execution_instance: uuid::Uuid,
    pub generation: u64,
}

/// One process, as it was when it was listed: a PID, and the start time
/// that tells it apart from a later process given the same PID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProcessStart {
    pub pid: i32,
    /// Clock ticks after boot, as `/proc/<pid>/stat` gives it.
    pub start: u64,
}

/// A process that still runs for a conversation whose Cagents helper died.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LostProcess {
    pub process: ProcessStart,
    /// The executable's short name, as `ps` shows it.
    pub name: String,
    /// Its command line, shortened; empty when it shows none.
    pub command: String,
    /// Whether it is proved to be the conversation's, so that Cagents may
    /// end it. One that isn't is only named, and still holds the Close.
    pub proved: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatReleaseInspection {
    pub proof: ChatReleaseProof,
    pub release_blocked: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TerminalCloseResult {
    Closed,
    Active,
    Unknown(String),
}

pub const SHUTDOWN_VERSION: u16 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShutdownOperation {
    Preflight,
    Stop {
        require_empty: bool,
        expected_generation: Option<u64>,
    },
    Confirm {
        capability: ShutdownCapability,
    },
}

/// A short-lived, daemon-bound authority for precisely one observed inventory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownCapability {
    pub proof: HostSessionProof,
    pub token: String,
    pub inventory_generation: u64,
    pub live_terminals: u64,
    pub background_subagents: u64,
    /// Exact running background tasks, independent of transcript tokens.
    pub background_identity: String,
    pub expires_at_unix_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownPreflight {
    pub capability: ShutdownCapability,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownOutcome {
    Accepted {
        live_terminals_before: u64,
        termination_requested: bool,
    },
    /// The caller asked for an empty daemon and the daemon is not empty.
    EmptyRequired {
        current_count: u64,
    },
    InventoryChanged {
        current_count: u64,
    },
    Expired,
    DaemonRestarted,
    InvalidCapability,
    AlreadyShuttingDown,
    /// Native chats still own work, so an unconditional stop was refused: the
    /// operator has to observe the inventory and re-issue through the
    /// preflight/confirm capability. Appended last, so the postcard variant
    /// index of every variant above is unchanged.
    ConfirmationRequired {
        current_count: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovedAccount {
    pub provider: crate::agent::Provider,
    pub key: uuid::Uuid,
    /// The daemon found a kept home eligible for a sign-in check.
    pub restorable_home: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ProtocolError {
    pub code: ProtocolErrorCode,
    pub message: String,
    pub retryable: bool,
}

impl Serialize for ProtocolError {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        // Carried CLIs know Internal for transient daemon contention. Preserve
        // the diagnostic and retryability without sending a new enum variant.
        let code = match self.code {
            ProtocolErrorCode::StoreBusy
                if peer_encoding::encoding_before(peer_encoding::STORE_BUSY_ERROR) =>
            {
                ProtocolErrorCode::Internal
            }
            // Which refusal it was is in the message; what an older client
            // loses is only the proof that nothing changed.
            ProtocolErrorCode::NotAdmitted
                if peer_encoding::encoding_before(peer_encoding::NOT_ADMITTED_ERROR) =>
            {
                ProtocolErrorCode::InvalidRequest
            }
            code if peer_encoding::encoding_before(failure::TYPED_REFUSALS) => code.legacy_code(),
            code @ ProtocolErrorCode::AccountSwitchSourceClosed
                if peer_encoding::encoding_before(failure::ACCOUNT_SWITCH_SOURCE_CLOSED) =>
            {
                code.legacy_code()
            }
            code @ ProtocolErrorCode::TerminalHandoffSourceClosed
                if peer_encoding::encoding_before(failure::TERMINAL_HANDOFF_SOURCE_CLOSED) =>
            {
                code.legacy_code()
            }
            code @ ProtocolErrorCode::ManagedAccountRemoved(_)
                if peer_encoding::encoding_before(failure::MANAGED_ACCOUNT_REMOVED) =>
            {
                code.legacy_code()
            }
            code => code,
        };
        let mut error = serializer.serialize_struct("ProtocolError", 3)?;
        error.serialize_field("code", &code)?;
        error.serialize_field("message", &self.message)?;
        error.serialize_field("retryable", &self.retryable)?;
        error.end()
    }
}

impl ProtocolError {
    pub fn new(code: ProtocolErrorCode, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
        }
    }

    /// The same refusal, marked as one that came before the request changed
    /// anything ([`ProtocolErrorCode::NotAdmitted`]). Its sentence and
    /// retryability are kept.
    pub fn not_admitted(self) -> Self {
        Self {
            code: ProtocolErrorCode::NotAdmitted,
            ..self
        }
    }

    pub fn failure_class(&self) -> FailureClass {
        FailureClass::new(self.code, self.retryable)
    }

    /// The exclusive request timed out before admission and can be sent again.
    pub fn is_daemon_busy(&self) -> bool {
        self.failure_class().is_daemon_busy()
    }

    pub fn daemon_busy() -> Self {
        Self::new(ProtocolErrorCode::DaemonBusy, DAEMON_BUSY, true)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolErrorCode {
    AccountRemoved,
    UnsupportedVersion,
    HandshakeRequired,
    AlreadyConnected,
    ProofMismatch,
    InvalidRequest,
    TerminalNotFound,
    TerminalAlreadyExists,
    TerminalUnavailable,
    QueueFull,
    PermissionDenied,
    Internal,
    ViewConflict,
    ChatCapacity,
    StoreBusy,
    /// The request was refused before it changed anything, for the reason
    /// its message gives.
    /// Postcard encodes variant positions, so append new codes below.
    NotAdmitted,
    DaemonBusy,
    AccountRegistryBusy,
    AccountLifecycleBusy,
    StartupRecoveryHeld,
    UpdateRestartStopped,
    UnprovenChatOwner,
    TerminalInputWorkerClosed,
    TerminalOutputCompleted,
    TerminalCloseSourceConflict,
    TerminalCloseSourceAbsent,
    DaemonShutdownCommitted,
    /// A switch stopped its original actor, then failed to publish history
    /// before starting the alternate account.
    AccountSwitchSourceClosed,
    /// Terminal handoff proved the chat stopped and left it available for
    /// explicit exact resume.
    TerminalHandoffSourceClosed,
    /// An unlisted managed account and whether its home can be restored.
    ManagedAccountRemoved(RemovedAccount),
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
            postcard::to_io(&(sources, relaunches), Sha256::new())
        })?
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

/// A terminal repaint on the wire.
///
/// `VisualResources::capture` already rebuilds only the rows Ghostty marked
/// dirty and reuses the `Arc<RowSnapshot>` of every clean row, so a cursor
/// blink or a single appended line changes one row out of fifty. Sending the
/// whole grid discarded that knowledge and made every repaint cost the full
/// grid; `content` preserves it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSnapshot {
    pub generation: u64,
    pub activity: Option<TerminalOutputActivity>,
    pub columns: u16,
    pub rows: u16,
    pub foreground: WireRgb,
    pub background: WireRgb,
    pub cursor: Option<WireCursorSnapshot>,
    pub scroll: ScrollSnapshot,
    pub content: SnapshotContent,
    pub detached: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SnapshotContent {
    /// Every row, self-contained. Always valid to apply.
    Full { lines: Vec<WireRowSnapshot> },
    /// Only the rows that differ from `base_generation`. The receiver must hold
    /// exactly that generation, at these dimensions, or ask for a full repaint.
    Delta {
        base_generation: u64,
        rows: Vec<WireRowDelta>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRowDelta {
    pub index: u16,
    pub row: WireRowSnapshot,
}

impl TerminalSnapshot {
    /// Builds a full repaint from an owned capture.
    pub fn full(value: &RenderSnapshot) -> Self {
        Self {
            generation: value.generation,
            activity: value.activity,
            columns: value.columns,
            rows: value.rows,
            foreground: value.foreground.into(),
            background: value.background.into(),
            cursor: value.cursor.map(Into::into),
            scroll: value.scroll,
            content: SnapshotContent::Full {
                lines: value
                    .lines
                    .iter()
                    .map(|row| WireRowSnapshot::from(row.as_ref()))
                    .collect(),
            },
            detached: value.detached,
        }
    }

    /// Builds the smallest repaint that carries `value` to a receiver already
    /// holding `base`, falling back to a full repaint when a delta cannot
    /// describe the change.
    ///
    /// Row identity is compared by pointer: `capture` hands back the very same
    /// `Arc` for a row it did not rebuild, so this diff is a pointer scan over
    /// the row list rather than a cell comparison.
    pub fn diff(value: &RenderSnapshot, base: &RenderSnapshot) -> Self {
        if value.detached
            || base.detached
            || base.columns != value.columns
            || base.rows != value.rows
            || base.lines.len() != value.lines.len()
        {
            return Self::full(value);
        }

        let rows = value
            .lines
            .iter()
            .zip(base.lines.iter())
            .enumerate()
            .filter(|(_, (next, previous))| !Arc::ptr_eq(next, previous))
            .map(|(index, (next, _))| WireRowDelta {
                index: index as u16,
                row: WireRowSnapshot::from(next.as_ref()),
            })
            .collect::<Vec<_>>();

        Self {
            generation: value.generation,
            activity: value.activity,
            columns: value.columns,
            rows: value.rows,
            foreground: value.foreground.into(),
            background: value.background.into(),
            cursor: value.cursor.map(Into::into),
            scroll: value.scroll,
            content: SnapshotContent::Delta {
                base_generation: base.generation,
                rows,
            },
            detached: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRgb {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

impl From<Rgb> for WireRgb {
    fn from(value: Rgb) -> Self {
        Self {
            red: value.red,
            green: value.green,
            blue: value.blue,
        }
    }
}

impl From<WireRgb> for Rgb {
    fn from(value: WireRgb) -> Self {
        Self {
            red: value.red,
            green: value.green,
            blue: value.blue,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCursorSnapshot {
    pub column: u16,
    pub row: u16,
    pub shape: WireCursorShape,
    pub color: WireRgb,
    pub visible: bool,
    pub blinking: bool,
}

impl From<CursorSnapshot> for WireCursorSnapshot {
    fn from(value: CursorSnapshot) -> Self {
        Self {
            column: value.column,
            row: value.row,
            shape: value.shape.into(),
            color: value.color.into(),
            visible: value.visible,
            blinking: value.blinking,
        }
    }
}

impl From<WireCursorSnapshot> for CursorSnapshot {
    fn from(value: WireCursorSnapshot) -> Self {
        Self {
            column: value.column,
            row: value.row,
            shape: value.shape.into(),
            color: value.color.into(),
            visible: value.visible,
            blinking: value.blinking,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireCursorShape {
    Bar,
    Block,
    Underline,
    HollowBlock,
}

impl From<CursorShape> for WireCursorShape {
    fn from(value: CursorShape) -> Self {
        match value {
            CursorShape::Bar => Self::Bar,
            CursorShape::Block => Self::Block,
            CursorShape::Underline => Self::Underline,
            CursorShape::HollowBlock => Self::HollowBlock,
        }
    }
}

impl From<WireCursorShape> for CursorShape {
    fn from(value: WireCursorShape) -> Self {
        match value {
            WireCursorShape::Bar => Self::Bar,
            WireCursorShape::Block => Self::Block,
            WireCursorShape::Underline => Self::Underline,
            WireCursorShape::HollowBlock => Self::HollowBlock,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRowSnapshot {
    pub cells: Vec<WireCellSnapshot>,
    pub wrapped: bool,
    pub hyperlinks: Vec<crate::terminal::snapshot::HyperlinkSpan>,
}

impl From<&RowSnapshot> for WireRowSnapshot {
    fn from(value: &RowSnapshot) -> Self {
        Self {
            wrapped: value.wrapped,
            hyperlinks: value.hyperlinks.clone(),
            cells: value.cells.iter().map(Into::into).collect(),
        }
    }
}

impl From<WireRowSnapshot> for RowSnapshot {
    fn from(value: WireRowSnapshot) -> Self {
        Self {
            wrapped: value.wrapped,
            hyperlinks: value.hyperlinks,
            cells: value.cells.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCellSnapshot {
    pub text: CellText,
    pub foreground: WireRgb,
    pub background: WireRgb,
    pub style: WireCellStyle,
    pub selected: bool,
}

impl From<&CellSnapshot> for WireCellSnapshot {
    fn from(value: &CellSnapshot) -> Self {
        Self {
            text: value.text.clone(),
            foreground: value.foreground.into(),
            background: value.background.into(),
            style: value.style.into(),
            selected: value.selected,
        }
    }
}

impl From<WireCellSnapshot> for CellSnapshot {
    fn from(value: WireCellSnapshot) -> Self {
        Self {
            text: value.text,
            foreground: value.foreground.into(),
            background: value.background.into(),
            style: value.style.into(),
            selected: value.selected,
        }
    }
}

bitflags::bitflags! {
    /// The boolean half of a cell's style, packed so that a cell costs two
    /// wire bytes instead of nine and so that comparing two cells' styles —
    /// which the renderer does for every column to build text runs — is a
    /// single integer compare.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct WireStyleFlags: u8 {
        const BOLD = 1 << 0;
        const ITALIC = 1 << 1;
        const FAINT = 1 << 2;
        const BLINK = 1 << 3;
        const INVISIBLE = 1 << 4;
        const STRIKETHROUGH = 1 << 5;
        const OVERLINE = 1 << 6;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCellStyle {
    pub flags: WireStyleFlags,
    pub underline: WireUnderline,
}

impl From<CellStyle> for WireCellStyle {
    fn from(value: CellStyle) -> Self {
        let mut flags = WireStyleFlags::empty();
        flags.set(WireStyleFlags::BOLD, value.bold);
        flags.set(WireStyleFlags::ITALIC, value.italic);
        flags.set(WireStyleFlags::FAINT, value.faint);
        flags.set(WireStyleFlags::BLINK, value.blink);
        flags.set(WireStyleFlags::INVISIBLE, value.invisible);
        flags.set(WireStyleFlags::STRIKETHROUGH, value.strikethrough);
        flags.set(WireStyleFlags::OVERLINE, value.overline);
        Self {
            flags,
            underline: value.underline.into(),
        }
    }
}

impl From<WireCellStyle> for CellStyle {
    fn from(value: WireCellStyle) -> Self {
        Self {
            bold: value.flags.contains(WireStyleFlags::BOLD),
            italic: value.flags.contains(WireStyleFlags::ITALIC),
            faint: value.flags.contains(WireStyleFlags::FAINT),
            blink: value.flags.contains(WireStyleFlags::BLINK),
            invisible: value.flags.contains(WireStyleFlags::INVISIBLE),
            strikethrough: value.flags.contains(WireStyleFlags::STRIKETHROUGH),
            overline: value.flags.contains(WireStyleFlags::OVERLINE),
            underline: value.underline.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireUnderline {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

impl From<Underline> for WireUnderline {
    fn from(value: Underline) -> Self {
        match value {
            Underline::None => Self::None,
            Underline::Single => Self::Single,
            Underline::Double => Self::Double,
            Underline::Curly => Self::Curly,
            Underline::Dotted => Self::Dotted,
            Underline::Dashed => Self::Dashed,
        }
    }
}

impl From<WireUnderline> for Underline {
    fn from(value: WireUnderline) -> Self {
        match value {
            WireUnderline::None => Self::None,
            WireUnderline::Single => Self::Single,
            WireUnderline::Double => Self::Double,
            WireUnderline::Curly => Self::Curly,
            WireUnderline::Dotted => Self::Dotted,
            WireUnderline::Dashed => Self::Dashed,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireTerminalEvent {
    TitleChanged {
        title: String,
    },
    ResumeHintChanged {
        hint: Option<String>,
    },
    Bell,
    Exited {
        exit_code: u32,
        signal: Option<String>,
        #[serde(default)]
        intentional: bool,
    },
    Error {
        operation: String,
        message: String,
    },
    AgentActivityChanged {
        #[serde(serialize_with = "crate::agent::absent_where_unknown")]
        activity: Option<crate::agent::Activity>,
    },
    Completed {
        exit_code: u32,
        signal: Option<String>,
        intentional: bool,
    },
    ConversationTitleChanged {
        title: String,
    },
    WorkingDirectoryChanged {
        path: std::path::PathBuf,
    },
    ClipboardText {
        request: uuid::Uuid,
        text: String,
    },
    SearchResults {
        request: u64,
        query: String,
        matches: Vec<crate::terminal::SearchMatch>,
        truncated: bool,
    },
    InputNotice {
        operation: String,
        message: String,
    },
    ClipboardError {
        request: uuid::Uuid,
        message: String,
    },
}

impl WireTerminalEvent {
    fn serialize_for_peer<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Self::ClipboardError { message, .. } = self
            && encoding_before(TERMINAL_COPY_ERRORS)
        {
            return Self::Error {
                operation: "copy terminal selection".into(),
                message: message.clone(),
            }
            .serialize(serializer);
        }
        self.serialize(serializer)
    }
}

impl From<TerminalEvent> for WireTerminalEvent {
    fn from(value: TerminalEvent) -> Self {
        match value {
            TerminalEvent::TitleChanged(title) => Self::TitleChanged { title },
            TerminalEvent::ClipboardText { request, result } => match result {
                Ok(text) => Self::ClipboardText { request, text },
                Err(message) => Self::ClipboardError { request, message },
            },
            TerminalEvent::SearchResults {
                request,
                query,
                matches,
                truncated,
                ..
            } => Self::SearchResults {
                request,
                query,
                matches,
                truncated,
            },
            TerminalEvent::WorkingDirectoryChanged(path) => Self::WorkingDirectoryChanged { path },
            TerminalEvent::ConversationTitleChanged(title) => {
                Self::ConversationTitleChanged { title }
            }
            TerminalEvent::Completed {
                exit_code,
                signal,
                intentional,
            } => Self::Completed {
                exit_code,
                signal,
                intentional,
            },
            #[cfg(feature = "host")]
            TerminalEvent::CompletedWithoutStatus => Self::Error {
                operation: "wait for child".into(),
                message: "the terminal's holder ended before it reported the exit status".into(),
            },
            TerminalEvent::ResumeHintChanged(hint) => Self::ResumeHintChanged { hint },
            TerminalEvent::AgentActivityChanged(activity) => {
                Self::AgentActivityChanged { activity }
            }
            TerminalEvent::Bell => Self::Bell,
            TerminalEvent::InputNotice { operation, message } => Self::InputNotice {
                operation: operation.to_owned(),
                message,
            },
            TerminalEvent::Exited {
                exit_code,
                signal,
                intentional,
            } => Self::Exited {
                exit_code,
                signal,
                intentional,
            },
            // InputRejected is client-local. If serialized by a future caller,
            // preserve the conservative existing wire Error semantics; a bare
            // wire event must never issue trusted nonfatal admission evidence.
            TerminalEvent::Error { operation, message }
            | TerminalEvent::InputRejected { operation, message } => Self::Error {
                operation: operation.to_owned(),
                message,
            },
        }
    }
}

impl From<WireTerminalEvent> for TerminalEvent {
    fn from(value: WireTerminalEvent) -> Self {
        match value {
            WireTerminalEvent::TitleChanged { title } => Self::TitleChanged(title),
            WireTerminalEvent::ClipboardText { request, text } => Self::ClipboardText {
                request,
                result: Ok(text),
            },
            WireTerminalEvent::ClipboardError { request, message } => Self::ClipboardText {
                request,
                result: Err(message),
            },
            WireTerminalEvent::SearchResults {
                request,
                query,
                matches,
                truncated,
            } => Self::SearchResults {
                owner: None,
                request,
                query,
                matches,
                truncated,
            },
            WireTerminalEvent::WorkingDirectoryChanged { path } => {
                Self::WorkingDirectoryChanged(path)
            }
            WireTerminalEvent::ConversationTitleChanged { title } => {
                Self::ConversationTitleChanged(title)
            }
            WireTerminalEvent::Completed {
                exit_code,
                signal,
                intentional,
            } => Self::Completed {
                exit_code,
                signal,
                intentional,
            },
            WireTerminalEvent::ResumeHintChanged { hint } => Self::ResumeHintChanged(hint),
            WireTerminalEvent::AgentActivityChanged { activity } => {
                Self::AgentActivityChanged(activity)
            }
            WireTerminalEvent::Bell => Self::Bell,
            WireTerminalEvent::InputNotice { operation, message } => Self::InputNotice {
                operation: match operation.as_str() {
                    "cancel terminal input" => "cancel terminal input",
                    "write terminal input" => "write terminal input",
                    "write encoded key" => "write encoded key",
                    "write terminal paste" => "write terminal paste",
                    "write encoded mouse event" => "write encoded mouse event",
                    "write terminal response" => "write terminal response",
                    "interrupt terminal" => "interrupt terminal",
                    _ => "terminal input",
                },
                message,
            },
            WireTerminalEvent::Exited {
                exit_code,
                signal,
                intentional,
            } => Self::Exited {
                exit_code,
                signal,
                intentional,
            },
            WireTerminalEvent::Error { operation, message } => Self::Error {
                operation: match operation.as_str() {
                    "read PTY" => "read PTY",
                    "write terminal input" => "write terminal input",
                    "encode key" => "encode key",
                    "encode mouse" => "encode mouse",
                    "resize terminal" => "resize terminal",
                    "wait for child" => "wait for child",
                    "terminate child" => "terminate child",
                    "reap child" => "reap child",
                    "write transcript" => "write transcript",
                    "search terminal" => "search terminal",
                    "retain completed terminal history" => "retain completed terminal history",
                    "retain completed terminal screen" => "retain completed terminal screen",
                    "review completed terminal" => "review completed terminal",
                    _ => "remote terminal",
                },
                message,
            },
        }
    }
}

#[derive(Debug, Error)]
pub enum FrameError {
    #[error("I/O error while transferring IPC frame: {0}")]
    Io(#[from] io::Error),
    #[error("IPC frame length {actual} is outside 1..={maximum}")]
    InvalidLength { actual: usize, maximum: usize },
    #[error("could not allocate {requested} bytes for an IPC frame")]
    Allocation { requested: usize },
    #[error("invalid IPC payload: {0}")]
    InvalidPayload(#[from] postcard::Error),
}

/// Frame scratch space owned by one long-lived connection.
///
/// The two hot loops — the daemon's per-client writer and the UI's per-terminal
/// reader — move one frame at a time, so a single buffer per connection removes
/// the per-frame allocate-and-zero-fill that the stateless helpers below still
/// perform for cold paths and tests. The buffer also lets a write emit its
/// length prefix and payload in one `write_all`.
pub struct FrameCodec {
    // Already initialized through the largest recent frame. Only the current
    // frame's declared length is read or decoded.
    read_buffer: Vec<u8>,
    write_buffer: Vec<u8>,
    prefix: [u8; LENGTH_PREFIX_BYTES],
    prefix_read: usize,
    payload_length: Option<usize>,
    payload_read: usize,
    maximum: usize,
    memory_id: u64,
    small_reads: u8,
    small_writes: u8,
}

// A codec moves from handshake into a reader thread. Pointer identity would
// leave a phantom owner at its former stack address in memory census traces.
fn next_memory_codec_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

// Normal interactive frames keep a reusable quarter-mebibyte allocation. A
// one-off transcript/image transfer must not permanently multiply its peak
// capacity across every attached chat. Eight consecutive frames at least four
// times smaller retire an outlier; interleaved snapshots/acknowledgements keep
// hot capacity. Hidden chat transports explicitly release their spare buffers.
const FRAME_REUSE_FLOOR: usize = 256 * 1024;

fn shrink_frame_buffer(buffer: &mut Vec<u8>) {
    buffer.truncate(FRAME_REUSE_FLOOR);
    buffer.shrink_to(FRAME_REUSE_FLOOR);
}

fn recycle_frame_buffer(buffer: &mut Vec<u8>, completed_bytes: usize, small_frames: &mut u8) {
    if buffer.capacity() > FRAME_REUSE_FLOOR.max(completed_bytes.saturating_mul(4)) {
        *small_frames = small_frames.saturating_add(1);
        if *small_frames >= 8 {
            shrink_frame_buffer(buffer);
            *small_frames = 0;
        }
    } else {
        *small_frames = 0;
    }
}

impl FrameCodec {
    pub fn new(maximum: usize) -> Self {
        Self {
            read_buffer: Vec::new(),
            write_buffer: Vec::new(),
            prefix: [0; LENGTH_PREFIX_BYTES],
            prefix_read: 0,
            payload_length: None,
            payload_read: 0,
            maximum,
            memory_id: next_memory_codec_id(),
            small_reads: 0,
            small_writes: 0,
        }
    }

    #[cfg(all(test, any(feature = "host", feature = "ui")))]
    pub(crate) fn buffer_capacities_for_test(&self) -> (usize, usize) {
        (self.read_buffer.capacity(), self.write_buffer.capacity())
    }

    /// Release outlier scratch when a connection becomes hidden or idle.
    /// A timed-out partial frame remains intact until it is decoded.
    pub fn release_spare(&mut self) {
        if self.payload_length.is_none() && self.prefix_read == 0 {
            shrink_frame_buffer(&mut self.read_buffer);
            self.small_reads = 0;
        }
        self.write_buffer.clear();
        self.write_buffer.shrink_to(FRAME_REUSE_FLOOR);
        self.small_writes = 0;
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "ipc", codec = self.memory_id,
            read_capacity = self.read_buffer.capacity(), write_capacity = self.write_buffer.capacity());
    }

    pub fn read<T: DeserializeOwned>(
        &mut self,
        reader: &mut impl Read,
    ) -> Result<Option<T>, FrameError> {
        self.read_decoding(reader, |payload| Ok(postcard::from_bytes(payload)?))
    }

    pub fn read_decoding<T>(
        &mut self,
        reader: &mut impl Read,
        decode: impl FnOnce(&[u8]) -> Result<T, FrameError>,
    ) -> Result<Option<T>, FrameError> {
        let length = if let Some(length) = self.payload_length {
            length
        } else {
            while self.prefix_read < LENGTH_PREFIX_BYTES {
                match reader.read(&mut self.prefix[self.prefix_read..]) {
                    Ok(0) if self.prefix_read == 0 => return Ok(None),
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "truncated IPC frame length",
                        )
                        .into());
                    }
                    Ok(read) => self.prefix_read += read,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error.into()),
                }
            }
            let length = u32::from_be_bytes(self.prefix) as usize;
            validate_frame_length(length, self.maximum)?;
            if self.read_buffer.len() < length {
                self.read_buffer
                    .try_reserve(length - self.read_buffer.len())
                    .map_err(|_| FrameError::Allocation { requested: length })?;
                self.read_buffer.resize(length, 0);
            }
            self.payload_length = Some(length);
            length
        };
        while self.payload_read < length {
            match reader.read(&mut self.read_buffer[self.payload_read..length]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated IPC frame payload",
                    )
                    .into());
                }
                Ok(read) => self.payload_read += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        let started =
            tracing::enabled!(target: "cagents::terminal_pipeline", tracing::Level::TRACE)
                .then(std::time::Instant::now);
        let value = decode(&self.read_buffer[..length]);
        self.prefix_read = 0;
        self.payload_length = None;
        self.payload_read = 0;
        if let Some(started) = started {
            tracing::trace!(target: "cagents::terminal_pipeline", stage = "ipc_decode", elapsed_ns = started.elapsed().as_nanos() as u64, bytes = length);
        }
        recycle_frame_buffer(&mut self.read_buffer, length, &mut self.small_reads);
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "ipc", codec = self.memory_id, read_capacity = self.read_buffer.capacity(), write_capacity = self.write_buffer.capacity());
        Ok(Some(value?))
    }

    /// Append an already encoded response after the ordinary envelope header.
    #[cfg(feature = "host")]
    pub fn write_encoded_response(
        &mut self,
        writer: &mut impl Write,
        version: u16,
        request_id: Option<u64>,
        proof: &HostSessionProof,
        response: &[u8],
    ) -> Result<(), FrameError> {
        // Response is the first ServerMessage variant. A unit enum emits only
        // its discriminant, leaving the response's bytes immediately after it.
        #[derive(Serialize)]
        enum MessagePrefix {
            Response,
        }
        encode_frame(
            &mut self.write_buffer,
            self.maximum,
            &(version, request_id, proof, MessagePrefix::Response),
        )?;
        let mut sink = CappedSink {
            buffer: &mut self.write_buffer,
            maximum: self.maximum,
            failure: None,
        };
        sink.write_all(response).map_err(FrameError::Io)?;
        let length = self.write_buffer.len() - LENGTH_PREFIX_BYTES;
        validate_frame_length(length, self.maximum)?;
        self.write_buffer[..LENGTH_PREFIX_BYTES].copy_from_slice(&(length as u32).to_be_bytes());
        writer.write_all(&self.write_buffer)?;
        writer.flush()?;
        self.write_buffer.clear();
        recycle_frame_buffer(&mut self.write_buffer, length, &mut self.small_writes);
        Ok(())
    }

    pub fn write<T: Serialize>(
        &mut self,
        writer: &mut impl Write,
        value: &T,
    ) -> Result<(), FrameError> {
        let started =
            tracing::enabled!(target: "cagents::terminal_pipeline", tracing::Level::TRACE)
                .then(std::time::Instant::now);
        let payload_length = encode_frame(&mut self.write_buffer, self.maximum, value)?;
        self.write_buffer[..LENGTH_PREFIX_BYTES]
            .copy_from_slice(&(payload_length as u32).to_be_bytes());
        if let Some(started) = started {
            tracing::trace!(target: "cagents::terminal_pipeline", stage = "ipc_encode", elapsed_ns = started.elapsed().as_nanos() as u64, bytes = payload_length);
        }
        writer.write_all(&self.write_buffer)?;
        writer.flush()?;
        self.write_buffer.clear();
        recycle_frame_buffer(
            &mut self.write_buffer,
            payload_length,
            &mut self.small_writes,
        );
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "ipc", codec = self.memory_id, read_capacity = self.read_buffer.capacity(), write_capacity = self.write_buffer.capacity());
        Ok(())
    }

    /// Writes a frame prepared by a daemon publication writer.
    #[cfg(feature = "host")]
    pub fn write_preframed(
        &mut self,
        writer: &mut impl Write,
        frame: &EncodedFrame,
    ) -> Result<(), FrameError> {
        let length = frame.0.len() - LENGTH_PREFIX_BYTES;
        validate_frame_length(length, self.maximum)?;
        writer.write_all(&frame.0)?;
        writer.flush()?;
        recycle_frame_buffer(&mut self.write_buffer, length, &mut self.small_writes);
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "ipc", codec = self.memory_id, read_capacity = self.read_buffer.capacity(), write_capacity = self.write_buffer.capacity());
        Ok(())
    }
}

impl Drop for FrameCodec {
    fn drop(&mut self) {
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "ipc", codec = self.memory_id,
            released = true, read_capacity = 0usize, write_capacity = 0usize);
    }
}

const LENGTH_PREFIX_BYTES: usize = 4;

/// An immutable postcard frame, including its validated length prefix.
#[cfg(feature = "host")]
#[derive(Debug)]
pub struct EncodedFrame(Vec<u8>);

#[cfg(feature = "host")]
impl EncodedFrame {
    pub fn new(value: &impl Serialize) -> Result<Self, FrameError> {
        let started =
            tracing::enabled!(target: "cagents::terminal_pipeline", tracing::Level::TRACE)
                .then(std::time::Instant::now);
        let mut bytes = Vec::new();
        let length = encode_frame(&mut bytes, MAX_FRAME_BYTES, value)?;
        bytes[..LENGTH_PREFIX_BYTES].copy_from_slice(&(length as u32).to_be_bytes());
        if let Some(started) = started {
            tracing::trace!(target: "cagents::terminal_pipeline", stage = "ipc_encode", elapsed_ns = started.elapsed().as_nanos() as u64, bytes = length);
        }
        Ok(Self(bytes))
    }
}

pub fn read_frame<T: DeserializeOwned>(reader: &mut impl Read) -> Result<Option<T>, FrameError> {
    read_frame_with_limit(reader, MAX_FRAME_BYTES)
}

pub fn read_frame_with_limit<T: DeserializeOwned>(
    reader: &mut impl Read,
    maximum: usize,
) -> Result<Option<T>, FrameError> {
    read_frame_decoding(reader, maximum, |payload| {
        Ok(postcard::from_bytes(payload)?)
    })
}

fn read_frame_decoding<T>(
    reader: &mut impl Read,
    maximum: usize,
    decode: impl FnOnce(&[u8]) -> Result<T, FrameError>,
) -> Result<Option<T>, FrameError> {
    let Some(length) = read_frame_length(reader)? else {
        return Ok(None);
    };
    validate_frame_length(length, maximum)?;
    let mut payload = Vec::new();
    payload
        .try_reserve_exact(length)
        .map_err(|_| FrameError::Allocation { requested: length })?;
    payload.resize(length, 0);
    reader.read_exact(&mut payload)?;
    decode(&payload).map(Some)
}

/// Reads the big-endian length prefix, returning `None` only for a clean
/// end-of-stream before any prefix byte arrived.
fn read_frame_length(reader: &mut impl Read) -> Result<Option<usize>, FrameError> {
    let mut prefix = [0u8; LENGTH_PREFIX_BYTES];
    let mut offset = 0;
    while offset < prefix.len() {
        match reader.read(&mut prefix[offset..]) {
            Ok(0) if offset == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated IPC frame length",
                )
                .into());
            }
            Ok(read) => offset += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Some(u32::from_be_bytes(prefix) as usize))
}

/// Serializes `value` into `buffer` after a reserved length prefix, enforcing
/// `maximum` on the payload, and returns the payload length.
///
/// The prefix is reserved up front so the caller can patch it in place and emit
/// the whole frame with one `write_all`. The cap is enforced by a capped
/// `io::Write` sink rather than after the fact, so a hostile or buggy payload
/// can never allocate past the limit.
fn encode_frame<T: Serialize>(
    buffer: &mut Vec<u8>,
    maximum: usize,
    value: &T,
) -> Result<usize, FrameError> {
    buffer.clear();
    buffer.extend_from_slice(&[0; LENGTH_PREFIX_BYTES]);
    let mut sink = CappedSink {
        buffer,
        maximum,
        failure: None,
    };
    if let Err(error) = postcard::to_io(value, &mut sink) {
        return Err(match sink.failure {
            Some(CappedSinkFailure::TooLarge { attempted }) => FrameError::InvalidLength {
                actual: attempted,
                maximum,
            },
            Some(CappedSinkFailure::Allocation { requested }) => {
                FrameError::Allocation { requested }
            }
            None => FrameError::InvalidPayload(error),
        });
    }
    let payload_length = buffer.len() - LENGTH_PREFIX_BYTES;
    validate_frame_length(payload_length, maximum)?;
    Ok(payload_length)
}

#[derive(Clone, Copy)]
enum CappedSinkFailure {
    TooLarge { attempted: usize },
    Allocation { requested: usize },
}

/// An `io::Write` sink that appends to a caller-owned buffer and refuses to
/// grow past `maximum` payload bytes.
struct CappedSink<'buffer> {
    buffer: &'buffer mut Vec<u8>,
    maximum: usize,
    failure: Option<CappedSinkFailure>,
}

impl Write for CappedSink<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let payload_length = self.buffer.len() - LENGTH_PREFIX_BYTES;
        let Some(required) = payload_length.checked_add(bytes.len()) else {
            self.failure = Some(CappedSinkFailure::TooLarge {
                attempted: usize::MAX,
            });
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "IPC frame length overflow",
            ));
        };
        if required > self.maximum {
            self.failure = Some(CappedSinkFailure::TooLarge {
                attempted: required,
            });
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "IPC frame exceeds its maximum length",
            ));
        }
        if self.buffer.try_reserve(bytes.len()).is_err() {
            self.failure = Some(CappedSinkFailure::Allocation {
                requested: required + LENGTH_PREFIX_BYTES,
            });
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                "could not allocate IPC frame",
            ));
        }
        self.buffer.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn write_frame<T: Serialize>(writer: &mut impl Write, value: &T) -> Result<(), FrameError> {
    let mut buffer = Vec::new();
    let payload_length = encode_frame(&mut buffer, MAX_FRAME_BYTES, value)?;
    buffer[..LENGTH_PREFIX_BYTES].copy_from_slice(&(payload_length as u32).to_be_bytes());
    writer.write_all(&buffer)?;
    writer.flush()?;
    Ok(())
}

fn validate_frame_length(length: usize, maximum: usize) -> Result<(), FrameError> {
    if length == 0 || length > maximum {
        return Err(FrameError::InvalidLength {
            actual: length,
            maximum,
        });
    }
    Ok(())
}

pub fn validate_proof(
    supplied: Option<&HostSessionProof>,
    current: &HostSessionProof,
) -> Result<(), ProtocolError> {
    match supplied {
        Some(supplied) if supplied == current => Ok(()),
        Some(_) => Err(ProtocolError::new(
            ProtocolErrorCode::ProofMismatch,
            "the request targets a different cagents daemon incarnation",
            false,
        )),
        None => Err(ProtocolError::new(
            ProtocolErrorCode::ProofMismatch,
            "a cagents daemon proof is required after the handshake",
            false,
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};

    use crate::model::{BootId, HostIncarnation, HostSessionId};

    use super::*;

    #[test]
    fn a_page_follows_only_when_it_ascends_past_the_last_and_only_the_final_one_is_empty() {
        let page = |ids: &[u128]| {
            ids.iter()
                .map(|&id| {
                    TerminalDescriptor::relaunchable(
                        TerminalId::from_uuid(uuid::Uuid::from_u128(id)),
                        LaunchRecipe {
                            program: "/bin/sh".into(),
                            arguments: Vec::new(),
                            working_directory: "/".into(),
                            environment: Default::default(),
                            unset_environment: Default::default(),
                        },
                        None,
                    )
                })
                .collect::<Vec<_>>()
        };
        let after = |id: u128| Some(TerminalId::from_uuid(uuid::Uuid::from_u128(id)));
        assert!(page_follows(None, &page(&[1, 2]), false));
        assert!(page_follows(after(2), &page(&[3]), false));
        assert!(page_follows(after(3), &page(&[]), true));
        assert!(page_follows(None, &page(&[]), true));
        // An empty page that is not the last never ends the listing.
        assert!(!page_follows(after(3), &page(&[]), false));
        // One that repeats or goes back past `after`.
        assert!(!page_follows(after(2), &page(&[2, 3]), true));
        assert!(!page_follows(after(2), &page(&[1]), true));
        // One out of order or repeating within itself.
        assert!(!page_follows(None, &page(&[2, 1]), true));
        assert!(!page_follows(None, &page(&[1, 1]), true));
    }

    #[test]
    fn scrollback_options_keep_legacy_json_and_positional_wire_bytes() {
        #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
        struct LegacyOptions {
            columns: u16,
            rows: u16,
            cell_width_px: u32,
            cell_height_px: u32,
            max_scrollback: usize,
            initially_visible: bool,
            theme: TerminalTheme,
        }
        for budget in [
            0,
            10_000,
            TerminalConfig::DEFAULT_SCROLLBACK_BYTES,
            TerminalConfig::MAX_SCROLLBACK_BYTES,
        ] {
            let legacy = LegacyOptions {
                columns: 80,
                rows: 24,
                cell_width_px: 9,
                cell_height_px: 18,
                max_scrollback: budget,
                initially_visible: true,
                theme: TerminalTheme::default(),
            };
            let decoded: TerminalSpawnOptions =
                serde_json::from_value(serde_json::to_value(&legacy).unwrap()).unwrap();
            assert_eq!(decoded.max_scrollback_bytes, budget);
            let mut old_frame = Vec::new();
            write_frame(&mut old_frame, &legacy).unwrap();
            let mut new_frame = Vec::new();
            write_frame(&mut new_frame, &decoded).unwrap();
            assert_eq!(old_frame, new_frame);
            assert_eq!(
                read_frame::<TerminalSpawnOptions>(&mut Cursor::new(&old_frame)).unwrap(),
                Some(decoded)
            );
            assert_eq!(
                read_frame::<LegacyOptions>(&mut Cursor::new(&new_frame)).unwrap(),
                Some(legacy)
            );
        }
        let options = TerminalSpawnOptions::from(TerminalConfig::default());
        assert_eq!(options.max_scrollback_bytes, 16 * 1024 * 1024);
        let mut duplicate = serde_json::to_value(options).unwrap();
        duplicate["max_scrollback"] = serde_json::json!(10_000);
        assert!(serde_json::from_value::<TerminalSpawnOptions>(duplicate).is_err());
    }

    #[test]
    fn retained_claude_snapshot_continuity_uses_the_matched_public_wire() {
        let response = ServerResponse::ChatSnapshot {
            chat_id: TerminalId::new(),
            snapshot: Some(crate::chat::Snapshot {
                native_continuity: crate::chat::NativeContinuity::RetainedClaudeActor {
                    protocol: 2,
                },
                ..Default::default()
            }),
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &response).unwrap();
        assert_eq!(
            read_frame::<ServerResponse>(&mut Cursor::new(bytes)).unwrap(),
            Some(response)
        );
        let mut legacy = serde_json::to_value(crate::chat::Snapshot::default()).unwrap();
        legacy.as_object_mut().unwrap().remove("native_continuity");
        let legacy: crate::chat::Snapshot = serde_json::from_value(legacy).unwrap();
        assert_eq!(
            legacy.native_continuity,
            crate::chat::NativeContinuity::ReconnectOnly
        );
    }

    #[test]
    fn frame_codec_sheds_oversized_capacity_after_small_frame_without_losing_reuse() {
        let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
        let large = "x".repeat(3 * 1024 * 1024);
        let mut frames = Vec::new();
        codec.write(&mut frames, &large).unwrap();
        assert!(codec.write_buffer.capacity() >= large.len());
        for _ in 0..8 {
            codec.write(&mut frames, &"small").unwrap();
        }
        assert!(codec.write_buffer.capacity() <= FRAME_REUSE_FLOOR);
        let reused = codec.write_buffer.capacity();
        codec.write(&mut Vec::new(), &"small").unwrap();
        assert_eq!(codec.write_buffer.capacity(), reused);
        let mut reader = Cursor::new(frames);
        assert_eq!(codec.read::<String>(&mut reader).unwrap(), Some(large));
        assert!(codec.read_buffer.capacity() >= 3 * 1024 * 1024);
        for _ in 0..8 {
            assert_eq!(
                codec.read::<String>(&mut reader).unwrap().as_deref(),
                Some("small")
            );
        }
        assert!(codec.read_buffer.capacity() <= FRAME_REUSE_FLOOR);
    }

    #[test]
    fn frame_codec_keeps_initialized_read_bytes_for_smaller_frames() {
        let mut frames = Vec::new();
        write_frame(&mut frames, &"first frame").unwrap();
        let initialized = frames.len() - LENGTH_PREFIX_BYTES;
        write_frame(&mut frames, &"short").unwrap();
        write_frame(&mut frames, &"third frame").unwrap();

        let mut reader = Cursor::new(frames);
        let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
        for expected in ["first frame", "short", "third frame"] {
            assert_eq!(
                codec.read::<String>(&mut reader).unwrap().as_deref(),
                Some(expected)
            );
            assert_eq!(codec.read_buffer.len(), initialized);
            codec.release_spare();
            assert_eq!(codec.read_buffer.len(), initialized);
        }
        assert_eq!(codec.read::<String>(&mut reader).unwrap(), None);
    }

    #[test]
    fn recoverable_input_notice_does_not_reclassify_error_or_admission_evidence() {
        let message = "Previously delivered input was preserved; unsent input was canceled.";
        let notice = TerminalEvent::InputNotice {
            operation: "cancel terminal input",
            message: message.into(),
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &WireTerminalEvent::from(notice.clone())).unwrap();
        let received = read_frame::<WireTerminalEvent>(&mut Cursor::new(bytes))
            .unwrap()
            .unwrap();
        assert_eq!(TerminalEvent::from(received), notice);

        // An old or genuine failure with identical text is still a failure.
        // Only the explicit event variant carries recoverable semantics.
        let error = TerminalEvent::from(WireTerminalEvent::Error {
            operation: "cancel terminal input".into(),
            message: message.into(),
        });
        assert!(matches!(error, TerminalEvent::Error { .. }));
        assert!(matches!(
            WireTerminalEvent::from(TerminalEvent::InputRejected {
                operation: "write terminal input",
                message: "local correlated refusal".into(),
            }),
            WireTerminalEvent::Error { .. }
        ));
        const { assert!(PROTOCOL_VERSION > 105) };
    }

    #[test]
    fn clipboard_replies_keep_their_request_on_the_matched_wire() {
        let request = uuid::Uuid::new_v4();
        let terminal_id = TerminalId::new();
        for version in [PROTOCOL_VERSION, CANDIDATE_LINE_PROTOCOL] {
            for result in [Ok("selection".into()), Err("selection unavailable".into())] {
                let reply = TerminalEvent::ClipboardText { request, result };
                let envelope = ServerEnvelope {
                    version,
                    request_id: None,
                    proof: proof("host", "boot", "incarnation"),
                    message: ServerMessage::Event {
                        terminal_id,
                        sequence: 3,
                        event: WireTerminalEvent::from(reply.clone()),
                    },
                };
                let mut bytes = Vec::new();
                write_frame(&mut bytes, &envelope).unwrap();
                let decoded = read_frame::<ServerEnvelope>(&mut Cursor::new(bytes))
                    .unwrap()
                    .unwrap();
                let ServerMessage::Event { event, .. } = decoded.message else {
                    panic!("expected a terminal event");
                };
                if version == CANDIDATE_LINE_PROTOCOL
                    && let TerminalEvent::ClipboardText {
                        result: Err(message),
                        ..
                    } = reply
                {
                    assert_eq!(
                        event,
                        WireTerminalEvent::Error {
                            operation: "copy terminal selection".into(),
                            message,
                        }
                    );
                } else {
                    assert_eq!(TerminalEvent::from(event), reply);
                }
            }
        }
    }

    #[test]
    fn worker_history_errors_keep_their_operation() {
        // The UI reports these as notices; "remote terminal" fails the pane.
        for operation in [
            "search terminal",
            "retain completed terminal history",
            "retain completed terminal screen",
            "review completed terminal",
        ] {
            let event = TerminalEvent::from(WireTerminalEvent::Error {
                operation: operation.into(),
                message: "refused".into(),
            });
            assert!(
                matches!(event, TerminalEvent::Error { operation: received, .. } if received == operation),
                "{operation}"
            );
        }
    }

    #[test]
    fn alternating_large_frames_and_acknowledgements_keep_hot_capacity_until_hidden() {
        let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
        let large = "x".repeat(3 * 1024 * 1024);
        codec.write(&mut Vec::new(), &large).unwrap();
        let hot = codec.write_buffer.capacity();
        for _ in 0..8 {
            codec.write(&mut Vec::new(), &"ack").unwrap();
            assert_eq!(codec.write_buffer.capacity(), hot);
            codec.write(&mut Vec::new(), &large).unwrap();
            assert_eq!(codec.write_buffer.capacity(), hot);
        }
        codec.release_spare();
        assert!(codec.write_buffer.capacity() <= FRAME_REUSE_FLOOR);
    }

    #[test]
    fn frame_codec_resumes_after_timeouts_inside_prefix_and_payload() {
        struct TimeoutReader {
            bytes: Vec<u8>,
            offset: usize,
            timeouts: Vec<usize>,
        }

        impl Read for TimeoutReader {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                if self.timeouts.first() == Some(&self.offset) {
                    self.timeouts.remove(0);
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                if self.offset == self.bytes.len() {
                    return Ok(0);
                }
                let next_timeout = self.timeouts.first().copied().unwrap_or(self.bytes.len());
                let length = output
                    .len()
                    .min(next_timeout - self.offset)
                    .min(self.bytes.len() - self.offset);
                output[..length].copy_from_slice(&self.bytes[self.offset..self.offset + length]);
                self.offset += length;
                Ok(length)
            }
        }

        let mut bytes = Vec::new();
        write_frame(&mut bytes, &"a split payload".to_owned()).unwrap();
        write_frame(&mut bytes, &"next frame".to_owned()).unwrap();
        let mut reader = TimeoutReader {
            bytes,
            offset: 0,
            timeouts: vec![2, LENGTH_PREFIX_BYTES + 2],
        };
        let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
        assert!(matches!(
            codec.read::<String>(&mut reader),
            Err(FrameError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock
        ));
        codec.release_spare();
        // A writer on the same connection must not overwrite a partial read.
        codec.write(&mut Vec::new(), &"outbound").unwrap();
        assert!(matches!(
            codec.read::<String>(&mut reader),
            Err(FrameError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock
        ));
        codec.release_spare();
        assert_eq!(
            codec.read::<String>(&mut reader).unwrap(),
            Some("a split payload".into())
        );
        assert_eq!(
            codec.read::<String>(&mut reader).unwrap(),
            Some("next frame".into())
        );
        assert_eq!(codec.read::<String>(&mut reader).unwrap(), None);
    }

    #[test]
    fn terminal_title_round_trips_through_every_descriptor_carrier() {
        for title in [
            None,
            Some(String::new()),
            Some("Native terminal 界".to_owned()),
        ] {
            let mut terminal = TerminalDescriptor::relaunchable(
                TerminalId::new(),
                LaunchRecipe {
                    program: "/bin/sh".into(),
                    arguments: vec![],
                    working_directory: "/fixture".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                None,
            );
            terminal.title = title.clone();
            let peer = proof("title-peer", "private-boot", "private-incarnation");
            for message in [
                ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: peer.clone(),
                        resumed: vec![terminal.clone()],
                    },
                },
                ServerMessage::Response {
                    response: ServerResponse::Listed {
                        terminals: vec![terminal.clone()],
                    },
                },
                ServerMessage::Response {
                    response: ServerResponse::Spawned {
                        terminal: terminal.clone(),
                    },
                },
                ServerMessage::Response {
                    response: ServerResponse::Attached {
                        terminal: terminal.clone(),
                    },
                },
                ServerMessage::TerminalCreated {
                    terminal: terminal.clone(),
                },
            ] {
                let envelope = ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(1),
                    proof: peer.clone(),
                    message,
                };
                let mut bytes = Vec::new();
                write_frame(&mut bytes, &envelope).unwrap();
                let decoded: ServerEnvelope = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
                assert_eq!(decoded, envelope);
            }
            let mut old_json = serde_json::to_value(&terminal).unwrap();
            old_json.as_object_mut().unwrap().remove("title");
            let decoded: TerminalDescriptor = serde_json::from_value(old_json).unwrap();
            assert_eq!(decoded.title, None, "only JSON omission has a default");
        }
    }

    #[test]
    fn terminal_recovery_origin_round_trips_in_framed_inventory() {
        for origin in [None, Some(TerminalId::new())] {
            let mut terminal = TerminalDescriptor::relaunchable(
                TerminalId::new(),
                LaunchRecipe::shell(PathBuf::from("/tmp")).unwrap(),
                None,
            );
            terminal.session.recovery_origin = origin;
            let message = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(1),
                proof: proof("session", "boot", "incarnation"),
                message: ServerMessage::Response {
                    response: ServerResponse::Listed {
                        terminals: vec![terminal],
                    },
                },
            };
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &message).unwrap();
            let decoded: ServerEnvelope = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
            assert_eq!(decoded, message);
        }
    }

    #[test]
    fn intentional_exit_provenance_survives_a_framed_daemon_event() {
        for intentional in [false, true] {
            let event = TerminalEvent::Exited {
                exit_code: 1,
                signal: Some("Killed".into()),
                intentional,
            };
            let message = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: None,
                proof: proof("session", "boot", "incarnation"),
                message: ServerMessage::Event {
                    terminal_id: TerminalId::new(),
                    sequence: 1,
                    event: event.clone().into(),
                },
            };
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &message).unwrap();
            let decoded: ServerEnvelope = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
            let ServerMessage::Event { event: decoded, .. } = decoded.message else {
                panic!("exit event changed kind");
            };
            assert_eq!(TerminalEvent::from(decoded), event);
        }
    }

    /// The daemon's writer serializes `ServerEnvelopeRef`, but every peer
    /// decodes `ServerEnvelope`. A field reorder or type change on either side
    /// would silently mis-decode, so pin that what one encodes the other
    /// decodes, rather than the shape.
    #[test]
    fn borrowed_envelope_encodes_identically() {
        let envelope = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(7),
            proof: proof("session", "boot", "incarnation"),
            message: ServerMessage::Redraw {
                terminal_id: TerminalId::new(),
                generation: 42,
            },
        };
        let mut owned = Vec::new();
        write_frame(&mut owned, &envelope).unwrap();
        let mut borrowed = Vec::new();
        write_frame(
            &mut borrowed,
            &ServerEnvelopeRef {
                version: envelope.version,
                request_id: envelope.request_id,
                proof: &envelope.proof,
                message: &envelope.message,
            },
        )
        .unwrap();
        assert_eq!(owned, borrowed);
        let decoded: ServerEnvelope = read_frame(&mut borrowed.as_slice()).unwrap().unwrap();
        assert_eq!(decoded, envelope);
    }

    #[test]
    fn an_envelope_for_an_older_client_encodes_its_message_for_it() {
        use crate::chat::*;
        let chat_id = TerminalId::new();
        let message = |status| ServerMessage::Response {
            response: ServerResponse::ChatFileChangePatches {
                chat_id,
                page: FileChangePage {
                    request_id: 8,
                    key: FileChangeKey {
                        source: FileChangeSource::Subagent {
                            id: "delegate".into(),
                        },
                        path: "a.rs".into(),
                    },
                    revision: 5,
                    patches: vec![FileChangePatch {
                        lines: crate::chat::LineOrigin::File,
                        ownership_unverified: false,
                        item_id: "edit".into(),
                        kind: ChangeKind::Updated,
                        status,
                        imported: false,
                        offset: 0,
                        total_bytes: 3,
                        diff: "+a\n".into(),
                    }],
                    next: None,
                    error: None,
                },
            },
        };
        let proof = proof("session", "boot", "incarnation");
        let encode = |version, message: &ServerMessage| {
            let mut bytes = Vec::new();
            write_frame(
                &mut bytes,
                &ServerEnvelopeRef {
                    version,
                    request_id: Some(7),
                    proof: &proof,
                    message,
                },
            )
            .unwrap();
            bytes
        };
        let ended = message(ToolStatus::Ended);
        let stopped = message(ToolStatus::Stopped);
        assert_eq!(
            encode(CANDIDATE_LINE_PROTOCOL, &ended),
            encode(CANDIDATE_LINE_PROTOCOL, &stopped)
        );
        assert_ne!(
            encode(PROTOCOL_VERSION, &ended),
            encode(PROTOCOL_VERSION, &stopped)
        );
        let waiting = message(ToolStatus::Waiting);
        let running = message(ToolStatus::Running);
        assert_eq!(
            encode(CANDIDATE_LINE_PROTOCOL, &waiting),
            encode(CANDIDATE_LINE_PROTOCOL, &running)
        );
        assert_ne!(
            encode(PROTOCOL_VERSION, &waiting),
            encode(PROTOCOL_VERSION, &running)
        );
    }

    fn proof(session: &str, boot: &str, incarnation: &str) -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new(session),
            boot_id: BootId::new(boot),
            host_incarnation: HostIncarnation::new(incarnation),
        }
    }
    #[test]
    fn managed_image_identity_roundtrips_prompt_and_snapshot_with_json_legacy_defaults() {
        let reference = crate::chat::ImageReference {
            id: uuid::Uuid::new_v4(),
            number: 19,
            device: uuid::Uuid::new_v4(),
            name: "literal *.png".into(),
            sha256: "a".repeat(64),
            extension: "png".into(),
        };
        let attachment = crate::chat::Attachment {
            path: "/private/image.png".into(),
            reference: Some(reference.clone()),
        };
        let request = ClientRequest::ChatCommand {
            chat_id: TerminalId::new(),
            command: crate::chat::Command::Prompt {
                text: format!("Inspect {}", reference.token()),
                attachments: vec![attachment.clone()],
                mode: crate::chat::PromptMode::Send,
            },
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &request).unwrap();
        assert_eq!(
            read_frame::<ClientRequest>(&mut Cursor::new(bytes))
                .unwrap()
                .unwrap(),
            request
        );
        let image = crate::chat::ItemContent::Image {
            path: attachment.path.to_str().unwrap().into(),
            description: reference.label(),
            reference: Some(reference.clone()),
        };
        let response = ServerResponse::ChatSnapshot {
            chat_id: TerminalId::new(),
            snapshot: Some(crate::chat::Snapshot {
                items: vec![Arc::new(crate::chat::Item {
                    id: "image".into(),
                    role: crate::chat::Role::User,
                    content: image.clone(),
                    started_at: None,
                    at: None,
                })],
                ..Default::default()
            }),
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &response).unwrap();
        assert_eq!(
            read_frame::<ServerResponse>(&mut Cursor::new(bytes))
                .unwrap()
                .unwrap(),
            response
        );
        let legacy = serde_json::json!({"path":"/legacy.png"});
        assert_eq!(
            serde_json::from_value::<crate::chat::Attachment>(legacy)
                .unwrap()
                .reference,
            None
        );
        let mut legacy_image = serde_json::to_value(image).unwrap();
        legacy_image["Image"]
            .as_object_mut()
            .unwrap()
            .remove("reference");
        assert!(matches!(
            serde_json::from_value::<crate::chat::ItemContent>(legacy_image).unwrap(),
            crate::chat::ItemContent::Image {
                reference: None,
                ..
            }
        ));
        #[derive(serde::Serialize)]
        struct LegacyAttachment {
            path: PathBuf,
        }
        let legacy = postcard::to_stdvec(&LegacyAttachment {
            path: "/legacy.png".into(),
        })
        .unwrap();
        assert!(
            postcard::from_bytes::<crate::chat::Attachment>(&legacy).is_err(),
            "JSON defaults cannot repair positional postcard layout"
        );
        const {
            assert!(
                PROTOCOL_VERSION > 104,
                "image reference fields require matched positional peers"
            )
        };
    }

    #[test]
    fn chat_fast_mode_and_estimate_round_trip_with_legacy_json_defaults() {
        let snapshot = crate::chat::Snapshot {
            fast_mode: Some(crate::chat::FastMode {
                state: crate::chat::FastModeState::Cooldown,
                disabled_reason: None,
            }),
            capabilities: crate::chat::Capabilities {
                fast_mode: true,
                ..Default::default()
            },
            usage: crate::chat::Usage {
                cost_estimate: Some(crate::chat::pricing::CostEstimate {
                    microusd: 12345,
                    partial: true,
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let response = ServerResponse::ChatSnapshot {
            chat_id: TerminalId::new(),
            snapshot: Some(snapshot.clone()),
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &response).unwrap();
        let decoded: ServerResponse = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
        assert_eq!(decoded, response);
        let request = ClientRequest::ChatCommand {
            chat_id: TerminalId::new(),
            command: crate::chat::Command::SetFastMode { enabled: true },
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &request).unwrap();
        let decoded: ClientRequest = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
        assert_eq!(decoded, request);
        let mut legacy = serde_json::to_value(snapshot).unwrap();
        legacy.as_object_mut().unwrap().remove("fast_mode");
        legacy["capabilities"]
            .as_object_mut()
            .unwrap()
            .remove("fast_mode");
        legacy["usage"]
            .as_object_mut()
            .unwrap()
            .remove("cost_estimate");
        let restored: crate::chat::Snapshot = serde_json::from_value(legacy).unwrap();
        assert!(restored.fast_mode.is_none());
        assert!(!restored.capabilities.fast_mode);
        assert!(restored.usage.cost_estimate.is_none());
    }

    #[test]
    fn chat_completion_time_round_trips_and_old_json_remains_unknown() {
        let snapshot = crate::chat::Snapshot {
            finished_at: Some(1_700_000_000_123),
            turn_generation: 7,
            ..Default::default()
        };
        let mut bytes = Vec::new();
        let response = ServerResponse::ChatSnapshot {
            chat_id: TerminalId::new(),
            snapshot: Some(snapshot.clone()),
        };
        write_frame(&mut bytes, &response).unwrap();
        let decoded: ServerResponse = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
        assert_eq!(decoded, response);
        let mut legacy = serde_json::to_value(snapshot).unwrap();
        legacy.as_object_mut().unwrap().remove("finished_at");
        let restored: crate::chat::Snapshot = serde_json::from_value(legacy).unwrap();
        assert_eq!(restored.finished_at, None);
        assert_eq!(restored.turn_generation, 7);
    }

    #[test]
    fn chat_prompt_suggestion_round_trips_and_old_json_remains_absent() {
        let snapshot = crate::chat::Snapshot {
            session_id: Some("session-exact".into()),
            turn_generation: 7,
            prompt_suggestion: Some(crate::chat::PromptSuggestion {
                session_id: "session-exact".into(),
                source: "turn-exact".into(),
                turn_generation: 7,
                text: "Check the resulting diff\nThen run tests".into(),
            }),
            ..Default::default()
        };
        let response = ServerResponse::ChatSnapshot {
            chat_id: TerminalId::new(),
            snapshot: Some(snapshot.clone()),
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &response).unwrap();
        let decoded: ServerResponse = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
        assert_eq!(decoded, response);
        let mut legacy = serde_json::to_value(snapshot).unwrap();
        legacy.as_object_mut().unwrap().remove("prompt_suggestion");
        let restored: crate::chat::Snapshot = serde_json::from_value(legacy).unwrap();
        assert_eq!(restored.prompt_suggestion, None);
        assert_eq!(restored.turn_generation, 7);
    }

    #[test]
    fn chat_text_copy_request_and_reply_preserve_exact_source_and_raw_text() {
        use crate::chat::{Command, TextCopyPage, TextCopyScope, TextCopySource};
        let chat_id = TerminalId::new();
        let source = TextCopySource {
            cache: uuid::Uuid::new_v4(),
            scope: TextCopyScope::Subagent {
                id: "same#opaque-id".into(),
            },
            token: 17,
            revision: 29,
            bytes: 9,
        };
        let request = ClientRequest::ChatCommand {
            chat_id,
            command: Command::ReadTextCopy {
                source: source.clone(),
                offset: 3,
            },
        };
        let encoded = postcard::to_allocvec(&request).unwrap();
        assert_eq!(
            postcard::from_bytes::<ClientRequest>(&encoded).unwrap(),
            request
        );
        let response = ServerResponse::ChatTextCopy {
            chat_id,
            page: TextCopyPage {
                source,
                offset: 3,
                text: "猫\r\n ".into(),
                done: true,
            },
        };
        let encoded = postcard::to_allocvec(&response).unwrap();
        assert_eq!(
            postcard::from_bytes::<ServerResponse>(&encoded).unwrap(),
            response
        );
    }

    #[test]
    fn chat_file_changes_query_replies_and_old_snapshot_defaults_round_trip() {
        use crate::chat::*;
        let chat_id = TerminalId::new();
        let key = FileChangeKey {
            source: FileChangeSource::Subagent {
                id: "delegate".into(),
            },
            path: "a.rs".into(),
        };
        let cursor = FilePatchCursor {
            ordinal: 4,
            file_index: 1,
            offset: 9,
        };
        let commands = [
            Command::LoadFileChanges {
                request_id: 7,
                after: Some(key.clone()),
            },
            Command::LoadFileChangePatches {
                request_id: 8,
                key: key.clone(),
                cursor: Some(cursor.clone()),
                revision: 5,
            },
        ];
        for command in commands {
            let request = ClientRequest::ChatCommand { chat_id, command };
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &request).unwrap();
            assert_eq!(
                read_frame::<ClientRequest>(&mut Cursor::new(bytes))
                    .unwrap()
                    .unwrap(),
                request
            );
        }
        let responses = [
            ServerResponse::ChatFileChanges {
                chat_id,
                summary: FileChangesSummary {
                    request_id: 7,
                    revision: 5,
                    total_files: 1,
                    applied_files: 1,
                    ..Default::default()
                },
            },
            ServerResponse::ChatFileChangePatches {
                chat_id,
                page: FileChangePage {
                    request_id: 8,
                    key,
                    revision: 5,
                    patches: vec![FileChangePatch {
                        lines: crate::chat::LineOrigin::File,
                        ownership_unverified: true,
                        item_id: "edit".into(),
                        kind: ChangeKind::Updated,
                        status: ToolStatus::Succeeded,
                        imported: false,
                        offset: 9,
                        total_bytes: 99,
                        diff: "+λ\n".into(),
                    }],
                    next: Some(cursor),
                    error: None,
                },
            },
        ];
        for response in responses {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &response).unwrap();
            let decoded: ServerResponse = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
            assert_eq!(decoded, response);
        }
        let mut legacy = serde_json::to_value(Snapshot::default()).unwrap();
        legacy.as_object_mut().unwrap().remove("file_changes");
        let restored: Snapshot = serde_json::from_value(legacy).unwrap();
        assert_eq!(restored.file_changes.total_files, 0);
    }
    #[test]
    fn framing_round_trips_and_rejects_oversized_prefixes() {
        let message = ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 19,
            proof: None,
            request: ClientRequest::List,
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &message).unwrap();
        let decoded: ClientEnvelope = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
        assert_eq!(decoded, message);

        let oversized = ((MAX_FRAME_BYTES as u32) + 1).to_be_bytes();
        let error = read_frame::<ClientEnvelope>(&mut Cursor::new(oversized)).unwrap_err();
        assert!(matches!(error, FrameError::InvalidLength { .. }));
    }

    #[test]
    fn client_frame_limit_is_checked_before_payload_allocation() {
        let declared = 65u32;
        let error =
            read_frame_with_limit::<ClientEnvelope>(&mut Cursor::new(declared.to_be_bytes()), 64)
                .unwrap_err();
        assert!(matches!(
            error,
            FrameError::InvalidLength {
                actual: 65,
                maximum: 64
            }
        ));
    }

    #[test]
    fn frame_encoding_refuses_to_grow_past_its_ceiling() {
        let mut buffer = Vec::new();
        // `MAX_INPUT_BYTES` of payload cannot fit in a 64-byte frame.
        let error = encode_frame(
            &mut buffer,
            64,
            &ClientRequest::Input {
                terminal_id: TerminalId::new(),
                bytes: vec![0u8; 1024],
            },
        )
        .unwrap_err();
        assert!(matches!(
            error,
            FrameError::InvalidLength { maximum: 64, .. }
        ));
    }

    #[test]
    fn every_host_proof_component_fences_stale_clients() {
        let current = proof("session", "boot", "incarnation");
        assert!(validate_proof(Some(&current), &current).is_ok());
        for supplied in [
            Some(proof("old", "boot", "incarnation")),
            Some(proof("session", "old", "incarnation")),
            Some(proof("session", "boot", "old")),
            None,
        ] {
            let error = validate_proof(supplied.as_ref(), &current).unwrap_err();
            assert_eq!(error.code, ProtocolErrorCode::ProofMismatch);
            assert!(!error.retryable);
        }
    }
}
