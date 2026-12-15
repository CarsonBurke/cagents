//! When the GPU may still use what a frame copy touched.
//!
//! The blitter submits one copy at a time and waits for its fence. A copy
//! that outlasts its wait stays on the GPU: until the fence is seen to
//! signal, nothing the copy used may be destroyed, reset, re-recorded or
//! resubmitted. [`Flight`] tracks that, keeps what is freed meanwhile, and
//! decides when the GPU has stalled for good.

use std::time::{Duration, Instant};

use ash::vk;

use super::CopyError;

/// How long a frame copy, or the host's exit, waits for the GPU. A copy
/// takes a few milliseconds; one that takes this long has stalled.
pub const COPY_TIMEOUT_NS: u64 = 1_000_000_000;

/// How long frame copies may stay on the GPU past their waits, added up
/// over copies until one finishes within its wait, before the browser
/// stops copying. A GPU that slow blocks the host for a second per frame.
pub const MAX_STALL: Duration = Duration::from_secs(10);

/// The device's side of a copy: its fence, and the images freed under it.
pub trait Fence {
    type Image;
    /// Whether the fence has signalled, without waiting.
    fn status(&self) -> Result<bool, vk::Result>;
    /// Waits up to `timeout_ns` for the fence to signal.
    fn wait(&self, timeout_ns: u64) -> Result<(), vk::Result>;
    /// # Safety
    ///
    /// The fence has signalled, or was never submitted.
    unsafe fn reset(&self) -> Result<(), vk::Result>;
    /// Waits for a lost device to finish what it was given, which it does
    /// in finite time.
    fn drain(&self);
    /// # Safety
    ///
    /// No submitted work may still use the image.
    unsafe fn destroy(&self, image: Self::Image);
    fn now(&self) -> Instant;
}

pub struct Flight<I> {
    /// A copy was submitted and hasn't been settled: the GPU may still use
    /// its images, the fence and the command buffer.
    in_flight: bool,
    /// The copy in flight has finished, but its fence couldn't be reset for
    /// the next one yet. Nothing is in use.
    signalled: bool,
    /// The device was lost: it copies nothing more, and what it made can be
    /// destroyed whatever was submitted.
    lost: bool,
    /// When the unsettled copy started, if it outlasted its wait, or when
    /// its fence first failed to reset. A reset that keeps failing counts
    /// toward [`MAX_STALL`] although the GPU is idle: no copy can be made
    /// until it succeeds.
    busy_since: Option<Instant>,
    /// How long earlier copies stayed unsettled past their start, since one
    /// last finished within its wait.
    stalled: Duration,
    /// Images freed while a copy was in flight, destroyed once it finishes.
    retired: Vec<I>,
}

impl<I> Default for Flight<I> {
    fn default() -> Self {
        Self {
            in_flight: false,
            signalled: false,
            lost: false,
            busy_since: None,
            stalled: Duration::ZERO,
            retired: Vec::new(),
        }
    }
}

impl<I> Flight<I> {
    /// A copy may be on the GPU, so [`Flight::ready`] has something to
    /// settle. Checked without asking the device.
    pub fn copying(&self) -> bool {
        self.in_flight
    }

    /// Whether the GPU is using nothing, though a copy may not be ready to
    /// submit. Call it after [`Flight::settle`].
    fn idle(&self) -> bool {
        !self.in_flight || self.signalled || self.lost
    }

    /// How long copies have stayed on the GPU past their waits.
    fn stuck(&self, now: Instant) -> Duration {
        self.stalled
            + self
                .busy_since
                .map_or(Duration::ZERO, |since| now.saturating_duration_since(since))
    }

    fn busy(&self, now: Instant) -> CopyError {
        let stuck = self.stuck(now);
        if stuck >= MAX_STALL {
            CopyError::Stuck(stuck)
        } else {
            CopyError::Busy(stuck)
        }
    }

    /// Notes that the device is lost, and waits for what it was given.
    fn lose(&mut self, fence: &impl Fence<Image = I>) {
        if !std::mem::replace(&mut self.lost, true) {
            fence.drain();
        }
    }

