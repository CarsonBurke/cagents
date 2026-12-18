//! Lock-independent handles for daemon background services (`work`,
//! `candidates`, `schedules`, `automations`, `prompt_answering`, and
//! `browser_cdp`).
//!
//! # Lock order
//!
//! [`ServiceHandles`] sits strictly below [`super::HostLock`]'s
//! `HostMutex<HostState>` as a leaf `RwLock`: holders only clone or swap
//! lightweight handle wrappers and never acquire `HostMutex<HostState>`,
//! a registry mutex, or any SQLite connection. Client requests, background
//! wakes, and disconnects therefore reach these services concurrently without
//! serializing on `HostMutex<HostState>`.

use std::sync::{Arc, PoisonError, RwLock};

#[derive(Clone, Default)]
pub(in crate::host) struct ServiceHandles(Arc<RwLock<Inner>>);

#[derive(Default)]
struct Inner {
    work: Option<super::super::work::Handle>,
    candidates: Option<super::super::candidates::Handle>,
    schedules: Option<super::super::schedules::Handle>,
    schedules_failed: Option<String>,
    automations: Option<super::super::automations::Handle>,
    prompt_answering: Option<super::super::automations::prompts::Handle>,
    browser_cdp: Option<Arc<super::super::browser_cdp::Bridge>>,
}

impl ServiceHandles {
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
