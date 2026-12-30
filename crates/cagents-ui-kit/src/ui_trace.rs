//! Opt-in development trace of the UI thread's work, for finding stalls.
//!
//! With `CAGENTS_UI_TRACE` set in a development build, the UI logs a summary
//! every five seconds: how long its thread spent in `update`, by message, and
//! in `view`, `subscription`, and the window content's layout, draw, event
//! handling, tree diff, operations, accessibility tree and overlay
//! collection. A [`region`] of the view breaks its share of those out beneath
//! the totals. It also counts what made the window lay itself out again after
//! an event, by the code that invalidated the layout. Each window also gives the work and pacing of the frames the
//! shell presented, from the vendored runtime's frame hook. It also logs each
//! call over [`SLOW`] as it returns and each frame over `SLOW_FRAME` with what
//! filled it, and, through [`latency_to_next_frame`], how long an input took to reach the screen. For a view
//! that takes several frames to show, [`opening`] lists all that ran until it did. Times are
//! wall-clock time on the UI thread. A nested `update` counts towards the
//! outermost one. Overlays lay out and draw outside the root, as do the
//! libcosmic chrome and the renderer, so they are not counted. Without the
//! variable, or in other builds, a scope checks one flag and records nothing.

use cosmic::iced::advanced::widget::{Id, Operation, Tree};
use cosmic::iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector};
use cosmic::{Element, Renderer, Theme};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt::{self, Debug, Write as _};
use std::panic::Location;
use std::time::{Duration, Instant};

/// A single call this long is logged as it returns.
const SLOW: Duration = Duration::from_millis(50);
/// A frame that took the UI thread this long is logged with what filled it.
#[cfg(any(test, feature = "development"))]
const SLOW_FRAME: Duration = Duration::from_millis(100);
const WINDOW: Duration = Duration::from_secs(5);
/// How many steps a view's opening lists.
#[cfg(any(test, feature = "development"))]
const TIMELINE_STEPS: usize = 400;
/// How much of a message's `Debug` output is formatted to name it.
const LABEL_BYTES: usize = 96;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Phase {
    Update,
    View,
    Subscription,
    Layout,
    Draw,
    Event,
    /// Reconciling the new view with the retained widget tree.
    Diff,
    /// Widget operations, such as focus and scrolling, run over the tree.
    Operate,
    /// Building the accessibility tree.
    A11y,
    /// Collecting the overlays, such as menus, that widgets have open.
    Overlay,
    /// The derived-state projection that ends an `update`, named by the
    /// projection it ran and the update's message, and each of its stages.
    /// These are shares of the update's time, so they add to no total.
    Projection,
}

pub fn enabled() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if FORCE_ENABLED.with(Cell::get) {
        return true;
    }
    #[cfg(feature = "development")]
    {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| {
            let enabled = cagents::diagnostics::ui_trace_log::requested();
            if enabled {
                cosmic::iced::runtime::frame::observe(frame);
            }
            enabled
        })
    }
    #[cfg(not(feature = "development"))]
    {
        false
    }
}

/// Logs a line without waiting for it to be written.
macro_rules! log {
    ($($line:tt)*) => { write_line(format!($($line)*)) };
}

fn write_line(mut line: String) {
    line.push('\n');
    cagents::diagnostics::ui_trace_log::write(line.into_bytes());
}

/// Reads the setting before the shell starts, so that its frame clock finds
/// the observer whichever traced call comes first.
///
/// `optimized` says whether the application's own crates were built with
/// optimization. `dev-runtime` optimizes only dependencies, which roughly
/// doubles the application's share and can reorder which parts look costly,
/// so every summary of such a build says so.
pub fn install(optimized: bool) {
    UNOPTIMIZED.store(!optimized, std::sync::atomic::Ordering::Relaxed);
    let _ = enabled();
}

/// Set by [`install`] for a build whose application crates are unoptimized.
static UNOPTIMIZED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Times one call until it is dropped.
#[must_use]
pub struct Scope(Option<Entry>);

struct Entry {
    phase: Phase,
    /// Names the call beneath its phase's total, unless it is empty.
    label: Box<str>,
    /// Whether the call adds to its phase's total. A region's layout, draw
    /// and event handling are shares of the root's, so they don't.
    total: bool,
    started: Instant,
}

pub fn scope(phase: Phase) -> Scope {
    Scope(enabled().then(|| Entry::new(phase, Box::from(""), true)))
}

impl Entry {
    fn new(phase: Phase, label: Box<str>, total: bool) -> Self {
        Self {
            phase,
            label,
            total,
            started: Instant::now(),
        }
    }
}

/// Times one labeled share of a phase, such as the sidebar's part of
/// `view` or the chat's part of `subscription`, reported beneath the phase's
/// total without adding to it.
pub fn part(phase: Phase, label: &'static str) -> Scope {
    Scope(enabled().then(|| Entry::new(phase, Box::from(label), false)))
}

