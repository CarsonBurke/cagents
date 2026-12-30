//! Lock-independent handles for daemon background services and runtime
//! subsystems (`work`, `candidates`, `next_version`, `unfinished`, `transcript_flush`,
//! `schedules`, `automations`,
//! `prompt_answering`, `prompt_offers`, `written`, `merge_automations`, `browser_cdp`, `mobile_relay`, `prompt_cache`,
//! `owed_modes`, `chat_deliveries`, `background_chat_closes`, `delivered_frames`,
//! `channel_titles`, `workspace_registry`, `execution_registry`, `mailbox`,
//! `mailbox_seal`, `notifications`, `worktree_creations`, `checkout_watches`,
//! `update_board`, `network` and `supervisor`).
//!
//! # Lock order
//!
//! [`ServiceHandles`] sits strictly below [`super::HostLock`]'s
//! `HostMutex<HostState>` as a leaf `RwLock`: holders only clone or swap
//! lightweight handle wrappers and never acquire `HostMutex<HostState>`,
//! a registry mutex, or any SQLite connection. Client requests, background
//! wakes, and disconnects therefore reach these services concurrently without
//! serializing on `HostMutex<HostState>`.

use std::sync::{Arc, Mutex, PoisonError, RwLock};

#[derive(Clone, Default)]
pub(in crate::host) struct ServiceHandles(Arc<RwLock<Inner>>);

struct Inner {
    work: Option<super::super::work::Handle>,
    candidates: Option<super::super::candidates::Handle>,
    next_version: Option<super::super::next_version::Handle>,
    unfinished: Option<super::super::unfinished::Handle>,
    transcript_flush: Option<super::super::chat::transcript_flush::Handle>,
    schedules: Option<super::super::schedules::Handle>,
    schedules_failed: Option<String>,
    automations: Option<super::super::automations::Handle>,
    prompt_answering: Option<super::super::automations::prompts::Handle>,
    prompt_offers: Arc<super::super::automations::prompts::remote::Offers>,
    written: Arc<super::super::automations::prompts::Written>,
    merge_automations: Option<super::super::automations::merges::Handle>,
    merged_worktree_notices: Option<super::super::work::merged_notices::Handle>,
    browser_cdp: Option<Arc<super::super::browser_cdp::Bridge>>,
    mobile_relay: Option<super::super::notifications::mobile_relay::Handle>,
    prompt_cache: Arc<super::super::agent_execution::prompt_cache::Calibration>,
    owed_modes: Arc<super::super::agent_execution::owed_modes::OwedModes>,
    chat_workers: crate::chat::runtime::LocalWorkers,
    chat_deliveries: Option<Arc<crate::chat::runtime::Deliveries>>,
    background_chat_closes: Option<Arc<super::super::chat::background_close::Journal>>,
    delivered_frames: Option<Arc<super::super::model::DeliveredFrames>>,
    channel_titles: Option<super::super::workspace::titles::Updates>,
    terminal_metadata: Option<super::super::workspace::terminal_metadata::Updates>,
    workspace_registry: Option<Arc<Mutex<super::super::model::Registry>>>,
    execution_registry: Option<Arc<Mutex<super::super::model::Registry>>>,
    mailbox: Option<super::super::agent_execution::mailbox::Handle>,
    mailbox_failed: bool,
    mailbox_seal: Option<Arc<crate::agent_execution::mailbox::Seal>>,
    notifications: Option<super::super::notifications::Handle>,
    sandbox_approvals: Arc<super::super::sandbox_approvals::SandboxApprovals>,
    worktree_creations: Arc<super::super::worktree_creation::Creations>,
    checkout_watches: Arc<super::super::checkout_watch::CheckoutWatches>,
    update_board: Arc<super::super::update_board::UpdateBoard>,
    network: super::super::network::Access,
    supervisor: Arc<crate::supervisor::Line>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            work: None,
            candidates: None,
            next_version: None,
            unfinished: None,
            transcript_flush: None,
            schedules: None,
            schedules_failed: None,
            automations: None,
            prompt_answering: None,
            prompt_offers: Default::default(),
            written: Default::default(),
            merge_automations: None,
            merged_worktree_notices: None,
            browser_cdp: None,
            mobile_relay: None,
            prompt_cache: Arc::new(
                super::super::agent_execution::prompt_cache::Calibration::in_memory(),
            ),
            owed_modes: Default::default(),
            chat_workers: Default::default(),
            chat_deliveries: None,
            background_chat_closes: None,
            delivered_frames: None,
            channel_titles: None,
            terminal_metadata: None,
            workspace_registry: None,
            execution_registry: None,
            mailbox: None,
            mailbox_failed: false,
            mailbox_seal: None,
            notifications: None,
            sandbox_approvals: Arc::new(
                super::super::sandbox_approvals::SandboxApprovals::default(),
            ),
            worktree_creations: Arc::default(),
            checkout_watches: Arc::default(),
            update_board: Arc::default(),
            network: Default::default(),
            supervisor: Arc::default(),
        }
    }
}

