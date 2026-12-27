//! Shared session-level state machines used across provider protocol adapters
//! (`claude`, `codex`, `acp`, `omp`) and the chat runtime actor.

pub(crate) mod compaction;
pub(crate) mod courier;
pub(crate) mod execution;
pub(crate) mod queue;
pub(crate) mod stop;

pub(crate) use compaction::CompactionGate;
pub(crate) use courier::CourierSteerSlot;
pub(crate) use execution::{ActiveRun, RunSlot};
pub(crate) use queue::{BufferedQueue, QueueHold, QueuedPrompt};
#[cfg(test)]
pub(crate) use queue::{MAX_QUEUED, MAX_QUEUED_BYTES};
pub(crate) use stop::{StopAttribution, StopCauseCache};