/// Records an observed duration under `(phase, label)` without adding to the
/// phase's UI-thread busy total or logging a slow UI-thread call (for example,
/// how long visible long text waited for its off-thread layout).
pub fn sample(phase: Phase, label: &'static str, duration: Duration) {
    if !enabled() {
        return;
    }
    RECORDER.with_borrow_mut(|recorder| {
        recorder
            .labels
            .entry((phase, Box::from(label)))
            .or_default()
            .add(duration);
        recorder.roll();
    });
}

/// Times one `update`, named by its message's variants, such as
/// `ChatUi(Stream`. A nested update is part of the outermost one.
pub fn update(message: &dyn Debug) -> Scope {
    if !enabled() {
        return Scope(None);
    }
    let depth = UPDATE_DEPTH.get();
    UPDATE_DEPTH.set(depth + 1);
    if depth > 0 {
        return Scope(None);
    }
    let label = label(message);
    UPDATE_LABEL.with_borrow_mut(|current| current.clone_from(&label));
    Scope(Some(Entry::new(Phase::Update, label, true)))
}

/// Attributes a dispatched handler within the outer update's measured time.
pub fn dispatch(message: &dyn Debug) -> Scope {
    Scope(enabled().then(|| {
        Entry::new(
            Phase::Update,
            format!("dispatch {}", label(message)).into(),
            false,
        )
    }))
}

/// Times the projection an update ends with, named by its kind and the
/// outermost update's message, such as `Full KeyEvent`.
pub fn projection(kind: &'static str) -> Scope {
    if !enabled() {
        return Scope(None);
    }
    let label = UPDATE_LABEL.with_borrow(|message| format!("{kind} {message}"));
    #[cfg(any(test, feature = "development"))]
    if kind != "Postlude" {
        UPDATE_PROJECTION.set(kind);
    }
    Scope(Some(Entry::new(Phase::Projection, label.into(), false)))
}

/// Times one stage of the projection an update ends with, such as
/// `stage sidebar_channels`, summed over every update.
pub fn projection_stage(stage: &'static str) -> Scope {
    if !enabled() {
        return Scope(None);
    }
    Scope(Some(Entry::new(
        Phase::Projection,
        format!("stage {stage}").into(),
        false,
    )))
}

impl Drop for Scope {
    fn drop(&mut self) {
        if !enabled() {
            return;
        }
        match self.0.take() {
            Some(entry) => {
                // Only an update's own scope entered a depth; a labeled share
                // of one, from `part`, did not.
                if entry.phase == Phase::Update && entry.total {
                    UPDATE_DEPTH.set(UPDATE_DEPTH.get().saturating_sub(1));
                }
                let elapsed = entry.started.elapsed();
                RECORDER.with_borrow_mut(|recorder| recorder.record(entry, elapsed));
            }
            // A nested update's scope still unwinds its depth.
            None if UPDATE_DEPTH.get() > 1 => UPDATE_DEPTH.set(UPDATE_DEPTH.get() - 1),
            None => {}
        }
    }
}

