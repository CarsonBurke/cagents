//! Pure-Rust Vulkan blitter lifecycle and GPU-loss recovery state machines.
//!
//! Kept in the library crate so `mise run test:cef -- --lib` exercises every
//! device-loss, target-retirement, drop-cleanup, and reopen-backoff path
//! without needing a real Vulkan driver (`cagents-browser`'s binary target
//! sets `test = false`).

use std::{
    collections::VecDeque,
    fmt,
    time::{Duration, Instant},
};

/// Why a blitter operation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyError {
    /// Vulkan returned `VK_ERROR_DEVICE_LOST`: the logical device can never
    /// copy again, so all of its targets must be retired and a fresh blitter
    /// opened.
    Lost,
    /// A copy did not finish in time (or its fence could not be reset) on a
    /// non-lost device; submitted work may still reference its images.
    Stalled(String),
    /// An ordinary per-call failure that left the device idle and reusable.
    Failed(String),
}

impl CopyError {
    pub fn is_lost(&self) -> bool {
        matches!(self, Self::Lost)
    }
}

impl fmt::Display for CopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lost => f.write_str("the GPU was lost"),
            Self::Stalled(message) | Self::Failed(message) => f.write_str(message),
        }
    }
}

/// Non-blocking status of the single in-flight copy fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FenceStatus {
    Signalled,
    Pending,
    DeviceLost,
    Error(String),
}

/// Result of waiting on the copy fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitOutcome {
    Signalled,
    DeviceLost,
    Failed(String),
}

/// Result of resetting the copy fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResetOutcome {
    Reset,
    DeviceLost,
    Failed(String),
}

/// Result of submitting a recorded copy to the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitOutcome {
    Submitted,
    DeviceLost,
    /// Submission failed before execution (out of host/device memory), so no
    /// work is pending on the GPU.
    OutOfMemory(String),
    /// Submission failed with another error; the GPU may still read/write the
    /// referenced images.
    Other(String),
}

/// Narrow Vulkan device operations driven by [`Flight`].
pub trait DeviceOps<I> {
    fn fence_status(&mut self) -> FenceStatus;
    fn wait_fence(&mut self, timeout_ns: u64) -> WaitOutcome;
    fn reset_fence(&mut self) -> ResetOutcome;
    /// `vkDeviceWaitIdle`; per Vulkan §4.2.4, returns in finite time on a lost
    /// device so every object on that device can be destroyed cleanly.
    fn wait_idle(&mut self);
    fn destroy_image(&mut self, image: I);
}

/// Tracks in-flight copy safety, live targets, retired images, and device loss
/// for a single [`Blitter`].
///
/// Invariant: no image is destroyed while a non-lost copy is pending, and a
/// lost device is only reclaimable once every `Target` created on it has been
/// destroyed (`live_targets == 0`), all `retired` images have been destroyed,
/// and all cached imports have been cleared.
pub struct Flight<I> {
    in_flight: bool,
    lost: bool,
    live_targets: usize,
    retired: Vec<I>,
}

impl<I> Default for Flight<I> {
    fn default() -> Self {
        Self {
            in_flight: false,
            lost: false,
            live_targets: 0,
            retired: Vec::new(),
        }
    }
}

impl<I> Flight<I> {
    pub fn is_lost(&self) -> bool {
        self.lost
    }

    pub fn is_in_flight(&self) -> bool {
        self.in_flight
    }

    pub fn live_targets(&self) -> usize {
        self.live_targets
    }

    pub fn retired_len(&self) -> usize {
        self.retired.len()
    }

    /// Records a newly created `Target` owned by this device.
    pub fn note_target_created(&mut self) {
        self.live_targets = self.live_targets.saturating_add(1);
    }

    /// Destroys (or defers destruction of) a `Target` created on this device.
    pub fn destroy_target(&mut self, ops: &mut impl DeviceOps<I>, image: I) {
        debug_assert!(
            self.live_targets > 0,
            "destroyed more targets than were created on this blitter"
        );
        self.live_targets = self.live_targets.saturating_sub(1);
        self.free(ops, image);
    }

