//! The status bar's reading of how loaded this window's device is: its
//! processors, memory and home disk, each as a ring and a percentage.
//!
//! The daemon on the device sends a reading only when a figure shown here
//! moves, so a steady device redraws nothing. Steady-state live updates
//! (`Live` -> `Live`) write into a per-window [`SharedDeviceLoad`] and ask for
//! a draw-only frame (`window::Action::RedrawAll`) without rebuilding the
//! window's view or re-laying out open chat panes.
use super::*;
use crate::device::{DeviceEndpoint, registry};
use crate::device_stats::{CRITICAL_PERCENT, DeviceStats, WARNING_PERCENT};
use crate::interaction::{RichTip, TipRow};
use cosmic::iced::futures::SinkExt;
use std::cell::RefCell;
use std::sync::{
    RwLock,
    atomic::{AtomicU64, Ordering},
};

/// What the window knows of its device's load.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum DeviceLoad {
    /// No reading has arrived on the current connection yet.
    #[default]
    Waiting,
    Live(DeviceStats),
    /// The device is not reporting; the reason is shown on hover.
    Unavailable(String),
}

/// How an incoming device load reading relates to the previous one.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum LoadChange {
    /// Identical to the current reading: no wakeup needed.
    Unchanged,
    /// Steady-state `Live` -> `Live` update: the shared cell is updated in
    /// place and only needs a redraw, not a view rebuild or workspace layout.
    LiveUpdated,
    /// Availability or variant transition (`Waiting`/`Unavailable` <-> `Live`,
    /// or `Waiting` <-> `Unavailable`), or a disk that filled up or has room
    /// again: route through
    /// `Message::DeviceLoadTransition` so the view rebuilds cleanly without
    /// carrying a payload that could overwrite a newer live reading.
    Transition,
}

/// Per-window live device load shared between the background watcher,
/// `Cagents`, and the status bar's [`DeviceLoadStatus`] widget.
#[derive(Clone, Debug)]
pub struct SharedDeviceLoad(Arc<SharedDeviceLoadInner>);

#[derive(Debug)]
struct SharedDeviceLoadInner {
    load: RwLock<DeviceLoad>,
    generation: AtomicU64,
    /// Advances whenever a load update can change `DeviceLoadStatus`'s layout
    /// width (variant transition or any gauge crossing `CALM_PERCENT` /
    /// `WARNING_PERCENT`), so a retained status bar relayouts immediately while
    /// calm steady-state ticks stay zero-rebuild.
    layout_epoch: AtomicU64,
}

impl Default for SharedDeviceLoad {
    fn default() -> Self {
        Self::new(DeviceLoad::Waiting)
    }
}

impl SharedDeviceLoad {
    pub fn new(initial: DeviceLoad) -> Self {
        Self(Arc::new(SharedDeviceLoadInner {
            load: RwLock::new(initial),
            generation: AtomicU64::new(0),
            layout_epoch: AtomicU64::new(0),
        }))
    }

    pub fn get(&self) -> DeviceLoad {
        self.0
            .load
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn generation(&self) -> u64 {
        self.0.generation.load(Ordering::Acquire)
    }

    pub(in crate::app) fn layout_epoch(&self) -> u64 {
        self.0.layout_epoch.load(Ordering::Acquire)
    }

    pub(in crate::app) fn same_load(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Updates the stored reading and classifies whether a view rebuild is
    /// required or a draw-only refresh suffices.
    pub(super) fn apply(&self, next: DeviceLoad) -> LoadChange {
        let mut guard = self
            .0
            .load
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *guard == next {
            return LoadChange::Unchanged;
        }
        // The disk filling up, or having room again, raises or withdraws a
        // notice, which the view has to show.
        let stay_live = matches!((&*guard, &next), (DeviceLoad::Live(_), DeviceLoad::Live(_)))
            && disk_fill(&guard) == disk_fill(&next);
        let layout_changed = !stay_live || gauge_bands(&guard) != gauge_bands(&next);
        *guard = next;
        self.0.generation.fetch_add(1, Ordering::Release);
        if layout_changed {
            self.0.layout_epoch.fetch_add(1, Ordering::Release);
        }
        if stay_live {
            LoadChange::LiveUpdated
        } else {
            LoadChange::Transition
        }
    }

    /// Sets the reading from `Cagents::update(Message::DeviceLoad(..))`.
    pub(super) fn set(&self, next: DeviceLoad) {
        let _ = self.apply(next);
    }
}

impl PartialEq<DeviceLoad> for SharedDeviceLoad {
    fn eq(&self, other: &DeviceLoad) -> bool {
        *self
            .0
            .load
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            == *other
    }
}

/// Owns the window's live device-load watch task. Dropping it immediately
/// hangs up the daemon connection and aborts the task stream so a status bar
/// nobody can see neither polls nor wakes the UI thread.
pub(super) struct LoadWatch {
    _task: iced::task::Handle,
    link: Arc<Mutex<Link>>,
}

impl Drop for LoadWatch {
    fn drop(&mut self) {
        close_link(&self.link);
    }
}

/// What the background watch stream hands to the iced runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchUpdate {
    Rebuild,
    Redraw,
}

/// One figure as the bar draws it.
struct Gauge {
    percent: Option<u8>,
}

impl Gauge {
    /// Whether the figure is high, having been so or not when it was last laid
    /// out. One near the line keeps its answer, so a figure that wavers there
    /// doesn't come and go.
    fn is_high(&self, was: bool) -> bool {
        self.percent
            .is_some_and(|percent| percent >= if was { CALM_PERCENT } else { WARNING_PERCENT })
    }
}

/// Where a high figure is no longer one: a little under
/// [`WARNING_PERCENT`], where it became one.
const CALM_PERCENT: u8 = WARNING_PERCENT - 5;
/// The narrowest window whose bar always shows every figure. In a narrower
/// one only a high figure is shown; the device popup has them all then.
const ALL_GAUGES_WIDTH: f32 = 1200.0;

const GAUGE_LABELS: [&str; 3] = ["CPU", "RAM", "Disk"];
/// Which figures fill up, and so read "92% full" once they are high.
const FILLS: [bool; 3] = [false, true, true];
/// The one figure whose ring takes a color: agents and builds fail once the
/// disk is full, and only the person can make room. A busy processor or memory
/// is ordinary while agents work.
const DISK: usize = 2;
const ITEM_GAP: f32 = space::XXS * 2.0;
const GROUP_GAP: f32 = space::S + space::XXS;

fn gauges(load: &DeviceLoad) -> [Gauge; 3] {
    let stats = match load {
        DeviceLoad::Live(stats) => Some(stats),
        _ => None,
    };
    [
        Gauge {
            percent: stats.and_then(|stats| stats.cpu).map(|cpu| cpu.percent),
        },
        Gauge {
            percent: stats
                .and_then(|stats| stats.memory)
                .and_then(|memory| memory.percent()),
        },
        Gauge {
            percent: stats
                .and_then(|stats| stats.disk)
                .and_then(|disk| disk.percent()),
        },
    ]
}

fn gauge_bands(load: &DeviceLoad) -> [u8; 3] {
    gauges(load).map(|gauge| match gauge.percent {
        None => 0,
        Some(percent) if percent < CALM_PERCENT => 1,
        Some(percent) if percent < WARNING_PERCENT => 2,
        Some(_) => 3,
    })
}

/// How the device's home disk stands, as far as its notice goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiskFill {
    Unknown,
    /// Room enough that filling up again is news.
    Room,
    /// Under the line, but so little that a disk that was over it may cross
    /// it again any moment.
    Close,
    Full,
}

/// What this window has said of a full disk since it last had room.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct DiskNotice {
    said: bool,
    /// The person saw or dismissed it. Kept across restarts, so that it isn't
    /// said to them again.
    pub(super) seen: bool,
}

impl DiskNotice {
    pub(super) fn restored(seen: bool) -> Self {
        Self { said: seen, seen }
    }
}

/// A disk that was full has room once this much of it is free again.
const ROOMY_PERCENT: u8 = CRITICAL_PERCENT - 5;

fn disk_fill(load: &DeviceLoad) -> DiskFill {
    let [_, _, disk] = gauges(load);
    match disk.percent {
        None => DiskFill::Unknown,
        Some(percent) if percent >= CRITICAL_PERCENT => DiskFill::Full,
        Some(percent) if percent > ROOMY_PERCENT => DiskFill::Close,
        Some(_) => DiskFill::Room,
    }
}

/// A size as people read one: gigabytes to a tenth below a hundred, whole
/// gigabytes below a thousand, and terabytes to a hundredth above.
fn size(bytes: u64) -> String {
    let gigabytes = bytes as f64 / 1e9;
    if gigabytes < 100.0 {
        format!("{gigabytes:.1} GB")
    } else if gigabytes < 999.5 {
        format!("{gigabytes:.0} GB")
    } else {
        format!("{:.2} TB", gigabytes / 1e3)
    }
}