    /// Whether no copy is in flight, checked without waiting. A copy that
    /// outlasted its wait and has since finished is settled here: what
    /// waited for it is destroyed, and the fence is reset for the next one.
    /// So is a lost device's, which runs nothing more.
    fn settle(&mut self, fence: &impl Fence<Image = I>) -> bool {
        if !self.in_flight {
            return true;
        }
        if !self.lost && !self.signalled {
            match fence.status() {
                Ok(true) => self.signalled = true,
                Err(vk::Result::ERROR_DEVICE_LOST) => self.lose(fence),
                Ok(false) | Err(_) => return false,
            }
        }
        // The GPU is done with everything, even if the fence still needs
        // resetting before the next copy.
        for image in self.retired.drain(..) {
            // SAFETY: the copy finished, or the device is lost.
            unsafe { fence.destroy(image) };
        }
        let now = fence.now();
        // SAFETY: the fence has signalled.
        if !self.lost && unsafe { fence.reset() }.is_err() {
            self.busy_since.get_or_insert(now);
            return false;
        }
        if let Some(since) = self.busy_since.take() {
            self.stalled += now.saturating_duration_since(since);
        }
        self.in_flight = false;
        self.signalled = false;
        true
    }

    /// Whether a copy can be submitted now, checked without waiting.
    pub fn ready(&mut self, fence: &impl Fence<Image = I>) -> Result<(), CopyError> {
        if !self.settle(fence) {
            return Err(self.busy(fence.now()));
        }
        if self.lost {
            return Err(CopyError::Lost);
        }
        Ok(())
    }

    /// Destroys an image now if no copy may still use it, or else once the
    /// copy finishes.
    pub fn free(&mut self, fence: &impl Fence<Image = I>, image: I) {
        self.settle(fence);
        if self.idle() {
            // SAFETY: no submitted work is left to use it.
            unsafe { fence.destroy(image) };
        } else {
            self.retired.push(image);
        }
    }

    /// Follows a copy's submission, made after [`Flight::ready`], and
    /// waits for it. Ok once the GPU has finished the copy.
    pub fn submitted(
        &mut self,
        fence: &impl Fence<Image = I>,
        submitted: Result<(), vk::Result>,
    ) -> Result<(), CopyError> {
        match submitted {
            Ok(()) => {}
            // Nothing is known of what a lost device took; it runs nothing
            // more, so what it made can go.
            Err(vk::Result::ERROR_DEVICE_LOST) => {
                self.lose(fence);
                return Err(CopyError::Lost);
            }
            // A submission that fails otherwise changes nothing.
            Err(error) => {
                return Err(CopyError::Failed(format!("submit a frame copy: {error}")));
            }
        }
        let started = fence.now();
        self.in_flight = true;
        match fence.wait(COPY_TIMEOUT_NS) {
            Ok(()) => {
                // The GPU keeps up again.
                self.stalled = Duration::ZERO;
                self.signalled = true;
                // If the fence can't be reset yet, the copy counts as in
                // flight and the next one settles it first.
                self.settle(fence);
                Ok(())
            }
            Err(vk::Result::ERROR_DEVICE_LOST) => {
                self.lose(fence);
                self.settle(fence);
                Err(CopyError::Lost)
            }
            // Possibly ordinary contention for the GPU: the frame waits with
            // the others' until the copy finishes.
            Err(_) => {
                self.busy_since = Some(started);
                Err(self.busy(fence.now()))
            }
        }
    }