    /// Destroys `image` immediately when no non-lost copy may still use it, or
    /// queues it in `retired` until the stalled copy settles or the device is
    /// lost.
    pub fn free(&mut self, ops: &mut impl DeviceOps<I>, image: I) {
        if self.settle(ops) || self.lost {
            ops.destroy_image(image);
        } else {
            self.retired.push(image);
        }
    }

    /// Marks the device permanently lost, drains it with `vkDeviceWaitIdle`
    /// once, and destroys all retired images immediately.
    pub fn lose(&mut self, ops: &mut impl DeviceOps<I>) {
        if !self.lost {
            self.lost = true;
            self.in_flight = false;
            ops.wait_idle();
        }
        for image in self.retired.drain(..) {
            ops.destroy_image(image);
        }
    }

    /// Non-blocking check that no copy is pending and the device is still
    /// usable. Frees retired images when a stalled copy's fence has signalled.
    pub fn settle(&mut self, ops: &mut impl DeviceOps<I>) -> bool {
        if self.lost {
            return false;
        }
        if !self.in_flight {
            return true;
        }
        match ops.fence_status() {
            FenceStatus::Signalled => match ops.reset_fence() {
                ResetOutcome::Reset => {
                    for image in self.retired.drain(..) {
                        ops.destroy_image(image);
                    }
                    self.in_flight = false;
                    true
                }
                ResetOutcome::DeviceLost => {
                    self.lose(ops);
                    false
                }
                ResetOutcome::Failed(_) => false,
            },
            FenceStatus::DeviceLost => {
                self.lose(ops);
                false
            }
            FenceStatus::Pending | FenceStatus::Error(_) => false,
        }
    }

    /// Checks whether the device is ready for another copy, distinguishing
    /// device loss from a still-stalled copy.
    pub fn ready(&mut self, ops: &mut impl DeviceOps<I>) -> Result<(), CopyError> {
        if self.lost {
            return Err(CopyError::Lost);
        }
        if self.settle(ops) {
            return Ok(());
        }
        if self.lost {
            Err(CopyError::Lost)
        } else {
            Err(CopyError::Stalled("the GPU stopped copying frames".into()))
        }
    }

    /// Completes a copy submission by waiting on and resetting the fence,
    /// updating `in_flight` and `lost` accurately on every Vulkan error path.
    pub fn finish_submit(
        &mut self,
        ops: &mut impl DeviceOps<I>,
        submitted: SubmitOutcome,
        wait_ns: u64,
    ) -> Result<(), CopyError> {
        match submitted {
            SubmitOutcome::Submitted => {}
            SubmitOutcome::DeviceLost => {
                self.lose(ops);
                return Err(CopyError::Lost);
            }
            SubmitOutcome::OutOfMemory(message) => {
                return Err(CopyError::Failed(format!("submit a frame copy: {message}")));
            }
            SubmitOutcome::Other(message) => {
                self.in_flight = true;
                return Err(CopyError::Stalled(format!(
                    "submit a frame copy: {message}"
                )));
            }
        }
        match ops.wait_fence(wait_ns) {
            WaitOutcome::Signalled => {}
            WaitOutcome::DeviceLost => {
                self.lose(ops);
                return Err(CopyError::Lost);
            }
            WaitOutcome::Failed(message) => {
                self.in_flight = true;
                return Err(CopyError::Stalled(format!(
                    "wait for a frame copy: {message}"
                )));
            }
        }
        match ops.reset_fence() {
            ResetOutcome::Reset => Ok(()),
            ResetOutcome::DeviceLost => {
                self.lose(ops);
                Err(CopyError::Lost)
            }
            ResetOutcome::Failed(message) => {
                self.in_flight = true;
                Err(CopyError::Stalled(format!(
                    "reset a frame copy's fence: {message}"
                )))
            }
        }
    }