thread_local! {
    #[cfg(any(test, feature = "test-support"))]
    static FORCE_ENABLED: Cell<bool> = const { Cell::new(false) };
    #[cfg(any(test, feature = "development"))]
    static FILLED: RefCell<Filled> = RefCell::new(Filled::default());
    static UPDATE_DEPTH: Cell<usize> = const { Cell::new(0) };
    /// The outermost update's message, which names its projection.
    static UPDATE_LABEL: RefCell<Box<str>> = RefCell::new(Box::from(""));
    /// The projection the outermost update last ran, until it returns.
    #[cfg(any(test, feature = "development"))]
    static UPDATE_PROJECTION: Cell<&'static str> = const { Cell::new("") };
    static RECORDER: RefCell<Recorder> = RefCell::new(Recorder::new());
    /// The view that is opening, and when that began.
    static OPENING: Cell<Option<(&'static str, Instant)>> = const { Cell::new(None) };
    /// What ran since that view began to open.
    #[cfg(any(test, feature = "development"))]
    static TIMELINE: RefCell<Option<Timeline>> = const { RefCell::new(None) };
    /// What was [`asked`] for and has yet to arrive, and since when.
    static ASKED: RefCell<Vec<(&'static str, Instant)>> = const { RefCell::new(Vec::new()) };
    /// Moments waiting for the next presented frame, by what they began.
    static AWAITING_FRAME: RefCell<Vec<(&'static str, Instant)>> = const { RefCell::new(Vec::new()) };
}

/// Runs `f` with tracing enabled on the current thread and returns every
/// recorded `(phase, label)`'s `(count, total, max)`.
#[cfg(any(test, feature = "test-support"))]
pub fn capture_labels(f: impl FnOnce()) -> HashMap<(Phase, Box<str>), (u64, Duration, Duration)> {
    struct Restore {
        was_enabled: bool,
        previous: Option<Recorder>,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            FORCE_ENABLED.with(|flag| flag.set(self.was_enabled));
            if let Some(previous) = self.previous.take() {
                RECORDER.with_borrow_mut(|recorder| *recorder = previous);
            }
        }
    }
    let previous =
        RECORDER.with_borrow_mut(|recorder| std::mem::replace(recorder, Recorder::new()));
    let was_enabled = FORCE_ENABLED.with(|flag| flag.replace(true));
    let mut guard = Restore {
        was_enabled,
        previous: Some(previous),
    };
    f();
    FORCE_ENABLED.with(|flag| flag.set(guard.was_enabled));
    let recorded = RECORDER
        .with_borrow_mut(|recorder| std::mem::replace(recorder, guard.previous.take().unwrap()));
    recorded
        .labels
        .into_iter()
        .map(|(key, stat)| (key, (stat.count, stat.total, stat.max)))
        .collect()
}

/// Logs, when the shell next presents a frame, how long it has been since
/// `since`, as `ui-trace latency LABEL MS`: for the time from an input to the
/// first frame that shows its effect, such as the key that opens a popup.
pub fn latency_to_next_frame(label: &'static str, since: Instant) {
    if enabled() {
        AWAITING_FRAME.with_borrow_mut(|awaiting| awaiting.push((label, since)));
    }
}

/// Logs how long this process has been running, as `ui-trace startup LABEL
/// MS`, to say where the time to a usable window goes.
pub fn startup(label: &'static str) {
    if enabled() {
        log!(
            "ui-trace startup {label} {:.1} ms",
            process_started().elapsed().as_secs_f64() * 1e3
        );
    }
}

/// When this process started, which `/proc` gives to 10 ms. Elsewhere, the
/// first call.
fn process_started() -> Instant {
    static STARTED: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *STARTED.get_or_init(|| {
        let now = Instant::now();
        let running = || {
            // Both count from the same boot; Linux fixes the tick at 1/100 s.
            let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
            let ticks: f64 = stat.rsplit_once(") ")?.1.split(' ').nth(19)?.parse().ok()?;
            let uptime = std::fs::read_to_string("/proc/uptime").ok()?;
            let uptime: f64 = uptime.split(' ').next()?.parse().ok()?;
            Duration::try_from_secs_f64(uptime - ticks / 100.0).ok()
        };
        running()
            .and_then(|running| now.checked_sub(running))
            .unwrap_or(now)
    })
}

/// Begins timing a view that opens before all it shows has been read, such as
/// a conversation or a comparison. The time runs to the first frame drawn
/// after [`opened`], and is logged with what the thread did meanwhile. Opening
/// another view starts over.
pub fn opening(label: &'static str) {
    if enabled() {
        let now = Instant::now();
        OPENING.set(Some((label, now)));
        #[cfg(any(test, feature = "development"))]
        TIMELINE.set(Some(Timeline::new(now)));
    }
}

/// Whether a view that [`opening`] named is still to be complete.
pub fn is_opening() -> bool {
    enabled() && OPENING.get().is_some()
}

/// The view being built shows all that was opened.
pub fn opened() {
    if let Some((label, since)) = OPENING.take() {
        latency_to_next_frame(label, since);
    }
}

/// Begins timing something read beside whatever view is [`opening`], such as
/// Changes, until it [`arrived`]. Asking again starts it over.
pub fn asked(label: &'static str) {
    if enabled() {
        ASKED.with_borrow_mut(|asked| {
            asked.retain(|(other, _)| *other != label);
            asked.push((label, Instant::now()));
        });
    }
}

/// What was [`asked`] for is in the next view, so the time runs to the first
/// frame that shows it. Does nothing when it wasn't asked for.
pub fn arrived(label: &'static str) {
    if let Some(since) = no_longer_asked(label) {
        latency_to_next_frame(label, since);
    }
}

/// What was [`asked`] for could not be read or is no longer wanted, so no
/// time is logged.
pub fn forget(label: &'static str) {
    no_longer_asked(label);
}

fn no_longer_asked(label: &'static str) -> Option<Instant> {
    ASKED.with_borrow_mut(|asked| {
        let index = asked.iter().position(|(other, _)| *other == label)?;
        Some(asked.swap_remove(index).1)
    })
}

#[derive(Default)]
struct Stat {
    count: u64,
    total: Duration,
    max: Duration,
}

impl Stat {
    fn add(&mut self, elapsed: Duration) {
        self.count += 1;
        self.total += elapsed;
        self.max = self.max.max(elapsed);
    }
}

impl fmt::Display for Stat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:.1} ms n={} max {:.1} ms",
            self.total.as_secs_f64() * 1e3,
            self.count,
            self.max.as_secs_f64() * 1e3
        )
    }
}

/// What the UI thread did since a view began to open, in order. The totals of
/// a [`WINDOW`] say what cost the most, but not what the view waited for.
#[cfg(any(test, feature = "development"))]
struct Timeline {
    since: Instant,
    steps: Vec<Step>,
    /// How many came after the first [`TIMELINE_STEPS`].
    left_out: usize,
}

/// A call, or a run of calls of one name.
#[cfg(any(test, feature = "development"))]
struct Step {
    at: Duration,
    name: String,
    calls: Stat,
}

#[cfg(any(test, feature = "development"))]
impl Timeline {
    fn new(since: Instant) -> Self {
        Self {
            since,
            steps: Vec::new(),
            left_out: 0,
        }
    }