    /// Before the device goes: waits a while for a copy still on the GPU.
    /// Whether nothing is in use, so that everything can be destroyed.
    pub fn release(&mut self, fence: &impl Fence<Image = I>) -> bool {
        if self.in_flight && !self.signalled && !self.lost {
            // The wait, unlike a status read, reports a loss in finite time.
            match fence.wait(COPY_TIMEOUT_NS) {
                Ok(()) => self.signalled = true,
                Err(vk::Result::ERROR_DEVICE_LOST) => self.lose(fence),
                Err(_) => {}
            }
        }
        self.settle(fence);
        self.idle()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    /// A device whose GPU finishes, stalls or is lost on command. It panics
    /// on anything undefined for a real one.
    struct Gpu {
        now: Cell<Instant>,
        /// A copy was submitted and the GPU hasn't finished it.
        pending: Cell<bool>,
        signalled: Cell<bool>,
        lost: Cell<bool>,
        reset_fails: Cell<bool>,
        /// Reading the status fails without a loss, as only a driver that
        /// breaks the spec would.
        status_fails: Cell<bool>,
        /// A lost device's status still reads as unfinished, as the spec
        /// allows for a while; only a wait must report the loss.
        lost_reads_unfinished: Cell<bool>,
        /// The GPU finishes the copy during the next wait.
        finishes_in_wait: Cell<bool>,
        drains: Cell<u32>,
        destroyed: RefCell<Vec<u32>>,
    }

    impl Gpu {
        fn new() -> Self {
            Self {
                now: Cell::new(Instant::now()),
                pending: Cell::new(false),
                signalled: Cell::new(false),
                lost: Cell::new(false),
                reset_fails: Cell::new(false),
                status_fails: Cell::new(false),
                lost_reads_unfinished: Cell::new(false),
                finishes_in_wait: Cell::new(false),
                drains: Cell::new(0),
                destroyed: RefCell::default(),
            }
        }

        fn advance(&self, by: Duration) {
            self.now.set(self.now.get() + by);
        }

        /// Takes a submitted copy. A fence in use or not reset can't take
        /// one.
        fn submit(&self) {
            assert!(
                !self.pending.get() && !self.signalled.get(),
                "submitted with the fence in use or signalled"
            );
            self.pending.set(true);
        }

        /// Submits a copy the GPU finishes within its wait, or not.
        fn copy(&self, flight: &mut Flight<u32>, finishes: bool) -> Result<(), CopyError> {
            flight.ready(self)?;
            self.submit();
            if finishes {
                self.finish();
            }
            flight.submitted(self, Ok(()))
        }

        fn finish(&self) {
            self.pending.set(false);
            self.signalled.set(true);
        }

        fn destroyed(&self) -> Vec<u32> {
            self.destroyed.borrow().clone()
        }
    }

    impl Fence for Gpu {
        type Image = u32;

        fn status(&self) -> Result<bool, vk::Result> {
            if self.lost.get() {
                if self.lost_reads_unfinished.get() {
                    return Ok(false);
                }
                return Err(vk::Result::ERROR_DEVICE_LOST);
            }
            if self.status_fails.get() {
                return Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY);
            }
            Ok(self.signalled.get())
        }

        fn wait(&self, timeout_ns: u64) -> Result<(), vk::Result> {
            if self.lost.get() {
                return Err(vk::Result::ERROR_DEVICE_LOST);
            }
            if self.finishes_in_wait.take() {
                self.advance(Duration::from_millis(1));
                self.finish();
            }
            if self.signalled.get() {
                return Ok(());
            }
            self.advance(Duration::from_nanos(timeout_ns));
            Err(vk::Result::TIMEOUT)
        }

        unsafe fn reset(&self) -> Result<(), vk::Result> {
            assert!(!self.pending.get(), "reset a fence the GPU may signal");
            if self.reset_fails.get() {
                return Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY);
            }
            self.signalled.set(false);
            Ok(())
        }

        fn drain(&self) {
            self.drains.set(self.drains.get() + 1);
        }

        unsafe fn destroy(&self, image: u32) {
            assert!(
                !self.pending.get() || self.lost.get(),
                "destroyed image {image} the GPU may use"
            );
            self.destroyed.borrow_mut().push(image);
        }