    /// Whether this lost blitter has no remaining live targets, retired
    /// images, cached imports, or pending work and can safely be dropped so a
    /// fresh blitter can take its place.
    pub fn can_reclaim(&self, imports_empty: bool) -> bool {
        self.lost
            && self.live_targets == 0
            && self.retired.is_empty()
            && imports_empty
            && !self.in_flight
    }

    /// Prepares the device for `Drop`. Returns `true` when it is safe to
    /// destroy the fence, command pool, logical device, and instance; returns
    /// `false` when a non-lost copy is still hung on the GPU and the device
    /// must be leaked instead.
    pub fn release_for_drop(&mut self, ops: &mut impl DeviceOps<I>, wait_ns: u64) -> bool {
        if self.lost {
            for image in self.retired.drain(..) {
                ops.destroy_image(image);
            }
            debug_assert!(
                self.live_targets == 0 || std::thread::panicking(),
                "dropped Blitter while {} targets were still live",
                self.live_targets
            );
            return true;
        }
        if self.in_flight {
            match ops.wait_fence(wait_ns) {
                WaitOutcome::Signalled => {
                    self.in_flight = false;
                }
                WaitOutcome::DeviceLost => {
                    self.lose(ops);
                    debug_assert!(
                        self.live_targets == 0 || std::thread::panicking(),
                        "dropped Blitter while {} targets were still live",
                        self.live_targets
                    );
                    return true;
                }
                WaitOutcome::Failed(_) => return false,
            }
        }
        for image in self.retired.drain(..) {
            ops.destroy_image(image);
        }
        debug_assert!(
            self.live_targets == 0 || std::thread::panicking(),
            "dropped Blitter while {} targets were still live",
            self.live_targets
        );
        true
    }
}

/// Decision made by [`BlitterRecovery`] when the host needs a GPU blitter
/// after `VK_ERROR_DEVICE_LOST`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReopenAction {
    /// Attempt to open a fresh `Blitter` now.
    TryNow,
    /// Back off until this instant before trying again.
    WaitUntil(Instant),
    /// Recovery is exhausted (repeated reopen failures or rapid loss flapping);
    /// callers should fall back to software frames.
    Exhausted(String),
}

/// Bounded backoff and flap protection for reopening a fresh Vulkan blitter
/// after GPU loss.
#[derive(Default)]
pub struct BlitterRecovery {
    consecutive_failures: usize,
    next_attempt: Option<Instant>,
    recent_losses: VecDeque<Instant>,
    exhausted: Option<String>,
}

impl BlitterRecovery {
    /// Exponential backoff between failed `Blitter::new` attempts.
    pub const BACKOFF: [Duration; 4] = [
        Duration::from_millis(250),
        Duration::from_millis(500),
        Duration::from_secs(1),
        Duration::from_secs(2),
    ];

    /// Delay for the initial background retry task after a device loss so
    /// static panes repaint even if Chromium emits no paint while idle.
    pub const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(250);

    /// Consecutive failed reopen attempts before falling back to software.
    pub const MAX_REOPEN_FAILURES: usize = 5;

    /// Window over which rapid loss -> reopen -> loss cycles are counted.
    pub const FLAP_WINDOW: Duration = Duration::from_secs(30);

    /// Losses inside [`Self::FLAP_WINDOW`] that exhaust GPU recovery.
    pub const MAX_RAPID_LOSSES: usize = 3;