    fn add(&mut self, started: Instant, name: String, elapsed: Duration) {
        if let Some(step) = self.steps.last_mut().filter(|step| step.name == name) {
            step.calls.add(elapsed);
        } else if self.steps.len() < TIMELINE_STEPS {
            let mut calls = Stat::default();
            calls.add(elapsed);
            self.steps.push(Step {
                at: started.saturating_duration_since(self.since),
                name,
                calls,
            });
        } else {
            self.left_out += 1;
        }
    }

    /// A line for each step, by when it began: a call returns after those
    /// made within it.
    fn lines(mut self) -> Vec<String> {
        self.steps.sort_by_key(|step| step.at);
        let mut lines: Vec<_> = self
            .steps
            .iter()
            .map(|Step { at, name, calls }| {
                format!("ui-trace   +{:.1} {name} {calls}", at.as_secs_f64() * 1e3)
            })
            .collect();
        if self.left_out > 0 {
            lines.push(format!("ui-trace   and {} more", self.left_out));
        }
        lines
    }
}

/// The UI thread's work since it last presented a frame.
#[cfg(any(test, feature = "development"))]
#[derive(Default)]
struct Filled {
    phases: HashMap<Phase, Stat>,
    /// What the thread had used as the previous frame was presented.
    thread: Option<ThreadUse>,
}

/// What the kernel counted of a thread so far.
#[cfg(any(test, feature = "development"))]
#[derive(Clone, Copy)]
struct ThreadUse {
    cpu: Duration,
    /// Ready to run, waiting for a processor. Only Linux tells.
    queued: Option<Duration>,
    /// Page faults that read from disk.
    disk_faults: u64,
}

#[cfg(any(test, feature = "development"))]
impl Filled {
    fn add(&mut self, phase: Phase, elapsed: Duration) {
        self.phases.entry(phase).or_default().add(elapsed);
    }

    /// Starts over for the next frame. Says what filled this one if it was
    /// slow: each phase, longest first, then the time in none of them. Work
    /// spread over a longer `interval` need not have blocked anything. Of a
    /// frame's time beyond the CPU's, `queued` went to other threads on a busy
    /// machine and the rest to waiting: for a lock, the display or the disk.
    fn finish(
        &mut self,
        work: Duration,
        interval: Option<Duration>,
        thread: Option<ThreadUse>,
    ) -> Option<String> {
        let phases = std::mem::take(&mut self.phases);
        let before = std::mem::replace(&mut self.thread, thread);
        if work < SLOW_FRAME {
            return None;
        }
        let mut line = format!("ui-trace frame {:.1} ms", work.as_secs_f64() * 1e3);
        if let Some(interval) = interval {
            let _ = write!(line, " in {:.1} ms", interval.as_secs_f64() * 1e3);
        }
        if let Some((now, before)) = thread.zip(before) {
            let cpu = now.cpu.saturating_sub(before.cpu);
            let _ = write!(line, " cpu {:.1} ms", cpu.as_secs_f64() * 1e3);
            if let Some((now, before)) = now.queued.zip(before.queued) {
                let queued = now.saturating_sub(before);
                let _ = write!(line, " queued {:.1} ms", queued.as_secs_f64() * 1e3);
            }
            let faults = now.disk_faults.saturating_sub(before.disk_faults);
            if faults > 0 {
                let _ = write!(line, " disk faults {faults}");
            }
        }
        let named: Duration = phases.values().map(|stat| stat.total).sum();
        let mut phases: Vec<_> = phases.into_iter().collect();
        phases.sort_by_key(|(phase, stat)| (std::cmp::Reverse(stat.total), *phase));
        for (phase, stat) in phases {
            let _ = write!(line, " | {phase:?} {stat}");
        }
        let _ = write!(
            line,
            " | other {:.1} ms",
            work.saturating_sub(named).as_secs_f64() * 1e3
        );
        Some(line)
    }
}

/// What the calling thread has used so far.
#[cfg(feature = "development")]
fn thread_use() -> Option<ThreadUse> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the clock writes one timespec, which outlives the call.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    (status == 0).then(|| ThreadUse {
        cpu: Duration::new(time.tv_sec as u64, time.tv_nsec as u32),
        queued: queued(),
        disk_faults: disk_faults(),
    })
}

/// How long the calling thread was ready to run without a processor.
#[cfg(all(feature = "development", target_os = "linux"))]
fn queued() -> Option<Duration> {
    // Time on a processor, time waiting for one, and turns, in nanoseconds.
    let stat = std::fs::read_to_string("/proc/thread-self/schedstat").ok()?;
    let nanos = stat.split_whitespace().nth(1)?.parse().ok()?;
    Some(Duration::from_nanos(nanos))
}

#[cfg(all(feature = "development", not(target_os = "linux")))]
fn queued() -> Option<Duration> {
    None
}

#[cfg(all(feature = "development", target_os = "linux"))]
fn disk_faults() -> u64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: the call fills the whole struct when it succeeds.
    unsafe {
        if libc::getrusage(libc::RUSAGE_THREAD, usage.as_mut_ptr()) == 0 {
            usage.assume_init().ru_majflt as u64
        } else {
            0
        }
    }
}