/// The hover text: what each figure measures, in full, under the device's
/// name.
pub(super) fn detail(load: &DeviceLoad, device: &str) -> RichTip<'static> {
    let (title, device) = match device {
        "This computer" => (device.to_owned(), "this computer"),
        device => (device.to_owned(), device),
    };
    let stats = match load {
        DeviceLoad::Waiting => return RichTip::new(format!("Reading {device}'s load…")),
        DeviceLoad::Unavailable(reason) => return RichTip::new(reason.clone()),
        DeviceLoad::Live(stats) => stats,
    };
    let missing = |label: &'static str, why: &'static str| TipRow::new(label, why).secondary();
    RichTip::new(title).rows([
        match stats.cpu {
            Some(cpu) => TipRow::new("CPU", format!("{}%", cpu.percent)).detail(format!(
                "{} core{} · load average {:.1}",
                cpu.cores,
                if cpu.cores == 1 { "" } else { "s" },
                f64::from(cpu.load_centi) / 100.0
            )),
            None => missing("CPU", "measuring…"),
        },
        match stats.memory {
            Some(memory) => TipRow::new(
                "Memory",
                format!("{} of {}", size(memory.used), size(memory.total)),
            )
            .detail_maybe(
                (memory.swap_total > 0).then(|| format!("swap {}", size(memory.swap_used))),
            ),
            None => missing("Memory", "unavailable"),
        },
        match stats.disk {
            Some(disk) => TipRow::new(
                "Home disk",
                format!("{} of {}", size(disk.used), size(disk.total)),
            ),
            None => missing("Home disk", "unavailable"),
        },
    ])
}

/// What the bar shows once `next` arrives over `held`. A new watch may be
/// answered before the device was read, and then without processor use, which
/// takes two readings. The last figures stand until it has its own.
fn carried(held: &DeviceLoad, next: DeviceLoad) -> DeviceLoad {
    match (held, next) {
        (DeviceLoad::Live(_), DeviceLoad::Waiting) => held.clone(),
        (DeviceLoad::Live(held), DeviceLoad::Live(next)) if next.cpu.is_none() => {
            DeviceLoad::Live(DeviceStats {
                cpu: held.cpu,
                ..next
            })
        }
        (_, next) => next,
    }
}

fn endpoint_label(endpoint: DeviceEndpoint) -> &'static str {
    endpoint
        .profile()
        .map_or("This computer", |device| device.name.as_str())
}

fn unavailable_reason(device: &str, health: &crate::daemon_health::State) -> String {
    if matches!(health, crate::daemon_health::State::Incompatible { .. }) {
        format!("{device} isn't reporting its load.")
    } else {
        format!("{device} isn't reporting its load. Retrying…")
    }
}

impl Cagents {
    /// Starts or stops this window's device-load watch to match whether the
    /// status bar can be seen and the daemon is available: it is shown, the
    /// window isn't hidden, and the daemon is reachable. Otherwise the
    /// [`LoadWatch`] is dropped, which hangs up at once so the daemon stops
    /// sampling for it and no redraws fire.
    pub(super) fn sync_device_load_watch(&mut self) -> Task<Message> {
        if !self.settings.show_status_bar || self.refresh_ui.is_occluded() {
            self.device_ui.load_watch = None;
            self.device_ui.load_watch_suspended = false;
            return Task::none();
        }
        if self.daemon_health_ui.health.unavailable() {
            self.device_ui.load_watch = None;
            self.device_ui.load_watch_suspended = true;
            return Task::none();
        }
        self.device_ui.load_watch_suspended = false;
        if self.device_ui.load_watch.is_some() {
            return Task::none();
        }
        let (task, watch) = watch_load_task(registry().primary(), self.device_ui.load.clone());
        self.device_ui.load_watch = Some(watch);
        task
    }

    /// Keeps the status bar's device load and its watch aligned with the
    /// primary daemon's health. An outage immediately drops any watch (hanging
    /// up a blocked stats read and preventing buffered live samples from
    /// racing) and clears stale live readings to unavailable; recovery resets
    /// to waiting and resumes watching when the bar can be seen. While one
    /// daemon replaces another, the figures stand until the next one reports.
    pub(super) fn device_load_daemon_health_changed(
        &mut self,
        answered_again: bool,
    ) -> Task<Message> {
        if self.daemon_health_ui.health.unavailable() {
            if self.device_ui.load_watch.take().is_some() {
                self.device_ui.load_watch_suspended =
                    self.settings.show_status_bar && !self.refresh_ui.is_occluded();
            }
            if matches!(
                self.daemon_health_ui.health,
                crate::daemon_health::State::Away { .. }
            ) {
                return Task::none();
            }
            let reason = unavailable_reason(
                endpoint_label(registry().primary()),
                &self.daemon_health_ui.health,
            );
            self.device_ui.load.set(DeviceLoad::Unavailable(reason));
            return Task::none();
        }
        if answered_again {
            let resume =
                self.device_ui.load_watch.take().is_some() || self.device_ui.load_watch_suspended;
            self.device_ui.load_watch_suspended = false;
            // Any other outage has taken the figures down by now.
            let stand = resume && matches!(self.device_ui.load.get(), DeviceLoad::Live(_));
            if !stand {
                self.device_ui.load.set(DeviceLoad::Waiting);
            }
            if resume {
                return self.sync_device_load_watch();
            }
        }
        Task::none()
    }

    /// Clears pre-sleep device load readings and replaces any active watch so
    /// a silently severed post-sleep socket cannot keep stale figures on
    /// screen until keepalive times out, and a fresh watch's initial `Waiting`
    /// cannot carry pre-sleep readings back onto the bar.
    pub(super) fn device_load_computer_woke(&mut self) -> Task<Message> {
        let had_watch = self.device_ui.load_watch.take().is_some();
        if self.daemon_health_ui.health.unavailable() {
            if had_watch {
                self.device_ui.load_watch_suspended =
                    self.settings.show_status_bar && !self.refresh_ui.is_occluded();
            }
            let reason = unavailable_reason(
                endpoint_label(registry().primary()),
                &self.daemon_health_ui.health,
            );
            self.device_ui.load.set(DeviceLoad::Unavailable(reason));
            return Task::none();
        }
        let resume = had_watch || self.device_ui.load_watch_suspended;
        self.device_ui.load_watch_suspended = false;
        self.device_ui.load.set(DeviceLoad::Waiting);
        if resume {
            self.sync_device_load_watch()
        } else {
            Task::none()
        }
    }

    /// Says once, in Notices, that the device's home disk is almost full, and
    /// takes it back once there is room. Agents stop with it, and the ring in
    /// the status bar doesn't say what to do.
    pub(super) fn say_disk_is_full(&mut self) -> Task<Message> {
        let fill = disk_fill(&self.device_ui.load.get());
        let before = &mut self.device_ui.disk_notice;
        match fill {
            DiskFill::Full if !before.said => {
                before.said = true;
                self.report_notice(self.full_disk_notice());
                Task::none()
            }
            DiskFill::Room if before.said => {
                let saved = std::mem::take(before).seen;
                self.resolve_notice(NoticeKey::DiskNearlyFull);
                if saved {
                    self.save_window_view_task()
                } else {
                    Task::none()
                }
            }
            _ => Task::none(),
        }
    }

    fn full_disk_notice(&self) -> TransientNotice {
        let disk = match crate::device::selected() {
            Some(device) => format!("The home disk of {}", device.name),
            None => "Your home disk".to_owned(),
        };
        let notice = TransientNotice::warning(
            Raised::Background,
            format!("{disk} is almost full. Agents and builds fail when it runs out of space."),
        )
        .with_key(NoticeKey::DiskNearlyFull);
        if self.offers_finished_worktrees() {
            notice.with_details(
                "With Delete finished worktrees on, in the Projects settings, cagents deletes each worktree after its pull request merged, if it holds no unsaved work.",
            )
        } else {
            notice
        }
    }

    /// Whether having finished worktrees deleted is a way to more room that
    /// the person hasn't taken yet. This window's settings are this
    /// computer's, not those of a device it works on.
    pub(super) fn offers_finished_worktrees(&self) -> bool {
        cfg!(target_os = "linux")
            && crate::device::selected().is_none()
            && !self.settings.delete_finished_worktrees
            && std::env::var_os("HOME").is_some_and(|home| self.has_worktrees_in(Path::new(&home)))
    }

    /// Whether a project has a worktree beside its main checkout in `home`.
    fn has_worktrees_in(&self, home: &Path) -> bool {
        self.sidebar_model.projects.iter().any(|project| {
            project.worktrees.iter().any(|worktree| {
                project.folder() != worktree.path && worktree.path.starts_with(home)
            })
        })
    }

    /// The device's load for the status bar: read-only, beside the device
    /// chooser it describes. The figures are quiet until one is high, and
    /// in a narrower window only that one is shown.
    pub(super) fn device_load_status(&self) -> Element<'_, Message> {
        build_device_load_status(&self.device_load_status_props())
    }

    /// Owned props for [`build_device_load_status`], used by the retained
    /// status bar subtree.
    pub(in crate::app) fn device_load_status_props(&self) -> DeviceLoadStatusProps {
        let selected = crate::device::selected()
            .map(|device| device.name.as_str())
            .unwrap_or("local");
        DeviceLoadStatusProps {
            load: self.device_ui.load.clone(),
            layout_epoch: self.device_ui.load.layout_epoch(),
            device: super::device_ui::device_label(selected).to_owned(),
            figures: if self.status_bar_shows_load() {
                Figures::All
            } else {
                Figures::High
            },
        }
    }

    /// Whether the status bar has room for every figure, high or not.
    fn status_bar_shows_load(&self) -> bool {
        self.window_geometry.width >= ALL_GAUGES_WIDTH
    }

    /// Every figure of the device's load, for the device popup of a window
    /// whose status bar doesn't already show them right beneath it.
    pub(super) fn device_load_figures(&self) -> Option<Element<'_, Message>> {
        (!self.status_bar_shows_load()).then(|| self.device_load(Figures::Plain))
    }

    fn device_load(&self, figures: Figures) -> Element<'_, Message> {
        let selected = crate::device::selected()
            .map(|device| device.name.as_str())
            .unwrap_or("local");
        build_device_load_status(&DeviceLoadStatusProps {
            load: self.device_ui.load.clone(),
            layout_epoch: self.device_ui.load.layout_epoch(),
            device: super::device_ui::device_label(selected).to_owned(),
            figures,
        })
    }
}

