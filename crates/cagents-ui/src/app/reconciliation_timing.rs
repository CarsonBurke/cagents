//! Opt-in wall time for shared-view reconciliation on the UI thread.

use std::cell::RefCell;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(super) enum Stage {
    IndexRebuild,
    CardLookupScan,
    ArchivedTerminalScan,
    Admission,
    Projection,
    Save,
    Chrome,
}

impl Stage {
    fn measures_cpu(self) -> bool {
        matches!(
            self,
            Self::Admission | Self::Projection | Self::Save | Self::Chrome
        )
    }
}

#[derive(Clone, Copy, Default)]
struct Timing {
    calls: usize,
    wall: Duration,
    cpu: Option<Duration>,
}

#[derive(Clone, Copy)]
struct Started {
    wall: Instant,
    cpu: Option<Duration>,
}

impl Started {
    fn now(measure_cpu: bool) -> Self {
        Self {
            wall: Instant::now(),
            cpu: measure_cpu.then(thread_cpu_time).flatten(),
        }
    }

    fn elapsed(self) -> (Duration, Option<Duration>) {
        let wall = self.wall.elapsed();
        let cpu = self
            .cpu
            .and_then(|start| thread_cpu_time()?.checked_sub(start));
        (wall, cpu)
    }
}

fn micros(duration: Duration) -> u64 {
    duration.as_micros().min(u64::MAX as u128) as u64
}

#[cfg(unix)]
fn thread_cpu_time() -> Option<Duration> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: time is writable for the duration of the call.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    (status == 0).then(|| Duration::new(time.tv_sec as u64, time.tv_nsec as u32))
}

#[cfg(not(unix))]
fn thread_cpu_time() -> Option<Duration> {
    None
}

const STAGES: usize = Stage::Chrome as usize + 1;

thread_local! {
    static ACTIVE: RefCell<Option<[Timing; STAGES]>> = const { RefCell::new(None) };
}

pub(super) struct Pass {
    started: Option<Started>,
    kind: &'static str,
    cards: usize,
    views: usize,
}

impl Pass {
    pub(super) fn start(kind: &'static str, cards: usize, views: usize) -> Self {
        let started = if tracing::enabled!(target: "cagents::workspace_pipeline", tracing::Level::DEBUG)
        {
            ACTIVE.with(|active| {
                let mut active = active.borrow_mut();
                if active.is_some() {
                    return None;
                }
                *active = Some([Timing::default(); STAGES]);
                Some(Started::now(true))
            })
        } else {
            None
        };
        Self {
            started,
            kind,
            cards,
            views,
        }
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        let Some(started) = self.started else {
            return;
        };
        let (elapsed, cpu) = started.elapsed();
        let Some([index, lookup, archived, admission, projection, save, chrome]) = ACTIVE.take()
        else {
            return;
        };
        // Index, lookup and chrome time may fall inside another stage.
        tracing::debug!(
            target: "cagents::workspace_pipeline",
            stage = "reconciliation_breakdown",
            kind = self.kind,
            cards = self.cards,
            views = self.views,
            elapsed_us = micros(elapsed),
            cpu_us = cpu.map(micros),
            index_rebuilds = index.calls,
            index_rebuild_us = micros(index.wall),
            card_lookup_scans = lookup.calls,
            card_lookup_scan_us = micros(lookup.wall),
            archived_terminal_scans = archived.calls,
            archived_terminal_scan_us = micros(archived.wall),
            admission_us = micros(admission.wall),
            admission_cpu_us = admission.cpu.map(micros),
            projection_us = micros(projection.wall),
            projection_cpu_us = projection.cpu.map(micros),
            save_us = micros(save.wall),
            save_cpu_us = save.cpu.map(micros),
            chrome_calls = chrome.calls,
            chrome_us = micros(chrome.wall),
            chrome_cpu_us = chrome.cpu.map(micros),
            "Reconciled shared views",
        );
    }
}

pub(super) struct Scope(Stage, Option<Started>);

pub(super) fn measure(stage: Stage) -> Scope {
    Scope(
        stage,
        ACTIVE.with(|active| {
            active
                .borrow()
                .is_some()
                .then(|| Started::now(stage.measures_cpu()))
        }),
    )
}

impl Drop for Scope {
    fn drop(&mut self) {
        let Some(started) = self.1 else {
            return;
        };
        let (wall, cpu) = started.elapsed();
        ACTIVE.with(|active| {
            if let Some(stages) = active.borrow_mut().as_mut() {
                let timing = &mut stages[self.0 as usize];
                timing.calls += 1;
                timing.wall += wall;
                if let Some(cpu) = cpu {
                    *timing.cpu.get_or_insert(Duration::ZERO) += cpu;
                }
            }
        });
    }
}