    fn prune_losses(&mut self, now: Instant) {
        while self
            .recent_losses
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= Self::FLAP_WINDOW)
        {
            self.recent_losses.pop_front();
        }
    }

    /// Records a `VK_ERROR_DEVICE_LOST` observation and returns whether the
    /// host may try reopening immediately or must fall back because the GPU is
    /// flapping.
    pub fn on_device_lost(&mut self, now: Instant) -> ReopenAction {
        if let Some(reason) = &self.exhausted {
            return ReopenAction::Exhausted(reason.clone());
        }
        self.prune_losses(now);
        self.recent_losses.push_back(now);
        self.consecutive_failures = 0;
        self.next_attempt = None;
        if self.recent_losses.len() >= Self::MAX_RAPID_LOSSES {
            let reason = "the GPU kept resetting while copying browser frames".to_owned();
            self.exhausted = Some(reason.clone());
            return ReopenAction::Exhausted(reason);
        }
        ReopenAction::TryNow
    }

    /// Checks whether a reopen attempt is allowed at `now`.
    pub fn check(&self, now: Instant) -> ReopenAction {
        if let Some(reason) = &self.exhausted {
            return ReopenAction::Exhausted(reason.clone());
        }
        match self.next_attempt {
            Some(at) if now < at => ReopenAction::WaitUntil(at),
            _ => ReopenAction::TryNow,
        }
    }

    /// Records a successful fresh `Blitter` open. Keeps `recent_losses` so a
    /// device that immediately loses itself again trips the flap guard.
    pub fn on_reopen_succeeded(&mut self) {
        self.consecutive_failures = 0;
        self.next_attempt = None;
    }

    /// Records a failed `Blitter` open (or empty shared modifier set) and
    /// schedules the next backoff step or exhausts recovery.
    pub fn on_reopen_failed(&mut self, now: Instant, reason: String) -> ReopenAction {
        if let Some(existing) = &self.exhausted {
            return ReopenAction::Exhausted(existing.clone());
        }
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= Self::MAX_REOPEN_FAILURES {
            self.exhausted = Some(reason.clone());
            self.next_attempt = None;
            return ReopenAction::Exhausted(reason);
        }
        let delay = Self::BACKOFF[(self.consecutive_failures - 1).min(Self::BACKOFF.len() - 1)];
        let at = now + delay;
        self.next_attempt = Some(at);
        ReopenAction::WaitUntil(at)
    }

    /// Prunes old loss timestamps once the reopened device is copying healthy
    /// frames past [`Self::FLAP_WINDOW`].
    pub fn on_healthy_frame(&mut self, now: Instant) {
        self.prune_losses(now);
    }

    pub fn is_exhausted(&self) -> bool {
        self.exhausted.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fake Vulkan device verifying object-lifetime validity invariants:
    /// panics if an image is destroyed while a non-lost GPU copy is pending or
    /// if a fence is reset while pending.
    struct FakeGpu {
        fence: FenceStatus,
        wait: WaitOutcome,
        reset: ResetOutcome,
        gpu_busy: bool,
        wait_idle_calls: usize,
        destroyed: Vec<u32>,
    }

    impl Default for FakeGpu {
        fn default() -> Self {
            Self {
                fence: FenceStatus::Signalled,
                wait: WaitOutcome::Signalled,
                reset: ResetOutcome::Reset,
                gpu_busy: false,
                wait_idle_calls: 0,
                destroyed: Vec::new(),
            }
        }
    }

    impl DeviceOps<u32> for FakeGpu {
        fn fence_status(&mut self) -> FenceStatus {
            if matches!(self.fence, FenceStatus::Signalled) {
                self.gpu_busy = false;
            }
            self.fence.clone()
        }

        fn wait_fence(&mut self, _timeout_ns: u64) -> WaitOutcome {
            if matches!(self.wait, WaitOutcome::Signalled) {
                self.gpu_busy = false;
            }
            self.wait.clone()
        }

        fn reset_fence(&mut self) -> ResetOutcome {
            assert!(!self.gpu_busy, "reset_fence called while GPU copy is busy");
            self.reset.clone()
        }

        fn wait_idle(&mut self) {
            self.wait_idle_calls += 1;
            self.gpu_busy = false;
        }

        fn destroy_image(&mut self, image: u32) {
            assert!(
                !self.gpu_busy,
                "destroy_image({image}) called while non-lost GPU copy is still running"
            );
            self.destroyed.push(image);
        }
    }

    #[test]
    fn device_lost_at_submit_drains_once_and_frees_retired_and_subsequent_targets() {
        let mut flight = Flight::default();
        // First stall a copy and retire an image while stalled.
        let mut gpu = FakeGpu {
            gpu_busy: true,
            wait: WaitOutcome::Failed("TIMEOUT".into()),
            ..Default::default()
        };
        assert!(matches!(
            flight.finish_submit(&mut gpu, SubmitOutcome::Submitted, 1),
            Err(CopyError::Stalled(_))
        ));
        gpu.fence = FenceStatus::Pending;
        flight.free(&mut gpu, 10);
        assert_eq!(flight.retired_len(), 1);
        assert!(gpu.destroyed.is_empty());

        // Now mark the device lost during a later submit (after settling) or directly via lose:
        // first simulate settling via fence signal, then a new submit hitting DeviceLost.
        gpu.fence = FenceStatus::Signalled;
        assert!(flight.settle(&mut gpu));
        assert_eq!(gpu.destroyed, [10]);

        flight.note_target_created();
        gpu.gpu_busy = true;
        assert_eq!(
            flight.finish_submit(&mut gpu, SubmitOutcome::DeviceLost, 1),
            Err(CopyError::Lost)
        );
        assert!(flight.is_lost());
        assert_eq!(gpu.wait_idle_calls, 1);

        // Repeat lose() must not call wait_idle again.
        flight.lose(&mut gpu);
        assert_eq!(gpu.wait_idle_calls, 1);

        // Subsequent target destruction frees immediately rather than queueing.
        flight.destroy_target(&mut gpu, 20);
        assert_eq!(gpu.destroyed, [10, 20]);
        assert_eq!(flight.retired_len(), 0);
        assert!(flight.can_reclaim(true));
    }

    #[test]
    fn device_lost_during_wait_fence_status_and_reset_frees_retired() {
        // 1) DeviceLost during wait_fence
        let mut flight = Flight::default();
        let mut gpu = FakeGpu {
            gpu_busy: true,
            wait: WaitOutcome::DeviceLost,
            ..Default::default()
        };
        assert_eq!(
            flight.finish_submit(&mut gpu, SubmitOutcome::Submitted, 1),
            Err(CopyError::Lost)
        );
        assert!(flight.is_lost());
        assert_eq!(gpu.wait_idle_calls, 1);

        // 2) DeviceLost during fence_status while retired images wait
        let mut flight = Flight::default();
        let mut gpu = FakeGpu {
            gpu_busy: true,
            wait: WaitOutcome::Failed("TIMEOUT".into()),
            fence: FenceStatus::Pending,
            ..Default::default()
        };
        assert!(matches!(
            flight.finish_submit(&mut gpu, SubmitOutcome::Submitted, 1),
            Err(CopyError::Stalled(_))
        ));
        flight.free(&mut gpu, 1);
        flight.free(&mut gpu, 2);
        assert_eq!(flight.retired_len(), 2);

        gpu.fence = FenceStatus::DeviceLost;
        assert_eq!(flight.ready(&mut gpu), Err(CopyError::Lost));
        assert!(flight.is_lost());
        assert_eq!(gpu.wait_idle_calls, 1);
        assert_eq!(gpu.destroyed, [1, 2]);
        assert_eq!(flight.retired_len(), 0);

        // 3) DeviceLost during reset_fence
        let mut flight = Flight::default();
        let mut gpu = FakeGpu {
            reset: ResetOutcome::DeviceLost,
            ..Default::default()
        };
        assert_eq!(
            flight.finish_submit(&mut gpu, SubmitOutcome::Submitted, 1),
            Err(CopyError::Lost)
        );
        assert!(flight.is_lost());
        assert_eq!(gpu.wait_idle_calls, 1);
    }

    #[test]
    fn can_reclaim_requires_lost_zero_live_targets_empty_retired_and_empty_imports() {
        let mut flight = Flight::default();
        let mut gpu = FakeGpu::default();

        // Two panes holding 3 live targets total.
        flight.note_target_created();
        flight.note_target_created();
        flight.note_target_created();
        assert!(!flight.can_reclaim(true));

        // Lose the device: still cannot reclaim while live targets exist.
        flight.lose(&mut gpu);
        assert!(!flight.can_reclaim(true));
        assert_eq!(flight.live_targets(), 3);

        flight.destroy_target(&mut gpu, 1);
        flight.destroy_target(&mut gpu, 2);
        assert!(!flight.can_reclaim(true));

        flight.destroy_target(&mut gpu, 3);
        // Imports still non-empty -> cannot reclaim yet.
        assert!(!flight.can_reclaim(false));
        assert!(flight.can_reclaim(true));
        assert_eq!(gpu.destroyed, [1, 2, 3]);
    }

    #[test]
    fn drop_release_on_lost_device_cleans_up_without_leaking() {
        // Case A: device already lost before Drop.
        let mut flight = Flight::default();
        let mut gpu = FakeGpu::default();
        flight.lose(&mut gpu);
        assert!(flight.release_for_drop(&mut gpu, 1));

        // Case B: device was stalled, then reports DeviceLost during Drop's wait.
        let mut flight = Flight::default();
        let mut gpu = FakeGpu {
            gpu_busy: true,
            wait: WaitOutcome::Failed("TIMEOUT".into()),
            fence: FenceStatus::Pending,
            ..Default::default()
        };
        assert!(matches!(
            flight.finish_submit(&mut gpu, SubmitOutcome::Submitted, 1),
            Err(CopyError::Stalled(_))
        ));
        flight.free(&mut gpu, 42);
        assert_eq!(flight.retired_len(), 1);

        gpu.wait = WaitOutcome::DeviceLost;
        assert!(flight.release_for_drop(&mut gpu, 1));
        assert_eq!(gpu.wait_idle_calls, 1);
        assert_eq!(gpu.destroyed, [42]);

        // Case C: non-lost hung GPU still refuses drop cleanup (must leak).
        let mut flight = Flight::default();
        let mut gpu = FakeGpu {
            gpu_busy: true,
            wait: WaitOutcome::Failed("TIMEOUT".into()),
            fence: FenceStatus::Pending,
            ..Default::default()
        };
        assert!(matches!(
            flight.finish_submit(&mut gpu, SubmitOutcome::Submitted, 1),
            Err(CopyError::Stalled(_))
        ));
        flight.free(&mut gpu, 99);
        assert!(!flight.release_for_drop(&mut gpu, 1));
        assert!(gpu.destroyed.is_empty());
        assert_eq!(flight.retired_len(), 1);
    }

    #[test]
    fn stalled_copy_still_defers_destruction_until_signalled() {
        let mut flight = Flight::default();
        let mut gpu = FakeGpu {
            gpu_busy: true,
            wait: WaitOutcome::Failed("TIMEOUT".into()),
            fence: FenceStatus::Pending,
            ..Default::default()
        };
        flight.note_target_created();
        assert!(matches!(
            flight.finish_submit(&mut gpu, SubmitOutcome::Submitted, 1),
            Err(CopyError::Stalled(_))
        ));
        flight.destroy_target(&mut gpu, 7);
        assert_eq!(flight.live_targets(), 0);
        assert_eq!(flight.retired_len(), 1);
        assert!(gpu.destroyed.is_empty());
        assert!(matches!(flight.ready(&mut gpu), Err(CopyError::Stalled(_))));

        gpu.fence = FenceStatus::Signalled;
        assert_eq!(flight.ready(&mut gpu), Ok(()));
        assert_eq!(gpu.destroyed, [7]);
        assert_eq!(flight.retired_len(), 0);
    }

    #[test]
    fn first_reopen_after_loss_is_immediate_and_resets_backoff_on_success() {
        let mut recovery = BlitterRecovery::default();
        let t0 = Instant::now();
        assert_eq!(recovery.on_device_lost(t0), ReopenAction::TryNow);
        assert_eq!(recovery.check(t0), ReopenAction::TryNow);

        // One failure backs off, then success resets consecutive failure count.
        let t1 = t0 + Duration::from_millis(10);
        let wait = recovery.on_reopen_failed(t1, "still resetting".into());
        assert_eq!(
            wait,
            ReopenAction::WaitUntil(t1 + Duration::from_millis(250))
        );
        assert_eq!(
            recovery.check(t1 + Duration::from_millis(100)),
            ReopenAction::WaitUntil(t1 + Duration::from_millis(250))
        );
        assert_eq!(
            recovery.check(t1 + Duration::from_millis(250)),
            ReopenAction::TryNow
        );

        recovery.on_reopen_succeeded();
        assert_eq!(
            recovery.check(t1 + Duration::from_millis(250)),
            ReopenAction::TryNow
        );
        assert!(!recovery.is_exhausted());
    }

    #[test]
    fn failed_reopens_follow_exponential_backoff_and_exhaust_at_limit() {
        let mut recovery = BlitterRecovery::default();
        let mut now = Instant::now();
        assert_eq!(recovery.on_device_lost(now), ReopenAction::TryNow);

        for expected in BlitterRecovery::BACKOFF {
            let action = recovery.on_reopen_failed(now, "no device".into());
            assert_eq!(action, ReopenAction::WaitUntil(now + expected));
            assert_eq!(
                recovery.check(now + expected - Duration::from_millis(1)),
                ReopenAction::WaitUntil(now + expected)
            );
            now += expected;
            assert_eq!(recovery.check(now), ReopenAction::TryNow);
        }

        let exhausted = recovery.on_reopen_failed(now, "still no device".into());
        assert_eq!(exhausted, ReopenAction::Exhausted("still no device".into()));
        assert!(recovery.is_exhausted());
        assert_eq!(
            recovery.check(now + Duration::from_secs(60)),
            ReopenAction::Exhausted("still no device".into())
        );
    }

    #[test]
    fn rapid_loss_flapping_exhausts_within_window_and_recovers_after_healthy_period() {
        let mut recovery = BlitterRecovery::default();
        let t0 = Instant::now();

        // Two losses separated by > FLAP_WINDOW stay recoverable indefinitely.
        assert_eq!(recovery.on_device_lost(t0), ReopenAction::TryNow);
        recovery.on_reopen_succeeded();
        let t1 = t0 + BlitterRecovery::FLAP_WINDOW + Duration::from_secs(1);
        recovery.on_healthy_frame(t1);
        assert_eq!(recovery.on_device_lost(t1), ReopenAction::TryNow);
        recovery.on_reopen_succeeded();
        let t2 = t1 + Duration::from_secs(5);
        assert_eq!(recovery.on_device_lost(t2), ReopenAction::TryNow);
        recovery.on_reopen_succeeded();

        // A third loss inside FLAP_WINDOW trips the flap guard.
        let t3 = t1 + Duration::from_secs(10);
        assert!(matches!(
            recovery.on_device_lost(t3),
            ReopenAction::Exhausted(_)
        ));
        assert!(recovery.is_exhausted());
    }

    #[test]
    fn free_and_destroy_target_observing_device_lost_reclaims_without_leaving_retired() {
        let mut flight = Flight::default();
        let mut gpu = FakeGpu {
            gpu_busy: true,
            wait: WaitOutcome::Failed("TIMEOUT".into()),
            fence: FenceStatus::Pending,
            ..Default::default()
        };
        flight.note_target_created();
        assert!(matches!(
            flight.finish_submit(&mut gpu, SubmitOutcome::Submitted, 1),
            Err(CopyError::Stalled(_))
        ));
        // Retire one image while stalled.
        flight.free(&mut gpu, 10);
        assert_eq!(flight.retired_len(), 1);

        // Now fence_status observes DeviceLost during destroy_target: both the
        // previously retired image AND the target being destroyed must be freed
        // immediately so `can_reclaim` becomes true with zero stragglers.
        gpu.fence = FenceStatus::DeviceLost;
        flight.destroy_target(&mut gpu, 20);
        assert!(flight.is_lost());
        assert_eq!(gpu.wait_idle_calls, 1);
        assert_eq!(gpu.destroyed, [10, 20]);
        assert_eq!(flight.retired_len(), 0);
        assert!(flight.can_reclaim(true));
    }
}
