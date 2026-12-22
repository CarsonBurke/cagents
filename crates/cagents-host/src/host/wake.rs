//! Wakes a service thread when what it watches may have changed.

use std::{
    sync::{Condvar, Mutex},
    time::Duration,
};

#[derive(Default)]
struct State {
    generation: u64,
    stopped: bool,
}

#[derive(Default)]
pub(super) struct Wake {
    state: Mutex<State>,
    changed: Condvar,
}

impl Wake {
    pub(super) fn notify(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.generation = state.generation.wrapping_add(1);
        self.changed.notify_all();
    }

    pub(super) fn stop(&self) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).stopped = true;
        self.changed.notify_all();
    }

    pub(super) fn generation(&self) -> Option<u64> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        (!state.stopped).then_some(state.generation)
    }

    /// Lets `time` pass, whatever wakes it meanwhile. False once stopped.
    pub(super) fn rest(&self, time: Duration) -> bool {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let (state, _) = self
            .changed
            .wait_timeout_while(state, time, |state| !state.stopped)
            .unwrap_or_else(|p| p.into_inner());
        !state.stopped
    }

    /// Waits for a wake after `observed`, or `timeout`. False once stopped.
    pub(super) fn wait(&self, observed: u64, timeout: Option<Duration>) -> bool {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let still = |state: &mut State| !state.stopped && state.generation == observed;
        let state = match timeout {
            Some(timeout) => {
                self.changed
                    .wait_timeout_while(state, timeout, still)
                    .unwrap_or_else(|p| p.into_inner())
                    .0
            }
            None => self
                .changed
                .wait_while(state, still)
                .unwrap_or_else(|p| p.into_inner()),
        };
        !state.stopped
    }
}