/// Owned, `PartialEq` props for the status bar's live [`DeviceLoadStatus`] widget.
#[derive(Clone)]
pub(in crate::app) struct DeviceLoadStatusProps {
    load: SharedDeviceLoad,
    layout_epoch: u64,
    device: String,
    figures: Figures,
}

impl PartialEq for DeviceLoadStatusProps {
    fn eq(&self, other: &Self) -> bool {
        self.layout_epoch == other.layout_epoch
            && self.figures == other.figures
            && self.device == other.device
            && self.load.same_load(&other.load)
    }
}

impl Eq for DeviceLoadStatusProps {}

pub(in crate::app) fn build_device_load_status(
    props: &DeviceLoadStatusProps,
) -> Element<'static, Message> {
    let load = props.load.clone();
    let device = props.device.clone();
    let gen_load = load.clone();
    let tip_load = load.clone();
    let tip_device = device.clone();
    crate::interaction::tooltip_above_live(
        Element::new(DeviceLoadStatus {
            load,
            device,
            figures: props.figures,
        }),
        move || gen_load.generation(),
        move || detail(&tip_load.get(), &tip_device).into(),
    )
}

/// Which figures a [`DeviceLoadStatus`] draws, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Figures {
    /// Every one; a high memory or disk says it is full.
    All,
    /// Only the high ones. With none, it takes no room.
    High,
    /// Every one in the same words, whatever they read.
    Plain,
}

type CaptionParagraph = <cosmic::Renderer as iced::advanced::text::Renderer>::Paragraph;

fn shape_caption(content: &str, font: cosmic::iced::Font) -> CaptionParagraph {
    use iced::{
        Pixels, Size,
        advanced::text::{self, Paragraph as _},
    };
    CaptionParagraph::with_text(text::Text {
        content,
        bounds: Size::new(f32::INFINITY, f32::INFINITY),
        size: Pixels(design::text_caption()),
        line_height: text::LineHeight::Absolute(Pixels(design::line_caption())),
        font,
        align_x: text::Alignment::Left,
        align_y: iced::alignment::Vertical::Top,
        shaping: text::Shaping::Advanced,
        wrapping: text::Wrapping::None,
        ellipsize: text::Ellipsize::None,
    })
}

fn font_system_version() -> iced::advanced::graphics::text::Version {
    iced::advanced::graphics::text::font_system()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .version()
}

/// Retained widget state for [`DeviceLoadStatus`]: keeps a stable a11y node
/// identity, cached ring geometry, static label paragraphs, and generation-
/// keyed value paragraphs so live readings redraw without rebuilding or
/// re-laying out the window, unless a figure becomes high or stops being so.
struct DeviceLoadWidgetState {
    a11y_id: iced_accessibility::Id,
    /// Which figures were high when the widget was last laid out.
    high: [bool; 3],
    rings: [crate::ui_controls::RadialGaugeCache; 3],
    text: RefCell<TextCache>,
}

impl Default for DeviceLoadWidgetState {
    fn default() -> Self {
        Self {
            a11y_id: iced_accessibility::Id::unique(),
            high: [false; 3],
            rings: Default::default(),
            text: RefCell::new(TextCache::default()),
        }
    }
}

#[derive(Default)]
struct TextCache {
    metrics: Option<CaptionMetrics>,
    #[cfg(test)]
    metrics_builds: usize,
    drawn_generation: Option<u64>,
    values: [Option<CaptionParagraph>; 3],
    disk_full: bool,
    known: [bool; 3],
    fractions: [f32; 3],
}

struct CaptionMetrics {
    font_version: iced::advanced::graphics::text::Version,
    typography: u64,
    font: cosmic::iced::Font,
    labels: [CaptionParagraph; 3],
    label_widths: [f32; 3],
    value_slot_width: f32,
    full: CaptionParagraph,
    full_width: f32,
    line_height: f32,
}

impl CaptionMetrics {
    fn measure(
        font_version: iced::advanced::graphics::text::Version,
        typography: u64,
        font: cosmic::iced::Font,
    ) -> Self {
        use iced::advanced::text::Paragraph as _;
        let labels = GAUGE_LABELS.map(|label| shape_caption(label, font));
        let label_widths = [
            labels[0].min_bounds().width,
            labels[1].min_bounds().width,
            labels[2].min_bounds().width,
        ];
        let full = shape_caption("100%", font).min_bounds();
        let dash = shape_caption("—", font).min_bounds();
        let value_slot_width = full.width.max(dash.width).ceil();
        let line_height = full.height.max(dash.height).max(design::line_caption());
        let full = shape_caption("full", font);
        let full_width = full.min_bounds().width.ceil();
        Self {
            font_version,
            typography,
            font,
            labels,
            label_widths,
            value_slot_width,
            full,
            full_width,
            line_height,
        }
    }
}

impl TextCache {
    fn ensure_metrics(&mut self) -> &CaptionMetrics {
        let font_version = font_system_version();
        let typography = design::typography_epoch();
        let font = cosmic::font::default();
        let stale = self.metrics.as_ref().is_none_or(|cached| {
            cached.font_version != font_version
                || cached.typography != typography
                || cached.font != font
        });
        if stale {
            self.metrics = Some(CaptionMetrics::measure(font_version, typography, font));
            #[cfg(test)]
            {
                self.metrics_builds += 1;
            }
            self.drawn_generation = None;
        }
        self.metrics.as_ref().expect("caption metrics initialized")
    }

    fn sync_values(&mut self, load: &SharedDeviceLoad) {
        let generation = load.generation();
        if self.drawn_generation == Some(generation) && self.values[0].is_some() {
            return;
        }
        let font = self
            .metrics
            .as_ref()
            .map_or_else(cosmic::font::default, |metrics| metrics.font);
        let current = load.get();
        for (slot, gauge) in gauges(&current).into_iter().enumerate() {
            let value = gauge
                .percent
                .map_or_else(|| "—".to_owned(), |percent| format!("{percent}%"));
            self.values[slot] = Some(shape_caption(&value, font));
            if slot == DISK {
                self.disk_full = gauge
                    .percent
                    .is_some_and(|percent| percent >= CRITICAL_PERCENT);
            }
            self.known[slot] = gauge.percent.is_some();
            self.fractions[slot] = gauge
                .percent
                .map_or(0.0, |percent| f32::from(percent) / 100.0);
        }
        self.drawn_generation = Some(generation);
    }
}

/// Custom status-bar widget that draws CPU, RAM, and Disk radial gauges and
/// percentages directly from [`SharedDeviceLoad`].
///
/// Each value occupies a fixed slot wide enough for `"100%"` (and `"—"`), so
/// live readings leave the widget's bounds and the controls beside it alone,
/// and update cleanly on a draw-only frame. Only a figure that becomes high,
/// or stops being so, asks for a layout.
struct DeviceLoadStatus {
    load: SharedDeviceLoad,
    device: String,
    figures: Figures,
}

impl DeviceLoadStatus {
    fn high(&self, was: [bool; 3]) -> [bool; 3] {
        let gauges = gauges(&self.load.get());
        std::array::from_fn(|slot| gauges[slot].is_high(was[slot]))
    }

    fn shows(&self, slot: usize, high: [bool; 3]) -> bool {
        self.figures != Figures::High || high[slot]
    }

    fn says_full(&self, slot: usize, high: [bool; 3]) -> bool {
        self.figures != Figures::Plain && FILLS[slot] && high[slot]
    }

    /// How wide figure `slot` is drawn.
    fn slot_width(&self, slot: usize, high: [bool; 3], metrics: &CaptionMetrics) -> f32 {
        let full = if self.says_full(slot, high) {
            ITEM_GAP + metrics.full_width
        } else {
            0.0
        };
        design::RADIAL_GAUGE_SIZE
            + ITEM_GAP
            + metrics.label_widths[slot]
            + ITEM_GAP
            + metrics.value_slot_width
            + full
    }
}