#[cfg(all(feature = "development", not(target_os = "linux")))]
fn disk_faults() -> u64 {
    0
}

struct Recorder {
    started: Instant,
    phases: HashMap<Phase, Stat>,
    labels: HashMap<(Phase, Box<str>), Stat>,
    /// Events after which the window lays itself out again, by the code that
    /// first invalidated the layout and the event's kind.
    relayouts: HashMap<(&'static Location<'static>, Box<str>), u64>,
    /// The shell's work for each frame it presented.
    frames: Vec<Duration>,
    /// The time between consecutive presented frames.
    intervals: Vec<Duration>,
    /// How presenting each frame went, where the compositor reports it.
    #[cfg(feature = "development")]
    presents: Vec<cosmic::iced::advanced::graphics::present::Timing>,
}

/// Records a frame the shell presented.
#[cfg(feature = "development")]
fn frame(frame: cosmic::iced::runtime::frame::Frame) {
    static FIRST: std::sync::Once = std::sync::Once::new();
    FIRST.call_once(|| startup("first frame"));
    if frame.missed_key_presses > 0 {
        log!("ui-trace keys missed a frame {}", frame.missed_key_presses);
    }
    let arrivals = frame
        .key_presses
        .into_iter()
        .map(|since| ("key press queued", since));
    for (label, since) in AWAITING_FRAME.take().into_iter().chain(arrivals) {
        let elapsed = frame.presented_at.saturating_duration_since(since);
        log!(
            "ui-trace latency {label} {:.1} ms",
            elapsed.as_secs_f64() * 1e3
        );
    }
    let opened = TIMELINE.with_borrow_mut(|timeline| {
        if let Some(timeline) = timeline {
            timeline.add(frame.presented_at, "frame".to_owned(), frame.work);
        }
        timeline.take_if(|_| OPENING.get().is_none())
    });
    if opened.is_some() {
        static SHOWN: std::sync::Once = std::sync::Once::new();
        SHOWN.call_once(|| startup("first view shown"));
    }
    for line in opened.into_iter().flat_map(Timeline::lines) {
        write_line(line);
    }
    let slow =
        FILLED.with_borrow_mut(|filled| filled.finish(frame.work, frame.interval, thread_use()));
    if let Some(line) = slow {
        write_line(line);
    }
    RECORDER.with_borrow_mut(|recorder| {
        recorder.frames.push(frame.work);
        recorder.intervals.extend(frame.interval);
        recorder
            .presents
            .extend(cosmic::iced::advanced::graphics::present::take());
        recorder.roll();
    });
}

/// `values`' median, 95th, 99th percentile and maximum, nearest-rank.
fn quantiles(values: &mut [Duration]) -> String {
    values.sort_unstable();
    let at = |quantile: f64| {
        let rank = (quantile * values.len() as f64).ceil() as usize;
        values[rank.clamp(1, values.len()) - 1].as_secs_f64() * 1e3
    };
    format!(
        "p50 {:.2} p95 {:.2} p99 {:.2} max {:.2} ms",
        at(0.5),
        at(0.95),
        at(0.99),
        at(1.0)
    )
}

impl Recorder {
    /// Each presentation stage's quantiles, and the thread's CPU time over
    /// the whole presentation, whose shortfall from its wall time is time
    /// the thread was blocked, as on the GPU or the compositor, or preempted.
    #[cfg(feature = "development")]
    fn report_presents(&self) {
        use cosmic::iced::advanced::graphics::present::Timing;
        if self.presents.is_empty() {
            return;
        }
        let stages: [(&str, fn(&Timing) -> Option<Duration>); 9] = [
            ("total", |timing| Some(timing.total)),
            ("cpu", |timing| timing.cpu),
            ("acquire", |timing| Some(timing.acquire)),
            ("prepare", |timing| Some(timing.prepare)),
            ("render", |timing| Some(timing.render)),
            ("trim", |timing| Some(timing.trim)),
            ("finish", |timing| Some(timing.finish)),
            ("submit", |timing| Some(timing.submit)),
            ("swap", |timing| Some(timing.swap)),
        ];
        for (stage, read) in stages {
            let mut values: Vec<_> = self.presents.iter().filter_map(read).collect();
            if !values.is_empty() {
                log!(
                    "ui-trace   Present {stage} n={} {}",
                    values.len(),
                    quantiles(&mut values)
                );
            }
        }
        let mut layers: Vec<_> = self
            .presents
            .iter()
            .filter_map(|timing| timing.layers)
            .collect();
        if !layers.is_empty() {
            layers.sort_unstable();
            let at = |quantile: f64| {
                let rank = (quantile * layers.len() as f64).ceil() as usize;
                layers[rank.clamp(1, layers.len()) - 1]
            };
            log!(
                "ui-trace   Present layers n={} p50 {} p95 {} max {}",
                layers.len(),
                at(0.5),
                at(0.95),
                at(1.0)
            );
        }
    }