        fn now(&self) -> Instant {
            self.now.get()
        }
    }

    const WAIT: Duration = Duration::from_nanos(COPY_TIMEOUT_NS);

    #[test]
    fn a_copy_that_finishes_in_its_wait_leaves_nothing_in_flight() {
        let gpu = Gpu::new();
        let mut flight = Flight::default();
        assert!(gpu.copy(&mut flight, true).is_ok());
        assert!(!flight.copying());
        flight.free(&gpu, 1);
        assert_eq!(gpu.destroyed(), [1]);
        assert!(flight.ready(&gpu).is_ok());
    }

    #[test]
    fn what_a_stalled_copy_may_use_is_freed_once_it_finishes() {
        let gpu = Gpu::new();
        let mut flight = Flight::default();
        assert!(matches!(
            gpu.copy(&mut flight, false),
            Err(CopyError::Busy(stuck)) if stuck == WAIT
        ));
        flight.free(&gpu, 1);
        gpu.advance(Duration::from_millis(100));
        assert!(matches!(flight.ready(&gpu), Err(CopyError::Busy(_))));
        flight.free(&gpu, 2);
        assert!(gpu.destroyed().is_empty());

        gpu.finish();
        assert!(flight.ready(&gpu).is_ok());
        assert_eq!(gpu.destroyed(), [1, 2]);
        flight.free(&gpu, 3);
        assert_eq!(gpu.destroyed(), [1, 2, 3]);
        assert!(gpu.copy(&mut flight, true).is_ok());
    }

    #[test]
    fn a_fence_that_cant_be_reset_frees_everything_and_is_retried() {
        let gpu = Gpu::new();
        let mut flight = Flight::default();
        assert!(gpu.copy(&mut flight, false).is_err());
        flight.free(&gpu, 1);
        gpu.finish();
        gpu.reset_fails.set(true);

        assert!(matches!(flight.ready(&gpu), Err(CopyError::Busy(_))));
        assert_eq!(gpu.destroyed(), [1]);
        // Nothing is in use, so freeing doesn't wait for the reset.
        flight.free(&gpu, 2);
        assert_eq!(gpu.destroyed(), [1, 2]);
        assert!(flight.release(&gpu));

        gpu.reset_fails.set(false);
        assert!(flight.ready(&gpu).is_ok());
        assert!(gpu.copy(&mut flight, true).is_ok());
    }

    #[test]
    fn a_copy_finished_in_its_wait_is_kept_when_its_fence_cant_be_reset() {
        let gpu = Gpu::new();
        let mut flight = Flight::default();
        gpu.reset_fails.set(true);
        assert!(gpu.copy(&mut flight, true).is_ok());
        assert!(flight.copying());
        assert!(matches!(flight.ready(&gpu), Err(CopyError::Busy(_))));
        gpu.reset_fails.set(false);
        assert!(flight.ready(&gpu).is_ok());
    }

    #[test]
    fn a_device_lost_at_submission_copies_nothing_more() {
        let gpu = Gpu::new();
        let mut flight = Flight::default();
        gpu.lost.set(true);
        assert!(matches!(
            flight.submitted(&gpu, Err(vk::Result::ERROR_DEVICE_LOST)),
            Err(CopyError::Lost)
        ));
        assert_eq!(gpu.drains.get(), 1);
        assert!(matches!(flight.ready(&gpu), Err(CopyError::Lost)));
        flight.free(&gpu, 1);
        assert_eq!(gpu.destroyed(), [1]);
        assert!(flight.release(&gpu));
    }

    #[test]
    fn a_device_lost_during_the_wait_leaves_nothing_in_flight() {
        let gpu = Gpu::new();
        let mut flight = Flight::default();
        flight.ready(&gpu).unwrap();
        gpu.submit();
        gpu.lost.set(true);
        assert!(matches!(
            flight.submitted(&gpu, Ok(())),
            Err(CopyError::Lost)
        ));
        assert!(!flight.copying());
        flight.free(&gpu, 1);
        assert_eq!(gpu.destroyed(), [1]);
        assert!(matches!(flight.ready(&gpu), Err(CopyError::Lost)));
        assert_eq!(gpu.drains.get(), 1);
    }

    #[test]
    fn a_submission_that_fails_otherwise_leaves_nothing_in_flight() {
        let gpu = Gpu::new();
        let mut flight = Flight::default();
        flight.ready(&gpu).unwrap();
        assert!(matches!(
            flight.submitted(&gpu, Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)),
            Err(CopyError::Failed(_))
        ));
        assert!(!flight.copying());
        flight.free(&gpu, 1);
        assert_eq!(gpu.destroyed(), [1]);
        assert!(gpu.copy(&mut flight, true).is_ok());
        assert_eq!(gpu.drains.get(), 0);
    }

    #[test]
    fn a_fence_whose_status_cant_be_read_is_still_busy() {
        let gpu = Gpu::new();
        let mut flight = Flight::default();
        assert!(gpu.copy(&mut flight, false).is_err());
        flight.free(&gpu, 1);
        gpu.finish();
        gpu.status_fails.set(true);
        assert!(matches!(flight.ready(&gpu), Err(CopyError::Busy(_))));
        assert!(gpu.destroyed().is_empty());
        gpu.status_fails.set(false);
        assert!(flight.ready(&gpu).is_ok());
        assert_eq!(gpu.destroyed(), [1]);
    }

    #[test]
    fn a_device_lost_during_the_exits_wait_frees_everything() {
        let gpu = Gpu::new();
        let mut flight = Flight::default();
        assert!(gpu.copy(&mut flight, false).is_err());
        flight.free(&gpu, 1);
        gpu.lost.set(true);
        gpu.lost_reads_unfinished.set(true);
        assert!(flight.release(&gpu));
        assert_eq!(gpu.destroyed(), [1]);
        assert_eq!(gpu.drains.get(), 1);
    }

    #[test]
    fn a_fence_that_keeps_failing_to_reset_is_stuck_after_the_limit() {
        let gpu = Gpu::new();
        let mut flight = Flight::default();
        gpu.reset_fails.set(true);
        assert!(gpu.copy(&mut flight, true).is_ok());
        gpu.advance(MAX_STALL);
        assert!(matches!(flight.ready(&gpu), Err(CopyError::Stuck(_))));
    }

    #[test]
    fn a_device_lost_after_a_stalled_copy_frees_what_waited() {
        let gpu = Gpu::new();
        let mut flight = Flight::default();
        assert!(gpu.copy(&mut flight, false).is_err());
        flight.free(&gpu, 1);
        gpu.lost.set(true);
        assert!(matches!(flight.ready(&gpu), Err(CopyError::Lost)));
        assert_eq!(gpu.destroyed(), [1]);
        assert!(matches!(flight.ready(&gpu), Err(CopyError::Lost)));
        assert_eq!(gpu.drains.get(), 1);
    }

    #[test]
    fn a_copy_that_never_finishes_is_stuck_after_the_limit() {
        let gpu = Gpu::new();
        let mut flight = Flight::default();
        assert!(gpu.copy(&mut flight, false).is_err());
        gpu.advance(MAX_STALL - WAIT - Duration::from_millis(1));
        assert!(matches!(flight.ready(&gpu), Err(CopyError::Busy(_))));
        gpu.advance(Duration::from_millis(1));
        assert!(matches!(
            flight.ready(&gpu),
            Err(CopyError::Stuck(stuck)) if stuck == MAX_STALL
        ));
        // Nothing is destroyed under the GPU on the way out.
        flight.free(&gpu, 1);
        assert!(!flight.release(&gpu));
        assert!(gpu.destroyed().is_empty());
    }

    #[test]
    fn copies_that_each_outlast_their_wait_add_up_to_the_limit() {
        let gpu = Gpu::new();
        let mut flight = Flight::default();
        let mut stalls = 0;
        let stuck = loop {
            match gpu.copy(&mut flight, false) {
                Err(CopyError::Busy(_)) => {}
                Err(CopyError::Stuck(stuck)) => break stuck,
                _ => panic!("a stalled copy was taken"),
            }
            stalls += 1;
            // Each finishes soon after its wait, and the next frame follows.
            gpu.advance(Duration::from_millis(200));
            gpu.finish();
            assert!(flight.ready(&gpu).is_ok());
        };
        assert_eq!(stalls, 8);
        assert!(stuck >= MAX_STALL);
    }

    #[test]
    fn a_copy_within_its_wait_clears_the_stall() {
        let gpu = Gpu::new();
        let mut flight = Flight::default();
        for _ in 0..5 {
            assert!(gpu.copy(&mut flight, false).is_err());
            gpu.finish();
            assert!(flight.ready(&gpu).is_ok());
        }
        assert!(gpu.copy(&mut flight, true).is_ok());
        for _ in 0..5 {
            assert!(matches!(
                gpu.copy(&mut flight, false),
                Err(CopyError::Busy(_))
            ));
            gpu.finish();
            assert!(flight.ready(&gpu).is_ok());
        }
    }

    #[test]
    fn time_between_stalls_does_not_count() {
        let gpu = Gpu::new();
        let mut flight = Flight::default();
        assert!(gpu.copy(&mut flight, false).is_err());
        gpu.finish();
        assert!(flight.ready(&gpu).is_ok());
        gpu.advance(Duration::from_secs(60));
        assert!(matches!(
            gpu.copy(&mut flight, false),
            Err(CopyError::Busy(stuck)) if stuck == 2 * WAIT
        ));
    }

    #[test]
    fn release_waits_for_a_copy_that_finishes() {
        let gpu = Gpu::new();
        let mut flight = Flight::default();
        assert!(gpu.copy(&mut flight, false).is_err());
        flight.free(&gpu, 1);
        gpu.finishes_in_wait.set(true);
        assert!(flight.release(&gpu));
        assert_eq!(gpu.destroyed(), [1]);
    }
}