impl<Message> iced::advanced::Widget<Message, cosmic::Theme, cosmic::Renderer>
    for DeviceLoadStatus
{
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<DeviceLoadWidgetState>()
    }

    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::new(DeviceLoadWidgetState::default())
    }

    fn size(&self) -> iced::Size<Length> {
        iced::Size::new(Length::Shrink, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        _renderer: &cosmic::Renderer,
        limits: &iced::advanced::layout::Limits,
    ) -> iced::advanced::layout::Node {
        let state = tree.state.downcast_mut::<DeviceLoadWidgetState>();
        let high = self.high(state.high);
        state.high = high;
        let text = state.text.get_mut();
        // Reuse caption metrics while the font system version and default font
        // are unchanged so unrelated window layouts do zero text shaping.
        let metrics = text.ensure_metrics();
        let shown = (0..3).filter(|slot| self.shows(*slot, high));
        let (count, gauges_width) = shown.fold((0_u8, 0.0), |(count, width), slot| {
            (count + 1, width + self.slot_width(slot, high, metrics))
        });
        if count == 0 {
            return iced::advanced::layout::Node::new(iced::Size::ZERO);
        }
        let width = 2.0 * space::S + gauges_width + f32::from(count - 1) * GROUP_GAP;
        let height = design::RADIAL_GAUGE_SIZE.max(metrics.line_height);
        iced::advanced::layout::atomic(limits, width.ceil(), height.ceil())
    }

    fn update(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        event: &iced::Event,
        _layout: iced::advanced::Layout<'_>,
        _cursor: iced::mouse::Cursor,
        _renderer: &cosmic::Renderer,
        _clipboard: &mut dyn iced::advanced::Clipboard,
        shell: &mut iced::advanced::Shell<'_, Message>,
        _viewport: &iced::Rectangle,
    ) {
        // A live reading asks only for a redraw, so the widget itself notices
        // when one changes how much room it needs.
        if matches!(
            event,
            iced::Event::Window(iced::window::Event::RedrawRequested(_))
        ) {
            let laid_out = tree.state.downcast_ref::<DeviceLoadWidgetState>().high;
            if self.high(laid_out) != laid_out {
                shell.invalidate_layout();
            }
        }
    }

    fn draw(
        &self,
        tree: &iced::advanced::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &iced::advanced::renderer::Style,
        layout: iced::advanced::Layout<'_>,
        _cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        use iced::advanced::text::{Paragraph as _, Renderer as _};

        let bounds = layout.bounds();
        let Some(clip) = bounds.intersection(viewport) else {
            return;
        };
        let state = tree.state.downcast_ref::<DeviceLoadWidgetState>();
        let mut text = state.text.borrow_mut();
        text.ensure_metrics();
        let high = state.high;
        text.sync_values(&self.load);
        let metrics = text.metrics.as_ref().expect("caption metrics initialized");

        let muted = design::muted_text(theme).color.unwrap_or(style.text_color);
        let ring_y = bounds.y + (bounds.height - design::RADIAL_GAUGE_SIZE) / 2.0;
        let text_y = bounds.y + (bounds.height - metrics.line_height) / 2.0;

        let mut left = bounds.x + space::S;
        for slot in (0..3).filter(|slot| self.shows(*slot, high)) {
            let mut x = left;
            left += self.slot_width(slot, high, metrics) + GROUP_GAP;
            // A ring is grey, so that a full disk's stands out.
            let tone = if slot == DISK && text.disk_full {
                design::warning_color
            } else {
                design::muted_color
            };
            let ring_bounds = iced::Rectangle::new(
                iced::Point::new(x, ring_y),
                iced::Size::new(design::RADIAL_GAUGE_SIZE, design::RADIAL_GAUGE_SIZE),
            );
            state.rings[slot].draw(
                renderer,
                theme,
                ring_bounds,
                &clip,
                text.fractions[slot],
                Some(design::Tone::Themed(tone)),
            );
            x += design::RADIAL_GAUGE_SIZE + ITEM_GAP;

            renderer.fill_paragraph(
                &metrics.labels[slot],
                iced::Point::new(x, text_y),
                muted,
                clip,
            );
            x += metrics.label_widths[slot] + ITEM_GAP;

            let Some(value) = &text.values[slot] else {
                continue;
            };
            let ink = if text.known[slot] {
                style.text_color
            } else {
                muted
            };
            renderer.fill_paragraph(value, iced::Point::new(x, text_y), ink, clip);
            if self.says_full(slot, high) {
                x += value.min_bounds().width + ITEM_GAP;
                renderer.fill_paragraph(&metrics.full, iced::Point::new(x, text_y), ink, clip);
            }
        }
    }

    fn a11y_nodes(
        &self,
        layout: iced::advanced::Layout<'_>,
        tree: &iced::advanced::widget::Tree,
        _cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        use iced_accessibility::accesskit::{Node, Rect, Role};

        let bounds = layout.bounds() - layout.virtual_offset();
        if bounds.width <= 0.0 {
            // Nothing is high, so nothing is shown.
            return iced_accessibility::A11yTree::default();
        }
        let mut node = Node::new(Role::Image);
        node.set_label(detail(&self.load.get(), &self.device).plain());
        node.set_bounds(Rect::new(
            f64::from(bounds.x),
            f64::from(bounds.y),
            f64::from(bounds.x + bounds.width),
            f64::from(bounds.y + bounds.height),
        ));
        iced_accessibility::A11yTree::leaf(
            node,
            tree.state
                .downcast_ref::<DeviceLoadWidgetState>()
                .a11y_id
                .clone(),
        )
    }
}

fn watch_update_to_task(update: WatchUpdate) -> Task<Message> {
    match update {
        WatchUpdate::Rebuild => cosmic::task::message(Message::DeviceLoadTransition),
        WatchUpdate::Redraw => iced::runtime::task::effect(iced::runtime::Action::Window(
            iced::runtime::window::Action::RedrawAll,
        )),
    }
}

/// Builds the abortable watch task and its drop-closing [`LoadWatch`] handle.
fn watch_load_task(
    endpoint: DeviceEndpoint,
    shared: SharedDeviceLoad,
) -> (Task<Message>, LoadWatch) {
    let link = Arc::new(Mutex::new(Link::default()));
    let stream = watch_load_stream(endpoint, shared, link.clone());
    let (task, handle) = iced::Task::run(stream, |update| update)
        .then(watch_update_to_task)
        .abortable();
    (
        task,
        LoadWatch {
            _task: handle.abort_on_drop(),
            link,
        },
    )
}

/// The device's readings, from a thread that holds the watcher's connection and
/// reconnects after the daemon or the device goes away.
fn watch_load_stream(
    endpoint: DeviceEndpoint,
    shared: SharedDeviceLoad,
    link: Arc<Mutex<Link>>,
) -> impl cosmic::iced::futures::Stream<Item = WatchUpdate> + use<> {
    watch_load_stream_with(
        endpoint_label(endpoint),
        shared,
        link,
        move |sender, held, sent| watch(endpoint, sender, held, sent),
        crate::daemon_health::current,
        |held| crate::daemon_health::wait_to_retry(|| lock(held).closed),
    )
}

fn watch_load_stream_with<W, H, R>(
    device: &'static str,
    shared: SharedDeviceLoad,
    link: Arc<Mutex<Link>>,
    mut watch_once: W,
    mut daemon_health: H,
    mut wait_to_retry: R,
) -> impl cosmic::iced::futures::Stream<Item = WatchUpdate> + use<W, H, R>
where
    W: FnMut(&async_channel::Sender<DeviceLoad>, &Mutex<Link>, &mut Sent) -> Result<(), String>
        + Send
        + 'static,
    H: FnMut() -> crate::daemon_health::State + Send + 'static,
    R: FnMut(&Mutex<Link>) + Send + 'static,
{
    cosmic::iced::stream::channel(2, async move |mut output| {
        let (sender, receiver) = async_channel::bounded(1);
        let held = link.clone();
        let spawned = std::thread::Builder::new()
            .name("cagents-device-load".into())
            .spawn(move || {
                let mut unavailable = false;
                while !lock(&held).closed {
                    let mut sent = Sent::Nothing;
                    let watched = watch_once(&sender, &held, &mut sent);
                    unavailable &= sent == Sent::Nothing;
                    // A connection given up on must not stay open through the
                    // retry delay, where the daemon would keep sampling for it.
                    {
                        let mut link = lock(&held);
                        if let Some(hangup) = link.hangup.take() {
                            hangup.hang_up();
                        }
                        if link.closed {
                            break;
                        }
                    }
                    if let Err(error) = &watched {
                        tracing::debug!(%error, "the device's load is not reporting");
                    }
                    // A watch that was reporting keeps its last reading through
                    // one quick retry while the daemon is healthy, so a daemon
                    // restart or update doesn't blank the bar. Once daemon
                    // health is already unavailable (where retries back off for
                    // 30s), report unavailable immediately instead of holding
                    // stale figures, unless one daemon is replacing another; a
                    // failure already shown isn't sent again, which would
                    // redraw the window for nothing.
                    if watched.is_err() && !unavailable {
                        let health = daemon_health();
                        let returning = matches!(health, crate::daemon_health::State::Away { .. });
                        if sent != Sent::Reading || health.unavailable() && !returning {
                            unavailable = true;
                            if sender
                                .send_blocking(DeviceLoad::Unavailable(unavailable_reason(
                                    device, &health,
                                )))
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    wait_to_retry(&held);
                }
            });
        if let Err(error) = spawned {
            let unavailable =
                DeviceLoad::Unavailable(format!("The device's load could not be watched: {error}"));
            let transition = {
                let guard = lock(&link);
                !guard.closed && matches!(shared.apply(unavailable), LoadChange::Transition)
            };
            if transition {
                let _ = output.send(WatchUpdate::Rebuild).await;
            }
            return;
        }
        let _closed = CloseOnDrop(link.clone());
        while let Ok(load) = receiver.recv().await {
            // Check `link.closed` and publish into `shared` under `link`'s lock
            // so a dropped `LoadWatch` can never race with a newer watch to
            // overwrite `shared` with a stale sample.
            let update = {
                let guard = lock(&link);
                if guard.closed {
                    break;
                }
                match shared.apply(carried(&shared.get(), load)) {
                    LoadChange::Unchanged => continue,
                    LoadChange::LiveUpdated => WatchUpdate::Redraw,
                    LoadChange::Transition => WatchUpdate::Rebuild,
                }
            };
            if output.send(update).await.is_err() {
                break;
            }
        }
    })
}

/// What the watch task and its thread share. Closing and publishing the
/// connection's hangup happen under one lock, so dropping the watch while the
/// thread connects can never leave it blocked on a connection nobody will end.
#[derive(Default)]
struct Link {
    closed: bool,
    hangup: Option<crate::control::Hangup>,
}

fn lock(link: &Mutex<Link>) -> std::sync::MutexGuard<'_, Link> {
    link.lock().unwrap_or_else(|p| p.into_inner())
}

fn close_link(link: &Mutex<Link>) {
    let mut link = lock(link);
    link.closed = true;
    if let Some(hangup) = link.hangup.take() {
        hangup.hang_up();
    }
}

/// What one connection has shown the window.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sent {
    Nothing,
    Waiting,
    Reading,
}