    fn new() -> Self {
        Self {
            started: Instant::now(),
            phases: HashMap::new(),
            labels: HashMap::new(),
            relayouts: HashMap::new(),
            frames: Vec::new(),
            intervals: Vec::new(),
            #[cfg(feature = "development")]
            presents: Vec::new(),
        }
    }

    fn record(&mut self, entry: Entry, elapsed: Duration) {
        #[cfg(any(test, feature = "development"))]
        let started = entry.started;
        let Entry {
            phase,
            label,
            total,
            ..
        } = entry;
        if elapsed >= SLOW {
            log!(
                "ui-trace slow {phase:?} {label} {:.1} ms",
                elapsed.as_secs_f64() * 1e3
            );
        }
        if total {
            self.phases.entry(phase).or_default().add(elapsed);
            #[cfg(any(test, feature = "development"))]
            {
                FILLED.with_borrow_mut(|filled| filled.add(phase, elapsed));
                let projection = match phase {
                    Phase::Update => UPDATE_PROJECTION.take(),
                    _ => "",
                };
                TIMELINE.with_borrow_mut(|timeline| {
                    if let Some(timeline) = timeline {
                        let name = [format!("{phase:?}").as_str(), projection, &label]
                            .into_iter()
                            .filter(|part| !part.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ");
                        timeline.add(started, name, elapsed);
                    }
                });
            }
        }
        if !label.is_empty() {
            self.labels.entry((phase, label)).or_default().add(elapsed);
        }
        self.roll();
    }

    /// Reports and starts a new window once this one is complete.
    fn roll(&mut self) {
        let window = self.started.elapsed();
        if window >= WINDOW {
            self.report(window);
            *self = Self::new();
        }
    }

    fn report(&mut self, window: Duration) {
        let busy: Duration = self.phases.values().map(|stat| stat.total).sum();
        let mut line = format!(
            "ui-trace {:.1}s: busy {:.0} ms ({:.0}%)",
            window.as_secs_f64(),
            busy.as_secs_f64() * 1e3,
            100.0 * busy.as_secs_f64() / window.as_secs_f64()
        );
        if UNOPTIMIZED.load(std::sync::atomic::Ordering::Relaxed) {
            line.push_str(" [unoptimized application build]");
        }
        let mut phases: Vec<_> = self.phases.iter().collect();
        phases.sort_by_key(|(phase, _)| **phase);
        for (phase, stat) in phases {
            let _ = write!(line, " | {phase:?} {stat}");
        }
        write_line(line);
        if !self.frames.is_empty() {
            log!(
                "ui-trace   Frames n={} work {}",
                self.frames.len(),
                quantiles(&mut self.frames)
            );
        }
        if !self.intervals.is_empty() {
            log!(
                "ui-trace   Frames interval {}",
                quantiles(&mut self.intervals)
            );
        }
        #[cfg(feature = "development")]
        self.report_presents();
        let mut relayouts: Vec<_> = self.relayouts.iter().collect();
        relayouts.sort_by_key(|(source, count)| (std::cmp::Reverse(**count), *source));
        for ((source, event), count) in relayouts {
            log!("ui-trace   Relayout n={count} by {source} on {event}");
        }
        let mut labels: Vec<_> = self.labels.iter().collect();
        labels.sort_by_key(|((phase, _), stat)| (*phase, std::cmp::Reverse(stat.total)));
        let mut shown = HashMap::<Phase, usize>::new();
        for ((phase, label), stat) in labels {
            let limit = match phase {
                Phase::Update => Some(16),
                Phase::Projection => Some(40),
                _ => None,
            };
            let count = shown.entry(*phase).or_default();
            *count += 1;
            if limit.is_some_and(|limit| *count > limit) {
                continue;
            }
            log!("ui-trace   {phase:?} {label} {stat}");
        }
    }
}

/// The message's outer two variant names, from its bounded `Debug` output.
/// Payloads, which may hold what someone typed, are formatted only up to
/// the bound and never kept: the label ends with the second variant's name.
pub fn label(message: &dyn Debug) -> Box<str> {
    let mut bounded = Bounded(String::with_capacity(LABEL_BYTES));
    // Stopping early is the point; the error only reports it.
    let _ = write!(bounded, "{message:?}");
    variants(&bounded.0).into()
}

fn variants(debug: &str) -> &str {
    let name = |text: &str| {
        text.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
            .unwrap_or(text.len())
    };
    let first = name(debug);
    match debug[first..].strip_prefix('(') {
        Some(rest) => &debug[..first + 1 + name(rest)],
        None => &debug[..first],
    }
}

/// Keeps the first [`LABEL_BYTES`] of what is written to it, then fails, so
/// a large message stops formatting there.
struct Bounded(String);

impl fmt::Write for Bounded {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let room = LABEL_BYTES - self.0.len();
        if text.len() <= room {
            self.0.push_str(text);
            return Ok(());
        }
        let mut end = room;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.0.push_str(&text[..end]);
        Err(fmt::Error)
    }
}