impl ServiceHandles {
    pub(in crate::host) fn chat_workers(&self) -> crate::chat::runtime::LocalWorkers {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .chat_workers
            .clone()
    }

    /// What this daemon says to its supervisor.
    pub(in crate::host) fn supervisor(&self) -> Arc<crate::supervisor::Line> {
        Arc::clone(
            &self
                .0
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .supervisor,
        )
    }

    pub(in crate::host) fn work(&self) -> Option<super::super::work::Handle> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .work
            .clone()
    }

    pub(in crate::host) fn set_work(&self, handle: Option<super::super::work::Handle>) {
        self.0.write().unwrap_or_else(PoisonError::into_inner).work = handle;
    }

    pub(in crate::host) fn candidates(&self) -> Option<super::super::candidates::Handle> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .candidates
            .clone()
    }

    pub(in crate::host) fn set_candidates(&self, handle: Option<super::super::candidates::Handle>) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .candidates = handle;
    }

    /// Keeps the next version ready; `None` where cagents does not update
    /// itself.
    pub(in crate::host) fn next_version(&self) -> Option<super::super::next_version::Handle> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .next_version
            .clone()
    }

    pub(in crate::host) fn set_next_version(
        &self,
        handle: Option<super::super::next_version::Handle>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .next_version = handle;
    }

    /// What each chat left unfinished; `None` when it could not be opened,
    /// where no chat shows anything.
    pub(in crate::host) fn unfinished(&self) -> Option<super::super::unfinished::Handle> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .unfinished
            .clone()
    }

    pub(in crate::host) fn set_unfinished(&self, handle: Option<super::super::unfinished::Handle>) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .unfinished = handle;
    }

    /// Has the disk keep what providers write; `None` where its thread could
    /// not start, which leaves that to the kernel.
    pub(in crate::host) fn transcript_flush(
        &self,
    ) -> Option<super::super::chat::transcript_flush::Handle> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .transcript_flush
            .clone()
    }

    pub(in crate::host) fn set_transcript_flush(
        &self,
        handle: Option<super::super::chat::transcript_flush::Handle>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .transcript_flush = handle;
    }

    pub(in crate::host) fn schedules(&self) -> Option<super::super::schedules::Handle> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .schedules
            .clone()
    }

    pub(in crate::host) fn set_schedules(&self, handle: Option<super::super::schedules::Handle>) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .schedules = handle;
    }

    pub(in crate::host) fn sandbox_approvals(
        &self,
    ) -> Arc<super::super::sandbox_approvals::SandboxApprovals> {
        Arc::clone(
            &self
                .0
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .sandbox_approvals,
        )
    }

    pub(in crate::host) fn worktree_creations(
        &self,
    ) -> Arc<super::super::worktree_creation::Creations> {
        Arc::clone(
            &self
                .0
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .worktree_creations,
        )
    }

    pub(in crate::host) fn checkout_watches(
        &self,
    ) -> Arc<super::super::checkout_watch::CheckoutWatches> {
        Arc::clone(
            &self
                .0
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .checkout_watches,
        )
    }

    pub(in crate::host) fn update_board(&self) -> Arc<super::super::update_board::UpdateBoard> {
        Arc::clone(
            &self
                .0
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .update_board,
        )
    }

    /// Brings this computer and the linked ones to new versions. It leads
    /// nowhere where cagents doesn't update itself.
    pub(in crate::host) fn network(&self) -> super::super::network::Access {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .network
            .clone()
    }

    pub(in crate::host) fn set_network(&self, network: super::super::network::Access) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .network = network;
    }

    pub(in crate::host) fn clear_schedules_if(
        &self,
        matches: impl FnOnce(&super::super::schedules::Handle) -> bool,
    ) {
        let mut inner = self.0.write().unwrap_or_else(PoisonError::into_inner);
        if inner.schedules.as_ref().is_some_and(matches) {
            inner.schedules = None;
        }
    }

    pub(in crate::host) fn set_schedules_failed(&self, error: Option<String>) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .schedules_failed = error;
    }

    pub(in crate::host) fn schedules_state(
        &self,
    ) -> (Option<super::super::schedules::Handle>, Option<String>) {
        let inner = self.0.read().unwrap_or_else(PoisonError::into_inner);
        (inner.schedules.clone(), inner.schedules_failed.clone())
    }

    pub(in crate::host) fn automations(&self) -> Option<super::super::automations::Handle> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .automations
            .clone()
    }

    pub(in crate::host) fn set_automations(
        &self,
        handle: Option<super::super::automations::Handle>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .automations = handle;
    }

    pub(in crate::host) fn prompt_answering(
        &self,
    ) -> Option<super::super::automations::prompts::Handle> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .prompt_answering
            .clone()
    }

    /// What the linked computers that answer prompts here share.
    pub(in crate::host) fn prompt_offers(
        &self,
    ) -> Arc<super::super::automations::prompts::remote::Offers> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .prompt_offers
            .clone()
    }

    /// How often the person wrote in each session.
    pub(in crate::host) fn written(&self) -> Arc<super::super::automations::prompts::Written> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .written
            .clone()
    }

    pub(in crate::host) fn set_prompt_answering(
        &self,
        handle: Option<super::super::automations::prompts::Handle>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .prompt_answering = handle;
    }

    pub(in crate::host) fn clear_prompt_answering_if(
        &self,
        matches: impl FnOnce(&super::super::automations::prompts::Handle) -> bool,
    ) {
        let mut inner = self.0.write().unwrap_or_else(PoisonError::into_inner);
        if inner.prompt_answering.as_ref().is_some_and(matches) {
            inner.prompt_answering = None;
        }
    }

    pub(in crate::host) fn merge_automations(
        &self,
    ) -> Option<super::super::automations::merges::Handle> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .merge_automations
            .clone()
    }

    pub(in crate::host) fn set_merge_automations(
        &self,
        handle: Option<super::super::automations::merges::Handle>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .merge_automations = handle;
    }

    pub(in crate::host) fn clear_merge_automations_if(
        &self,
        matches: impl FnOnce(&super::super::automations::merges::Handle) -> bool,
    ) {
        let mut inner = self.0.write().unwrap_or_else(PoisonError::into_inner);
        if inner.merge_automations.as_ref().is_some_and(matches) {
            inner.merge_automations = None;
        }
    }

    pub(in crate::host) fn merged_worktree_notices(
        &self,
    ) -> Option<super::super::work::merged_notices::Handle> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .merged_worktree_notices
            .clone()
    }

    pub(in crate::host) fn set_merged_worktree_notices(
        &self,
        handle: Option<super::super::work::merged_notices::Handle>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .merged_worktree_notices = handle;
    }

    pub(in crate::host) fn clear_merged_worktree_notices_if(
        &self,
        matches: impl FnOnce(&super::super::work::merged_notices::Handle) -> bool,
    ) {
        let mut inner = self.0.write().unwrap_or_else(PoisonError::into_inner);
        if inner.merged_worktree_notices.as_ref().is_some_and(matches) {
            inner.merged_worktree_notices = None;
        }
    }

    pub(in crate::host) fn browser_cdp(&self) -> Option<Arc<super::super::browser_cdp::Bridge>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .browser_cdp
            .clone()
    }

    pub(in crate::host) fn get_or_init_browser_cdp(
        &self,
        init: impl FnOnce() -> Arc<super::super::browser_cdp::Bridge>,
    ) -> Arc<super::super::browser_cdp::Bridge> {
        if let Some(bridge) = self.browser_cdp() {
            return bridge;
        }
        let mut inner = self.0.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(bridge) = &inner.browser_cdp {
            return Arc::clone(bridge);
        }
        let bridge = init();
        inner.browser_cdp = Some(Arc::clone(&bridge));
        bridge
    }

    pub(in crate::host) fn mobile_relay(
        &self,
    ) -> Option<super::super::notifications::mobile_relay::Handle> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .mobile_relay
            .clone()
    }

    pub(in crate::host) fn set_mobile_relay(
        &self,
        handle: Option<super::super::notifications::mobile_relay::Handle>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .mobile_relay = handle;
    }

    pub(in crate::host) fn prompt_cache(
        &self,
    ) -> Arc<super::super::agent_execution::prompt_cache::Calibration> {
        Arc::clone(
            &self
                .0
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .prompt_cache,
        )
    }

    pub(in crate::host) fn set_prompt_cache(
        &self,
        calibration: Arc<super::super::agent_execution::prompt_cache::Calibration>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .prompt_cache = calibration;
    }

    pub(in crate::host) fn chat_deliveries(&self) -> Option<Arc<crate::chat::runtime::Deliveries>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .chat_deliveries
            .clone()
    }

    pub(in crate::host) fn set_chat_deliveries(
        &self,
        deliveries: Option<Arc<crate::chat::runtime::Deliveries>>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .chat_deliveries = deliveries;
    }

    pub(in crate::host) fn background_chat_closes(
        &self,
    ) -> Option<Arc<super::super::chat::background_close::Journal>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .background_chat_closes
            .clone()
    }

    pub(in crate::host) fn set_background_chat_closes(
        &self,
        journal: Option<Arc<super::super::chat::background_close::Journal>>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .background_chat_closes = journal;
    }

    pub(in crate::host) fn delivered_frames(
        &self,
    ) -> Option<Arc<super::super::model::DeliveredFrames>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .delivered_frames
            .clone()
    }

    pub(in crate::host) fn set_delivered_frames(
        &self,
        frames: Option<Arc<super::super::model::DeliveredFrames>>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .delivered_frames = frames;
    }

    pub(in crate::host) fn channel_titles(
        &self,
    ) -> Option<super::super::workspace::titles::Updates> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .channel_titles
            .clone()
    }

    pub(in crate::host) fn set_channel_titles(
        &self,
        updates: Option<super::super::workspace::titles::Updates>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .channel_titles = updates;
    }

    pub(in crate::host) fn terminal_metadata(
        &self,
    ) -> Option<super::super::workspace::terminal_metadata::Updates> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .terminal_metadata
            .clone()
    }

    pub(in crate::host) fn set_terminal_metadata(
        &self,
        updates: Option<super::super::workspace::terminal_metadata::Updates>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .terminal_metadata = updates;
    }

    pub(in crate::host) fn workspace_registry(
        &self,
    ) -> Option<Arc<Mutex<super::super::model::Registry>>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .workspace_registry
            .clone()
    }

    pub(in crate::host) fn set_workspace_registry(
        &self,
        registry: Option<Arc<Mutex<super::super::model::Registry>>>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .workspace_registry = registry;
    }

    pub(in crate::host) fn owed_modes(
        &self,
    ) -> Arc<super::super::agent_execution::owed_modes::OwedModes> {
        Arc::clone(
            &self
                .0
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .owed_modes,
        )
    }

    pub(in crate::host) fn mailbox(
        &self,
    ) -> Option<super::super::agent_execution::mailbox::Handle> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .mailbox
            .clone()
    }

    pub(in crate::host) fn set_mailbox(
        &self,
        handle: Option<super::super::agent_execution::mailbox::Handle>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .mailbox = handle;
    }

    /// No courier could be started.
    pub(in crate::host) fn fail_mailbox(&self) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .mailbox_failed = true;
    }

    /// Whether there is no courier because none could be started, rather than
    /// not yet or no longer.
    pub(in crate::host) fn mailbox_failed(&self) -> bool {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .mailbox_failed
    }

    pub(in crate::host) fn mailbox_seal(
        &self,
    ) -> Option<Arc<crate::agent_execution::mailbox::Seal>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .mailbox_seal
            .clone()
    }

    pub(in crate::host) fn set_mailbox_seal(
        &self,
        seal: Option<Arc<crate::agent_execution::mailbox::Seal>>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .mailbox_seal = seal;
    }

    pub(in crate::host) fn notifications(&self) -> Option<super::super::notifications::Handle> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .notifications
            .clone()
    }

    pub(in crate::host) fn set_notifications(
        &self,
        handle: Option<super::super::notifications::Handle>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .notifications = handle;
    }

    pub(in crate::host) fn execution_registry(
        &self,
    ) -> Option<Arc<Mutex<super::super::model::Registry>>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .execution_registry
            .clone()
    }

    pub(in crate::host) fn set_execution_registry(
        &self,
        registry: Option<Arc<Mutex<super::super::model::Registry>>>,
    ) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .execution_registry = registry;
    }

    #[cfg(test)]
    pub(in crate::host) fn take_execution_registry(
        &self,
    ) -> Option<Arc<Mutex<super::super::model::Registry>>> {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .execution_registry
            .take()
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, thread};

    use crate::{
        host::state::{HostLock, HostState},
        model::{HostIncarnation, HostSessionId, HostSessionProof},
    };

    #[test]
    fn service_handles_do_not_serialize_on_host_mutex() {
        let host = Arc::new(HostLock::new(HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("services-1"),
            boot_id: "boot-1".into(),
            host_incarnation: HostIncarnation::new("incarnation-1"),
        })));
        let _held_host_mutex = host.lock().unwrap();

        let worker_host = Arc::clone(&host);
        thread::spawn(move || {
            assert!(worker_host.services().work().is_none());
            assert!(worker_host.services().candidates().is_none());
            assert!(worker_host.services().schedules().is_none());
            assert!(worker_host.services().automations().is_none());
            assert!(worker_host.services().prompt_answering().is_none());
            assert!(worker_host.services().browser_cdp().is_none());
            assert!(worker_host.services().mobile_relay().is_none());
            assert!(worker_host.services().chat_deliveries().is_none());
            assert!(worker_host.services().background_chat_closes().is_none());
            assert!(worker_host.services().delivered_frames().is_none());
            assert!(worker_host.services().channel_titles().is_none());
            assert!(worker_host.services().workspace_registry().is_none());
            assert!(worker_host.services().execution_registry().is_none());
            assert!(worker_host.services().mailbox().is_none());
            assert!(worker_host.services().mailbox_seal().is_none());
            assert!(worker_host.services().notifications().is_none());
            let _ = worker_host.services().prompt_cache();
            worker_host.tally_updates().notify_one();
            assert!(worker_host.control_gate().try_shared().is_some());
            drop(worker_host.account_reservations().lock().unwrap());
            worker_host.agent_activity_wake().notify();
            let _ = worker_host.agent_observer();
            assert!(worker_host.agent_probes().running().is_empty());
            worker_host
                .services()
                .set_schedules_failed(Some("db unavailable".into()));
            assert_eq!(
                worker_host.services().schedules_state().1.as_deref(),
                Some("db unavailable")
            );
            worker_host.services().set_schedules_failed(None);
            assert_eq!(worker_host.services().schedules_state().1, None);
        })
        .join()
        .expect("service handles must not block while HostMutex<HostState> is held");
    }
}