/// Watches until the connection ends, recording in `sent` what the window
/// was shown.
fn watch(
    endpoint: DeviceEndpoint,
    sender: &async_channel::Sender<DeviceLoad>,
    link: &Mutex<Link>,
    sent: &mut Sent,
) -> Result<(), String> {
    // Never start a daemon merely to watch it; the window starts one when it
    // needs one, and this reconnects then.
    let socket = endpoint
        .existing_socket_path()
        .map_err(|error| error.to_string())?;
    watch_socket(&socket, sender, link, sent)
}

fn watch_socket(
    socket: &Path,
    sender: &async_channel::Sender<DeviceLoad>,
    link: &Mutex<Link>,
    sent: &mut Sent,
) -> Result<(), String> {
    if lock(link).closed {
        return Ok(());
    }
    let mut client = crate::control::ControlClient::connect_with_hangup(socket, |hangup| {
        let mut link = lock(link);
        if link.closed {
            return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
        }
        link.hangup = Some(hangup);
        Ok(())
    })
    .map_err(|error| error.to_string())?;
    if lock(link).closed {
        return Ok(());
    }
    let (mut revision, stats) = client
        .watch_device_stats()
        .map_err(|error| error.to_string())?;
    let closed = |_| "the window closed".to_owned();
    sender
        .send_blocking(stats.map_or(DeviceLoad::Waiting, DeviceLoad::Live))
        .map_err(closed)?;
    *sent = if stats.is_some() {
        Sent::Reading
    } else {
        Sent::Waiting
    };
    loop {
        let (next, stats) = client
            .next_device_stats(revision)
            .map_err(|error| error.to_string())?;
        revision = next;
        sender
            .send_blocking(DeviceLoad::Live(stats))
            .map_err(closed)?;
        *sent = Sent::Reading;
    }
}