/// Times the window's layout, draw and event handling when tracing, and is
/// the element itself otherwise.
pub fn root<'a, Message: 'a>(content: Element<'a, Message>) -> Element<'a, Message> {
    region("", content)
}

/// Times one part of the view's layout, draw and event handling, inside the
/// [`root`], when tracing, and is the element itself otherwise.
pub fn region<'a, Message: 'a>(
    label: &'static str,
    content: Element<'a, Message>,
) -> Element<'a, Message> {
    if enabled() {
        Element::new(Region { label, content })
    } else {
        content
    }
}

struct Region<'a, Message> {
    /// Empty for the root, whose calls are the phases' totals.
    label: &'static str,
    content: Element<'a, Message>,
}

impl<Message> Region<'_, Message> {
    fn scope(&self, phase: Phase) -> Scope {
        Scope(Some(Entry::new(
            phase,
            Box::from(self.label),
            self.label.is_empty(),
        )))
    }

    /// Event handling, named by its region and the event's kind, such as
    /// `sidebar Window(RedrawRequested`.
    fn event_scope(&self, event: &Event) -> Scope {
        let region = if self.label.is_empty() {
            "window"
        } else {
            self.label
        };
        Scope(Some(Entry::new(
            Phase::Event,
            format!("{region} {}", label(event)).into(),
            self.label.is_empty(),
        )))
    }
}

impl<Message> Widget<Message, Theme, Renderer> for Region<'_, Message> {
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn id(&self) -> Option<Id> {
        self.content.as_widget().id()
    }

    fn set_id(&mut self, id: Id) {
        self.content.as_widget_mut().set_id(id);
    }

    fn diff(&mut self, tree: &mut Tree) {
        let _scope = self.scope(Phase::Diff);
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let _scope = self.scope(Phase::Layout);
        let node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        layout::Node::with_children(node.size(), vec![node])
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let _scope = self.scope(Phase::Draw);
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            child(layout),
            cursor,
            viewport,
        );
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let _scope = self.scope(Phase::Operate);
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            child(layout),
            renderer,
            operation,
        );
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if self.label.is_empty()
            && matches!(
                event,
                Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed { repeat: false, .. })
            )
            && let Some(since) = cosmic::iced::runtime::frame::timestamp()
        {
            // From the window's handling of a key press to the frame that
            // follows it, which shows its effect if it had one.
            latency_to_next_frame("key press", since);
        }
        let _scope = self.event_scope(event);
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            child(layout),
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        if self.label.is_empty()
            && let Some(source) = shell.layout_invalidation()
        {
            RECORDER.with_borrow_mut(|recorder| {
                *recorder
                    .relayouts
                    .entry((source, label(event)))
                    .or_default() += 1;
            });
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            child(layout),
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let _scope = self.scope(Phase::Overlay);
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            child(layout),
            renderer,
            viewport,
            translation,
        )
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        let _scope = self.scope(Phase::A11y);
        self.content
            .as_widget()
            .a11y_nodes(child(layout), &tree.children[0], cursor)
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            child(layout),
            renderer,
            destinations,
        );
    }
}