/// Ends the watch when the stream goes: the window closed or hid its status
/// bar.
struct CloseOnDrop(Arc<Mutex<Link>>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        close_link(&self.0);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::device_stats::{Cpu, Disk, Memory};
    use crate::model::WorktreeId;

    pub(in crate::app) fn reading(cpu: u8, memory: u64, disk: u64) -> DeviceLoad {
        DeviceLoad::Live(DeviceStats {
            cpu: Some(Cpu {
                percent: cpu,
                cores: 16,
                load_centi: 190,
            }),
            memory: Some(Memory {
                used: memory,
                total: 100,
                swap_used: 0,
                swap_total: 0,
            }),
            disk: Some(Disk {
                used: disk,
                total: 100,
            }),
        })
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stats_watch_uses_the_endpoint_it_was_given() {
        use cagents::{
            device::test_support::ExistingOnlyDevice,
            model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
            terminal_ipc::{
                ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
                ServerResponse, read_frame, write_frame,
            },
        };
        use std::{
            fs,
            os::{fd::AsRawFd, unix::net::UnixListener},
            path::PathBuf,
            process::Command,
            thread,
            time::Duration,
        };

        const MARKER: &str = "CAGENTS_TEST_DEVICE_STATS_ENDPOINT";
        const TEST: &str = "app::device_load_ui::tests::stats_watch_uses_the_endpoint_it_was_given";
        const WAIT: Duration = Duration::from_secs(5);
        let Some(root) = std::env::var_os(MARKER).map(PathBuf::from) else {
            let root = cagents::test_fixture::tempdir().unwrap();
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env_clear()
                .env(MARKER, root.path())
                .env("HOME", root.path())
                .env("XDG_RUNTIME_DIR", root.path())
                .output()
                .unwrap();
            assert!(
                child.status.success()
                    && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
                "{}{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr),
            );
            return;
        };
        let local = registry().primary();
        let (_device, remote_listener) = ExistingOnlyDevice::select(&root).unwrap();
        drop(remote_listener);
        assert!(registry().primary().is_remote());

        let socket = local.existing_socket_path().unwrap();
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        let reading = reading(35, 40, 25);
        let DeviceLoad::Live(stats) = reading else {
            unreachable!()
        };
        let server = thread::spawn(move || {
            let mut poll = libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll borrows the live listener for one bounded call.
            assert_eq!(
                unsafe { libc::poll(&mut poll, 1, WAIT.as_millis() as _) },
                1
            );
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(WAIT)).unwrap();
            let proof = HostSessionProof {
                host_session_id: HostSessionId::new("stats-client"),
                boot_id: BootId::new("stats-boot"),
                host_incarnation: HostIncarnation::new("stats-daemon"),
            };
            for (request, response) in [
                (
                    ClientRequest::Connect {
                        expected_host: None,
                        resume: Vec::new(),
                    },
                    ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                ),
                (
                    ClientRequest::WatchDeviceStats,
                    ServerResponse::DeviceStats {
                        revision: 1,
                        stats: Some(stats),
                    },
                ),
            ] {
                let frame: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                assert_eq!(frame.request, request);
                write_frame(
                    &mut peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(frame.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response { response },
                    },
                )
                .unwrap();
            }
        });
        let (samples, readings) = async_channel::bounded(1);
        let mut sent = Sent::Nothing;
        let _ = watch(local, &samples, &Mutex::default(), &mut sent);
        server.join().unwrap();
        assert_eq!(readings.try_recv().unwrap(), reading);
    }

    #[test]
    fn only_a_full_disk_is_colored() {
        let full = |cpu, memory, disk| {
            let mut text = TextCache::default();
            text.sync_values(&SharedDeviceLoad::new(reading(cpu, memory, disk)));
            text.disk_full
        };
        assert!(!full(100, 100, u64::from(CRITICAL_PERCENT) - 1));
        assert!(full(10, 10, u64::from(CRITICAL_PERCENT)));
    }

    #[test]
    fn a_device_reading_updates_the_bar_without_projecting_the_workspace() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let before = crate::app::terminal_output_tests::projections();
        let load = reading(35, 40, 25);
        drop(app.update(Message::DeviceLoad(load.clone())));
        assert_eq!(app.device_ui.load, load);
        assert_eq!(crate::app::terminal_output_tests::projections(), before);
    }

    #[test]
    fn a_full_disk_is_said_once_until_it_has_room() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.delete_finished_worktrees = false;
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let worktree = |path: PathBuf| {
            SidebarWorktree::new(
                WorktreeId::new(),
                path,
                None,
                false,
                false,
                None,
                None,
                None,
            )
        };
        let root = home.join("repo");
        *app.sidebar_model.projects = vec![SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "repo".into(),
            root.join(".git"),
            vec![worktree(root.clone()), worktree("/elsewhere/repo-a".into())],
            Vec::new(),
        )];
        let read = |app: &mut Cagents, disk| {
            drop(app.update(Message::DeviceLoad(reading(35, 40, disk))));
            app.notice_stands(NoticeKey::DiskNearlyFull)
        };
        assert!(!read(&mut app, 89));
        assert!(read(&mut app, 90));
        let entry = app.notices.recent().next().unwrap().clone();
        // Deleting worktrees on another disk makes no room on this one.
        assert!(app.entry_actions(&entry).is_empty());
        app.sidebar_model.projects[0]
            .worktrees
            .push(worktree(root.join(".worktrees/a")));
        assert_eq!(
            app.entry_actions(&entry).len(),
            usize::from(cfg!(target_os = "linux"))
        );
        app.settings.delete_finished_worktrees = true;
        assert!(app.entry_actions(&entry).is_empty());

        // Dismissed, it stays away while the disk is about as full.
        drop(app.update(Message::DismissNotice(entry.id)));
        for disk in [93, 89, 86, 91] {
            assert!(!read(&mut app, disk), "{disk}% full");
        }
        // Full again after there was room, it is news, and room withdraws it.
        assert!(!read(&mut app, 85));
        assert!(read(&mut app, 90));
        assert!(!read(&mut app, 60));
    }

    #[test]
    fn a_disk_filling_up_reaches_the_application() {
        let shared = SharedDeviceLoad::new(reading(10, 20, 80));
        assert_eq!(shared.apply(reading(11, 20, 88)), LoadChange::Transition);
        assert_eq!(shared.apply(reading(12, 20, 89)), LoadChange::LiveUpdated);
        assert_eq!(shared.apply(reading(12, 20, 90)), LoadChange::Transition);
        assert_eq!(shared.apply(reading(12, 20, 60)), LoadChange::Transition);
        assert_eq!(shared.apply(reading(13, 20, 61)), LoadChange::LiveUpdated);
    }

    #[test]
    fn an_unknown_device_shows_no_figures() {
        for load in [DeviceLoad::Waiting, DeviceLoad::Unavailable("x".into())] {
            assert!(gauges(&load).iter().all(|gauge| gauge.percent.is_none()));
        }
        assert_eq!(
            detail(
                &DeviceLoad::Unavailable("fw16 isn't reporting".into()),
                "fw16"
            )
            .plain(),
            "fw16 isn't reporting"
        );
    }

    #[test]
    fn the_detail_names_every_figure() {
        let DeviceLoad::Live(mut stats) = reading(12, 58, 47) else {
            unreachable!()
        };
        stats.memory = Some(Memory {
            used: 9_300_000_000,
            total: 16_000_000_000,
            swap_used: 400_000_000,
            swap_total: 8_000_000_000,
        });
        stats.disk = Some(Disk {
            used: 238_000_000_000,
            total: 1_982_200_000_000,
        });
        assert_eq!(
            detail(&DeviceLoad::Live(stats), "This computer").plain(),
            "This computer\nCPU: 12%, 16 cores · load average 1.9\n\
             Memory: 9.3 GB of 16.0 GB, swap 0.4 GB\nHome disk: 238 GB of 1.98 TB"
        );
        assert_eq!(
            detail(&DeviceLoad::Waiting, "This computer").plain(),
            "Reading this computer's load…"
        );
    }

    #[test]
    fn live_to_live_updates_do_not_rebuild_while_availability_transitions_do() {
        let shared = SharedDeviceLoad::default();
        assert_eq!(shared.generation(), 0);

        let first = reading(12, 40, 25);
        assert_eq!(shared.apply(first.clone()), LoadChange::Transition);
        assert_eq!(shared.generation(), 1);

        // Identical sample produces no wakeup.
        assert_eq!(shared.apply(first), LoadChange::Unchanged);
        assert_eq!(shared.generation(), 1);

        // Steady-state Live -> Live is draw-only (no view rebuild).
        let second = reading(85, 92, 25);
        assert_eq!(shared.apply(second.clone()), LoadChange::LiveUpdated);
        assert_eq!(shared.generation(), 2);
        assert_eq!(shared.get(), second);

        // Live -> Unavailable triggers a view rebuild.
        let lost = DeviceLoad::Unavailable("fw16 isn't reporting".into());
        assert_eq!(shared.apply(lost), LoadChange::Transition);
        assert_eq!(shared.generation(), 3);

        // Unavailable -> Live triggers a view rebuild.
        let recovered = reading(18, 41, 25);
        assert_eq!(shared.apply(recovered), LoadChange::Transition);
        assert_eq!(shared.generation(), 4);
    }

    #[test]
    fn queued_transition_message_never_clobbers_newer_live_reading() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let before = crate::app::terminal_output_tests::projections();

        // Waiting -> Live(s1) updates shared cell and queues DeviceLoadTransition.
        let s1 = reading(12, 40, 25);
        assert_eq!(app.device_ui.load.apply(s1), LoadChange::Transition);
        // Before UI drains DeviceLoadTransition, Live(s2) arrives on the watcher.
        let s2 = reading(77, 81, 25);
        assert_eq!(
            app.device_ui.load.apply(s2.clone()),
            LoadChange::LiveUpdated
        );

        // Draining the earlier transition message rebuilds without overwriting s2.
        drop(app.update(Message::DeviceLoadTransition));
        assert_eq!(app.device_ui.load.get(), s2);
        assert_eq!(crate::app::terminal_output_tests::projections(), before);
    }

    #[test]
    fn device_load_widget_updates_a11y_values_and_open_tooltip_without_relayout() {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, mouse, widget::Tree};
        use cosmic::iced::{Event, Point, Rectangle, Size, Vector, window};
        use std::time::{Duration, Instant};

        let shared = SharedDeviceLoad::new(reading(9, 40, 25));
        let gen_load = shared.clone();
        let tip_load = shared.clone();
        let mut element: Element<'_, Message> = crate::interaction::tooltip_above_live(
            Element::new(DeviceLoadStatus {
                load: shared.clone(),
                device: "This computer".to_owned(),
                figures: Figures::All,
            }),
            move || gen_load.generation(),
            move || detail(&tip_load.get(), "This computer").into(),
        );
        let mut tree = Tree::new(element.as_widget());
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(600.0, 200.0));
        let limits = layout::Limits::new(Size::ZERO, viewport.size());
        let initial_node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);

        // Read initial a11y label and stable identity.
        let first_a11y = element.as_widget().a11y_nodes(
            Layout::new(&initial_node),
            &tree,
            mouse::Cursor::Unavailable,
        );
        let [first_root] = first_a11y.root().as_slice() else {
            panic!("expected single a11y leaf: {first_a11y:?}");
        };
        assert!(first_root.node().label().unwrap().contains("CPU: 9%"));
        let stable_id = first_root.id().clone();

        // Draw once with initial reading.
        let theme = cosmic::Theme::dark();
        let style = cosmic::iced::advanced::renderer::Style::default();
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &theme,
            &style,
            Layout::new(&initial_node),
            mouse::Cursor::Unavailable,
            &viewport,
        );

        // Hover to open the tooltip.
        let hover_point = Point::new(
            initial_node.size().width / 2.0,
            initial_node.size().height / 2.0,
        );
        let cursor = mouse::Cursor::Available(hover_point);
        let mut messages = Vec::new();
        let mut dispatch = |event: Event, element: &mut Element<'_, Message>, tree: &mut Tree| {
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                tree,
                &event,
                Layout::new(&initial_node),
                cursor,
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &viewport,
            );
        };
        let t0 = Instant::now();
        dispatch(
            Event::Window(window::Event::Focused),
            &mut element,
            &mut tree,
        );
        dispatch(
            Event::Mouse(mouse::Event::CursorMoved {
                position: hover_point,
            }),
            &mut element,
            &mut tree,
        );
        dispatch(
            Event::Window(window::Event::RedrawRequested(t0 + Duration::from_secs(2))),
            &mut element,
            &mut tree,
        );
        assert!(
            element
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&initial_node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .is_some(),
            "tooltip overlay should open on hover"
        );

        // Push a new live reading (with swap + critical CPU + warning RAM) WITHOUT
        // rebuilding `element` or calling `layout()` on the base widget.
        let updated = DeviceLoad::Live(DeviceStats {
            cpu: Some(Cpu {
                percent: 100,
                cores: 16,
                load_centi: 1240,
            }),
            memory: Some(Memory {
                used: 13_600_000_000,
                total: 16_000_000_000,
                swap_used: 1_200_000_000,
                swap_total: 8_000_000_000,
            }),
            disk: Some(Disk {
                used: 238_000_000_000,
                total: 1_982_200_000_000,
            }),
        });
        assert_eq!(shared.apply(updated.clone()), LoadChange::LiveUpdated);

        // Redraw using the SAME layout node (no relayout, no rebuild).
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &theme,
            &style,
            Layout::new(&initial_node),
            cursor,
            &viewport,
        );

        // Verify internal widget state refreshed its levels & ring specs on draw.
        let inner_state = tree.children[0]
            .state
            .downcast_ref::<DeviceLoadWidgetState>();
        let text = inner_state.text.borrow();
        assert_eq!(text.drawn_generation, Some(shared.generation()));
        assert!(!text.disk_full);
        assert!((text.fractions[0] - 1.0).abs() < f32::EPSILON);
        drop(text);

        // Verify a11y label updated live with the exact same stable identity.
        let updated_a11y = element.as_widget().a11y_nodes(
            Layout::new(&initial_node),
            &tree,
            mouse::Cursor::Unavailable,
        );
        let [updated_root] = updated_a11y.root().as_slice() else {
            panic!("expected single a11y leaf: {updated_a11y:?}");
        };
        assert_eq!(updated_root.id(), &stable_id);
        let label = updated_root.node().label().expect("updated label");
        assert!(
            label.contains("CPU: 100%, 16 cores · load average 12.4"),
            "{label}"
        );
        assert!(
            label.contains("Memory: 13.6 GB of 16.0 GB, swap 1.2 GB"),
            "{label}"
        );
        assert!(label.contains("Home disk: 238 GB of 1.98 TB"), "{label}");

        // Verify the open tooltip overlay still lays out and draws cleanly with
        // the updated reading (and no messages/rebuilds were emitted).
        {
            let overlay = element
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&initial_node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .expect("open tooltip stays open after live update");
            let mut nested = cosmic::iced::advanced::overlay::Nested::new(overlay);
            let overlay_node = nested.layout(&renderer, viewport.size());
            assert!(overlay_node.size().width > 0.0 && overlay_node.size().height > 0.0);
            nested.draw(
                &mut renderer,
                &theme,
                &style,
                Layout::new(&overlay_node),
                cursor,
            );
        }
        assert!(messages.is_empty());

        // The memory became high, which takes room to say, so the next
        // redraw asks for one layout; the readings after it ask for none.
        let relayout = |element: &mut Element<'_, Message>, tree: &mut Tree| {
            let mut messages: Vec<Message> = Vec::new();
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                tree,
                &Event::Window(window::Event::RedrawRequested(t0 + Duration::from_secs(3))),
                Layout::new(&initial_node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &viewport,
            );
            shell.is_layout_invalid()
        };
        assert!(relayout(&mut element, &mut tree));
        let high_node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert!(high_node.size().width > initial_node.size().width);
        shared.set(reading(97, 91, 25));
        assert!(!relayout(&mut element, &mut tree));

        // Back in quiet figures, and with none at all, the widget is as wide
        // as it was, whatever they read. The caption metrics are measured
        // once.
        for load in [reading(100, 40, 25), reading(9, 9, 9), DeviceLoad::Waiting] {
            shared.set(load);
            let node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            assert_eq!(node.size(), initial_node.size());
        }
        assert_eq!(
            tree.children[0]
                .state
                .downcast_ref::<DeviceLoadWidgetState>()
                .text
                .borrow()
                .metrics_builds,
            1
        );
    }

    #[test]
    fn the_captions_are_measured_again_after_a_typography_change() {
        let mut text = TextCache::default();
        text.ensure_metrics();
        text.ensure_metrics();
        assert_eq!(text.metrics_builds, 1);

        // As measured before the last change, which may have been of the size
        // alone.
        let metrics = text.metrics.as_mut().unwrap();
        metrics.typography = metrics.typography.wrapping_sub(1);
        text.drawn_generation = Some(3);
        text.ensure_metrics();
        assert_eq!(text.metrics_builds, 2);
        assert_eq!(text.drawn_generation, None, "the figures are shaped again");
    }

    #[test]
    fn a_figure_is_high_from_eighty_until_it_is_under_seventy_five() {
        let high = |percent, was| {
            Gauge {
                percent: Some(percent),
            }
            .is_high(was)
        };
        assert!(!high(79, false));
        assert!(high(80, false));
        assert!(high(75, true));
        assert!(!high(74, true));
        assert!(!Gauge { percent: None }.is_high(true));
    }

    #[test]
    fn a_narrow_bar_shows_only_the_figures_that_are_high() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};

        let shared = SharedDeviceLoad::new(reading(9, 40, 25));
        let mut element: Element<'_, Message> = Element::new(DeviceLoadStatus {
            load: shared.clone(),
            device: "This computer".to_owned(),
            figures: Figures::High,
        });
        let mut tree = Tree::new(element.as_widget());
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, 200.0));
        let mut measure = || {
            let node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            (node.size().width, nodes.root().len())
        };
        assert_eq!(measure(), (0.0, 0));
        shared.set(reading(9, 40, 92));
        let (disk, named) = measure();
        assert!(disk > 0.0);
        assert_eq!(named, 1);
        shared.set(reading(95, 40, 92));
        assert!(measure().0 > disk);
        shared.set(DeviceLoad::Waiting);
        assert_eq!(measure(), (0.0, 0));
    }

    #[test]
    fn hiding_status_bar_stops_watch_and_emits_no_redraws() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.show_status_bar = false;
        drop(app.sync_device_load_watch());
        assert!(app.device_ui.load_watch.is_none());

        app.settings.show_status_bar = true;
        drop(app.sync_device_load_watch());
        let link = app
            .device_ui
            .load_watch
            .as_ref()
            .expect("watch started when status bar visible")
            .link
            .clone();
        assert!(!lock(&link).closed);

        // Hiding the status bar drops LoadWatch and immediately marks the link closed.
        app.settings.show_status_bar = false;
        drop(app.sync_device_load_watch());
        assert!(app.device_ui.load_watch.is_none());
        assert!(lock(&link).closed);
    }

    #[test]
    fn a_hidden_window_stops_its_watch_until_it_can_be_seen() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.show_status_bar = true;
        app.refresh_ui.focused = false;
        let link = |app: &Cagents| {
            app.device_ui
                .load_watch
                .as_ref()
                .map(|watch| watch.link.clone())
        };
        // Nothing says whether the window is hidden, so it watches.
        drop(app.sync_device_load_watch());
        let first = link(&app).expect("a watch");

        // In view without focus, the same watch goes on.
        drop(app.main_window_occlusion_changed(false));
        assert!(Arc::ptr_eq(&first, &link(&app).expect("a watch")));

        drop(app.main_window_occlusion_changed(true));
        assert!(link(&app).is_none());
        assert!(lock(&first).closed);
        // Turning the bar on doesn't start one that nobody sees.
        drop(app.sync_device_load_watch());
        assert!(link(&app).is_none());

        drop(app.main_window_occlusion_changed(false));
        let second = link(&app).expect("a new watch");
        assert!(!lock(&second).closed);
    }

    #[test]
    fn a_new_watch_keeps_the_last_figures_until_it_has_its_own() {
        let without_cpu = |memory, disk| match reading(0, memory, disk) {
            DeviceLoad::Live(stats) => DeviceLoad::Live(DeviceStats { cpu: None, ..stats }),
            other => other,
        };
        let shared = SharedDeviceLoad::new(reading(35, 40, 60));
        let arrive = |next| shared.apply(carried(&shared.get(), next));
        assert_eq!(arrive(DeviceLoad::Waiting), LoadChange::Unchanged);
        assert_eq!(arrive(without_cpu(41, 60)), LoadChange::LiveUpdated);
        assert_eq!(shared, reading(35, 41, 60));
        assert_eq!(arrive(reading(70, 41, 60)), LoadChange::LiveUpdated);
        // A disk that filled up meanwhile is still news.
        assert_eq!(arrive(without_cpu(41, 92)), LoadChange::Transition);
        // A device that stops answering still says so, and has nothing to keep.
        let gone = DeviceLoad::Unavailable("gone".into());
        assert_eq!(arrive(gone), LoadChange::Transition);
        assert_eq!(arrive(DeviceLoad::Waiting), LoadChange::Transition);
        assert_eq!(shared, DeviceLoad::Waiting);
    }

    #[test]
    fn watch_task_emits_rebuild_for_transitions_and_redraw_all_for_live_ticks() {
        use cosmic::iced::futures::{StreamExt, stream};

        let updates = vec![
            WatchUpdate::Rebuild,
            WatchUpdate::Redraw,
            WatchUpdate::Rebuild,
        ];
        let task: Task<Message> =
            iced::Task::run(stream::iter(updates), |update| update).then(watch_update_to_task);
        let actions: Vec<_> = cosmic::iced::futures::executor::block_on(
            iced::runtime::task::into_stream(task)
                .expect("task stream")
                .collect(),
        );
        assert_eq!(actions.len(), 3);
        assert!(matches!(
            actions[0],
            iced::runtime::Action::Output(cosmic::Action::App(Message::DeviceLoadTransition))
        ));
        assert!(matches!(
            actions[1],
            iced::runtime::Action::Window(iced::runtime::window::Action::RedrawAll)
        ));
        assert!(matches!(
            actions[2],
            iced::runtime::Action::Output(cosmic::Action::App(Message::DeviceLoadTransition))
        ));
    }

    /// A daemon that is replaced is back within a moment, and the figures it
    /// gave last stand until the next one reports.
    #[test]
    fn the_load_stands_while_the_daemon_is_replaced() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.show_status_bar = true;
        drop(app.sync_device_load_watch());
        drop(app.update(Message::DeviceLoad(reading(42, 61, 38))));
        let since = std::time::SystemTime::UNIX_EPOCH;

        drop(
            app.update(Message::DaemonHealth(crate::daemon_health::State::Away {
                since,
            })),
        );
        assert!(app.device_ui.load_watch.is_none(), "nobody answers it");
        assert_eq!(app.device_ui.load.get(), reading(42, 61, 38));

        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Responsive,
        )));
        assert!(app.device_ui.load_watch.is_some(), "the next one is asked");
        assert_eq!(app.device_ui.load.get(), reading(42, 61, 38));

        // One that stays away is said to report nothing.
        drop(
            app.update(Message::DaemonHealth(crate::daemon_health::State::Away {
                since,
            })),
        );
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Unreachable { since },
        )));
        assert!(matches!(
            app.device_ui.load.get(),
            DeviceLoad::Unavailable(_)
        ));
    }

    #[test]
    fn daemon_health_outage_clears_live_load_and_recovery_resumes_watching() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.show_status_bar = true;
        drop(app.sync_device_load_watch());
        let first_link = app
            .device_ui
            .load_watch
            .as_ref()
            .expect("watch started")
            .link
            .clone();
        assert!(!lock(&first_link).closed);

        drop(app.update(Message::DeviceLoad(reading(42, 61, 38))));
        assert_eq!(app.device_ui.load, reading(42, 61, 38));

        // Unreachable immediately clears stale live figures and hangs up the watch.
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Unreachable {
                since: std::time::SystemTime::UNIX_EPOCH,
            },
        )));
        assert!(app.device_ui.load_watch.is_none());
        assert!(lock(&first_link).closed);
        assert!(matches!(
            app.device_ui.load.get(),
            DeviceLoad::Unavailable(_)
        ));
        assert!(
            gauges(&app.device_ui.load.get())
                .iter()
                .all(|gauge| gauge.percent.is_none())
        );
        // Syncing while still unavailable does not restart a watch prematurely.
        drop(app.sync_device_load_watch());
        assert!(app.device_ui.load_watch.is_none());

        // Returning to Responsive resets to Waiting and resumes watching.
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Responsive,
        )));
        assert_eq!(app.device_ui.load.get(), DeviceLoad::Waiting);
        let second_link = app
            .device_ui
            .load_watch
            .as_ref()
            .expect("watch resumed after recovery")
            .link
            .clone();
        assert!(!Arc::ptr_eq(&first_link, &second_link));
        assert!(!lock(&second_link).closed);

        // Unresponsive, Incompatible, and Stopping also clear live readings.
        drop(app.update(Message::DeviceLoad(reading(55, 70, 40))));
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Unresponsive {
                since: std::time::SystemTime::UNIX_EPOCH,
                timeout: Duration::from_secs(5),
                disk: false,
            },
        )));
        assert!(app.device_ui.load_watch.is_none());
        assert!(lock(&second_link).closed);
        assert!(matches!(
            app.device_ui.load.get(),
            DeviceLoad::Unavailable(_)
        ));

        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Incompatible {
                since: std::time::SystemTime::UNIX_EPOCH,
                actual: crate::terminal_ipc::PROTOCOL_VERSION + 1,
            },
        )));
        assert!(app.device_ui.load_watch.is_none());
        assert_eq!(
            app.device_ui.load.get(),
            DeviceLoad::Unavailable("This computer isn't reporting its load.".into())
        );

        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Responsive,
        )));
        let third_link = app
            .device_ui
            .load_watch
            .as_ref()
            .expect("watch resumed after incompatible")
            .link
            .clone();
        drop(app.update(Message::DeviceLoad(reading(19, 30, 20))));
        // Redundant Responsive while already healthy keeps the live figures and watch.
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Responsive,
        )));
        assert_eq!(app.device_ui.load, reading(19, 30, 20));
        assert!(Arc::ptr_eq(
            &third_link,
            &app.device_ui.load_watch.as_ref().unwrap().link
        ));
        assert!(!lock(&third_link).closed);

        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Stopping {
                since: std::time::SystemTime::UNIX_EPOCH,
                blocked: false,
            },
        )));
        assert!(app.device_ui.load_watch.is_none());
        assert!(lock(&third_link).closed);
        assert!(matches!(
            app.device_ui.load.get(),
            DeviceLoad::Unavailable(_)
        ));
    }

    #[test]
    fn watch_stream_emits_unavailable_immediately_when_daemon_health_is_unavailable() {
        use cosmic::iced::futures::{StreamExt, executor::block_on};
        use std::sync::mpsc;

        let shared = SharedDeviceLoad::default();
        let link = Arc::new(Mutex::new(Link::default()));
        let (drop_tx, drop_rx) = mpsc::channel();
        let (entered_retry_tx, entered_retry_rx) = mpsc::channel();
        let (release_retry_tx, release_retry_rx) = mpsc::channel();
        let stream = watch_load_stream_with(
            "build-host",
            shared.clone(),
            link.clone(),
            move |sender, _held, sent| {
                sender
                    .send_blocking(reading(42, 61, 38))
                    .map_err(|_| "closed".to_owned())?;
                *sent = Sent::Reading;
                let _ = drop_rx.recv_timeout(Duration::from_secs(5));
                Err("connection reset".to_owned())
            },
            || crate::daemon_health::State::Unreachable {
                since: std::time::SystemTime::UNIX_EPOCH,
            },
            move |_held| {
                let _ = entered_retry_tx.send(());
                let _ = release_retry_rx.recv_timeout(Duration::from_secs(5));
            },
        );
        let mut stream = std::pin::pin!(stream);

        assert_eq!(block_on(stream.next()), Some(WatchUpdate::Rebuild));
        assert_eq!(shared.get(), reading(42, 61, 38));

        // Even after previously sending a reading, dropping while daemon health
        // is unavailable emits Unavailable before entering the 30s backoff wait.
        drop_tx.send(()).unwrap();
        assert_eq!(block_on(stream.next()), Some(WatchUpdate::Rebuild));
        assert_eq!(
            shared.get(),
            DeviceLoad::Unavailable("build-host isn't reporting its load. Retrying…".into())
        );
        entered_retry_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("watcher entered retry wait after reporting unavailable");

        close_link(&link);
        let _ = release_retry_tx.send(());
        assert_eq!(block_on(stream.next()), None);
    }

    #[test]
    fn watch_stream_keeps_reading_through_one_healthy_retry_then_reports_unavailable() {
        use cosmic::iced::futures::{StreamExt, executor::block_on};
        use std::sync::mpsc;

        let shared = SharedDeviceLoad::default();
        let link = Arc::new(Mutex::new(Link::default()));
        let (first_retry_tx, first_retry_rx) = mpsc::channel();
        let (allow_second_tx, allow_second_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let mut attempts = 0usize;
        let mut retries = 0usize;
        let stream = watch_load_stream_with(
            "build-host",
            shared.clone(),
            link.clone(),
            move |sender, _held, sent| {
                let attempt = attempts;
                attempts += 1;
                if attempt == 0 {
                    sender
                        .send_blocking(reading(42, 61, 38))
                        .map_err(|_| "closed".to_owned())?;
                    *sent = Sent::Reading;
                }
                Err("daemon restarting".to_owned())
            },
            || crate::daemon_health::State::Responsive,
            move |_held| {
                let retry = retries;
                retries += 1;
                if retry == 0 {
                    let _ = first_retry_tx.send(());
                    let _ = allow_second_rx.recv_timeout(Duration::from_secs(5));
                } else {
                    let _ = done_rx.recv_timeout(Duration::from_secs(5));
                }
            },
        );
        let mut stream = std::pin::pin!(stream);

        assert_eq!(block_on(stream.next()), Some(WatchUpdate::Rebuild));
        assert_eq!(shared.get(), reading(42, 61, 38));

        // While daemon health is Responsive, the first failure after a reading
        // enters retry without blanking the status bar.
        first_retry_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("watcher entered first retry");
        assert_eq!(shared.get(), reading(42, 61, 38));

        // If the retry fails without a new reading, it reports Unavailable.
        allow_second_tx.send(()).unwrap();
        assert_eq!(block_on(stream.next()), Some(WatchUpdate::Rebuild));
        assert_eq!(
            shared.get(),
            DeviceLoad::Unavailable("build-host isn't reporting its load. Retrying…".into())
        );

        close_link(&link);
        let _ = done_tx.send(());
        assert_eq!(block_on(stream.next()), None);
    }

    #[test]
    fn computer_woke_clears_stale_live_load_and_resets_watch() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.show_status_bar = true;
        drop(app.sync_device_load_watch());
        let first_link = app
            .device_ui
            .load_watch
            .as_ref()
            .expect("watch started")
            .link
            .clone();
        drop(app.update(Message::DeviceLoad(reading(42, 61, 38))));

        // Waking from sleep clears pre-sleep figures and replaces the watch so
        // a dead post-sleep socket hangs up and initial Waiting won't carry
        // stale numbers back onto the bar.
        drop(app.update(Message::ComputerWoke(Duration::from_secs(600))));
        assert_eq!(app.device_ui.load.get(), DeviceLoad::Waiting);
        assert_eq!(
            carried(&app.device_ui.load.get(), DeviceLoad::Waiting),
            DeviceLoad::Waiting
        );
        assert!(lock(&first_link).closed);
        let second_link = app
            .device_ui
            .load_watch
            .as_ref()
            .expect("fresh watch started on wake")
            .link
            .clone();
        assert!(!Arc::ptr_eq(&first_link, &second_link));
        assert!(!lock(&second_link).closed);

        // When occluded, waking still clears pre-sleep live readings without
        // starting a hidden watch.
        drop(app.update(Message::DeviceLoad(reading(77, 81, 30))));
        drop(app.main_window_occlusion_changed(true));
        assert!(app.device_ui.load_watch.is_none());
        drop(app.update(Message::ComputerWoke(Duration::from_secs(600))));
        assert_eq!(app.device_ui.load.get(), DeviceLoad::Waiting);
        assert!(app.device_ui.load_watch.is_none());

        // Waking during an outage keeps load unavailable and suspended until
        // the daemon returns.
        drop(app.main_window_occlusion_changed(false));
        drop(app.update(Message::DeviceLoad(reading(42, 61, 38))));
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Unreachable {
                since: std::time::SystemTime::UNIX_EPOCH,
            },
        )));
        drop(app.update(Message::ComputerWoke(Duration::from_secs(600))));
        assert!(app.device_ui.load_watch.is_none());
        assert!(matches!(
            app.device_ui.load.get(),
            DeviceLoad::Unavailable(_)
        ));
        drop(app.update(Message::DaemonHealth(
            crate::daemon_health::State::Responsive,
        )));
        assert!(app.device_ui.load_watch.is_some());
    }

    #[test]
    fn closing_link_unblocks_watch_during_stalled_handshake() {
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;
        use std::thread;

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("stalled.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let link = Arc::new(Mutex::new(Link::default()));
        let worker_link = link.clone();
        let (samples, _readings) = async_channel::bounded(1);
        let (done_tx, done_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut sent = Sent::Nothing;
            let result = watch_socket(&socket, &samples, &worker_link, &mut sent);
            let _ = done_tx.send(result);
        });

        // Hold the accepted connection open and silent so the handshake blocks.
        let _silent_peer = listener.accept().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while lock(&link).hangup.is_none() {
            assert!(
                Instant::now() < deadline,
                "expected hangup handle to be registered before handshake completes"
            );
            thread::sleep(Duration::from_millis(5));
        }

        let started = Instant::now();
        close_link(&link);
        let result = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("closing link must unblock stalled handshake promptly");
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
        worker.join().unwrap();
    }
}