fn child(layout: Layout<'_>) -> Layout<'_> {
    layout
        .children()
        .next()
        .expect("the root lays out its content as its only child")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_asked_for_is_timed_once_until_it_arrives() {
        let waiting = || {
            AWAITING_FRAME
                .take()
                .into_iter()
                .map(|(label, _)| label)
                .collect::<Vec<_>>()
        };
        capture_labels(|| {
            // A read nobody waits for, as a poll's, logs nothing.
            arrived("changes shown");
            assert!(waiting().is_empty());
            asked("changes shown");
            asked("file shown");
            asked("changes shown");
            arrived("changes shown");
            arrived("changes shown");
            assert_eq!(waiting(), ["changes shown"]);
            forget("file shown");
            arrived("file shown");
            assert!(waiting().is_empty());
        });
    }

    #[test]
    fn frame_quantiles_are_nearest_rank() {
        let mut frames: Vec<_> = (1..=200).rev().map(Duration::from_millis).collect();
        assert_eq!(
            quantiles(&mut frames),
            "p50 100.00 p95 190.00 p99 198.00 max 200.00 ms"
        );
        let mut one = vec![Duration::from_micros(2_500)];
        assert_eq!(
            quantiles(&mut one),
            "p50 2.50 p95 2.50 p99 2.50 max 2.50 ms"
        );
    }

    #[test]
    fn a_slow_frame_says_what_filled_it() {
        let ms = Duration::from_millis;
        let used = |cpu, queued, disk_faults| {
            Some(ThreadUse {
                cpu: ms(cpu),
                queued: Some(ms(queued)),
                disk_faults,
            })
        };
        let mut filled = Filled::default();
        filled.add(Phase::Layout, ms(30));
        assert_eq!(filled.finish(ms(40), None, used(500, 10, 2)), None);
        filled.add(Phase::Update, ms(20));
        filled.add(Phase::Layout, ms(160));
        filled.add(Phase::Layout, ms(150));
        assert_eq!(
            filled
                .finish(ms(350), Some(ms(900)), used(750, 70, 5))
                .unwrap(),
            "ui-trace frame 350.0 ms in 900.0 ms cpu 250.0 ms queued 60.0 ms disk faults 3 | \
             Layout 310.0 ms n=2 max 160.0 ms | Update 20.0 ms n=1 max 20.0 ms | other 20.0 ms"
        );
    }

    #[test]
    fn a_view_that_opens_lists_what_ran_meanwhile_in_order() {
        let ms = Duration::from_millis;
        let since = Instant::now();
        let mut timeline = Timeline::new(since);
        // The update that opened the view began a little before it.
        timeline.add(since - ms(1), "Update Full Open".into(), ms(9));
        let mut ran = |at, name: &str, took| timeline.add(since + ms(at), name.into(), ms(took));
        ran(10, "Update Unchanged Parsed", 1);
        ran(12, "Update Unchanged Parsed", 3);
        // A call returns after those within it.
        ran(21, "Layout", 4);
        ran(20, "Diff", 6);
        ran(30, "frame", 25);
        assert_eq!(
            timeline.lines(),
            [
                "ui-trace   +0.0 Update Full Open 9.0 ms n=1 max 9.0 ms",
                "ui-trace   +10.0 Update Unchanged Parsed 4.0 ms n=2 max 3.0 ms",
                "ui-trace   +20.0 Diff 6.0 ms n=1 max 6.0 ms",
                "ui-trace   +21.0 Layout 4.0 ms n=1 max 4.0 ms",
                "ui-trace   +30.0 frame 25.0 ms n=1 max 25.0 ms",
            ]
        );
        let mut timeline = Timeline::new(since);
        for step in 0..TIMELINE_STEPS + 2 {
            timeline.add(since, format!("Event {step}"), ms(1));
        }
        let lines = timeline.lines();
        assert_eq!(lines.len(), TIMELINE_STEPS + 1);
        assert_eq!(lines.last().unwrap(), "ui-trace   and 2 more");
    }

    #[test]
    fn a_frame_counts_event_handling_but_not_waiting() {
        use cosmic::iced::runtime::frame::{Clock, Frame};
        thread_local! {
            static FRAMES: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
        }
        let clock =
            Clock::reporting_to(|frame| FRAMES.with_borrow_mut(|frames| frames.push(frame)));
        let busy = Duration::from_millis(20);
        let wait = Duration::from_millis(200);
        drop(clock.handling());
        std::thread::sleep(wait);
        {
            let _handling = clock.handling();
            std::thread::sleep(busy);
            clock.presented();
            // The rest of this event belongs to the next frame.
            std::thread::sleep(busy);
        }
        std::thread::sleep(wait);
        let _handling = clock.handling();
        clock.presented();
        let frames = FRAMES.with_borrow(Clone::clone);
        assert_eq!(frames.len(), 2);
        // Each frame took one busy stretch; neither counts the waits.
        for frame in &frames {
            assert!(frame.work >= busy && frame.work < wait, "{frames:?}");
        }
        assert!(frames[0].interval.is_none());
        assert!(
            frames[1]
                .interval
                .is_some_and(|interval| interval >= busy + wait)
        );
    }

    #[test]
    fn key_arrivals_are_reported_once_after_dispatch() {
        use cosmic::iced::runtime::frame::{Clock, Frame};
        thread_local! {
            static FRAMES: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
        }
        let clock =
            Clock::reporting_to(|frame| FRAMES.with_borrow_mut(|frames| frames.push(frame)));
        let arrival = Instant::now() - Duration::from_millis(20);
        let next_arrival = arrival + Duration::from_millis(5);
        let _handling = clock.handling();

        clock.queue_key_press(arrival);
        clock.presented();
        clock.dispatch_key_presses();
        clock.queue_key_press(next_arrival);
        clock.presented();
        // Drawn twice, as a popup's frame can be, before the key's turn.
        clock.presented();
        clock.dispatch_key_presses();
        clock.presented();
        clock.presented();

        let frames = FRAMES.take();
        let missed: Vec<_> = frames.iter().map(|f| f.missed_key_presses).collect();
        assert_eq!(missed, [1, 1, 0, 0, 0]);
        assert!(frames[0].key_presses.is_empty());
        assert_eq!(frames[1].key_presses, [arrival]);
        assert!(frames[1].presented_at - arrival >= Duration::from_millis(20));
        assert!(frames[2].key_presses.is_empty());
        assert_eq!(frames[3].key_presses, [next_arrival]);
        assert!(frames[4].key_presses.is_empty());
    }

    #[test]
    fn a_message_is_named_by_its_outer_two_variants() {
        assert_eq!(variants("ChatUi(Stream { id: 4 })"), "ChatUi(Stream");
        assert_eq!(variants("Tick"), "Tick");
        assert_eq!(variants("KeyEvent { event: X }"), "KeyEvent");
        assert_eq!(variants("Sidebar(Toggle(ProjectId(7)))"), "Sidebar(Toggle");
    }

    #[test]
    fn a_large_message_stops_formatting_at_the_bound() {
        struct Huge;
        impl Debug for Huge {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Workspace(Observed(")?;
                for _ in 0..1_000_000 {
                    f.write_str("é, ")?;
                }
                f.write_str("))")
            }
        }
        assert_eq!(&*label(&Huge), "Workspace(Observed");
    }
}
