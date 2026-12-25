//! A device window brings its device's notices to this computer's desktop.
//!
//! Neither daemon talks to the other: this window asks the device's daemon
//! which notices belong here, and this computer's own daemon to show them. It
//! offers the desktop only once that daemon says the desktop answers, and
//! tells the device what is shown, so a notice nothing here could show appears
//! on the device's own desktop instead.

use super::*;
use crate::terminal_ipc::{
    capabilities::Capability,
    named::{
        CarriedNotice, MAX_CARRIED_NOTICES, PresentNotices, PresentNoticesReply, ShowDeviceNotices,
        ShowDeviceNoticesReply,
    },
};

/// How often to look for a daemon that went away while nothing happened, and
/// to try a desktop that refused again.
const HEARTBEAT: Duration = Duration::from_secs(30);

/// How soon to try a daemon that didn't answer again.
const RETRY: Duration = Duration::from_secs(5);

/// A desktop takes a full list of new notices from a device at once, and then
/// one more each time this passes. The rest stay on the device's own desktop,
/// so one that misbehaves can't bury this computer's notices.
const ALLOWANCE: Duration = Duration::from_secs(3);

/// The least time between two changes to this desktop, however often the
/// device's notices change.
const SPACING: Duration = Duration::from_millis(500);

/// How many times one round follows the device's list before it lets the
/// thread look at anything else.
const FOLLOWED: usize = 4;

/// Where the device's notices appear.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// On this computer, unless the device's own windows are in use.
    Here,
    /// Notifications are off on this computer.
    Off,
    /// The device's cagents predates showing them anywhere but there.
    DeviceOutdated,
    /// This computer's running daemon predates showing them.
    HereOutdated,
    /// This computer can't show any, for this reason.
    Unavailable(String),
}

/// What the person last chose here, and when they last came to the window or
/// left it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Wanted {
    preferences: Preferences,
    focused: bool,
    used: Instant,
}

/// The window's side of the thread that carries the notices.
pub(super) struct DeviceDesktop {
    wanted: Arc<Mutex<Wanted>>,
    wake: crossbeam_channel::Sender<()>,
    pub place: Option<Place>,
}

impl DeviceDesktop {
    pub(super) fn start(device: String, sender: async_channel::Sender<Action>) -> Self {
        let (this, wake) = Self::new();
        let wanted = this.wanted.clone();
        let window = instance::window_slot().to_owned();
        let _ = thread::Builder::new()
            .name("cagents-device-notices".into())
            .spawn(move || {
                let mut courier = Courier::new(
                    Kept::new(connect),
                    ThisDesktop {
                        daemon: Kept::new(connect_here),
                        device,
                        window,
                        last: None,
                    },
                );
                courier.run(&wake, &wanted, &sender);
            });
        this
    }

    fn new() -> (Self, crossbeam_channel::Receiver<()>) {
        let (wake, receiver) = crossbeam_channel::bounded(1);
        (
            Self {
                wanted: Arc::new(Mutex::new(Wanted {
                    preferences: Preferences::default(),
                    focused: false,
                    used: Instant::now(),
                })),
                wake,
                place: None,
            },
            receiver,
        )
    }

    #[cfg(test)]
    pub(super) fn idle_for_test() -> Self {
        Self::new().0
    }

    /// The device's notices may have changed.
    pub(super) fn look(&self) {
        let _ = self.wake.try_send(());
    }

    pub(super) fn preferences(&self, preferences: Preferences) {
        self.want(|wanted| wanted.preferences = preferences);
    }

    pub(super) fn focused(&self, focused: bool) {
        self.want(|wanted| {
            if std::mem::replace(&mut wanted.focused, focused) != focused {
                wanted.used = Instant::now();
            }
        });
    }

    /// Someone pressed something in the window, which had the keyboard already.
    pub(super) fn used(&self) {
        self.want(|wanted| wanted.used = Instant::now());
    }

    fn want(&self, change: impl FnOnce(&mut Wanted)) {
        let mut wanted = self.wanted.lock().unwrap_or_else(|p| p.into_inner());
        let before = *wanted;
        change(&mut wanted);
        if *wanted != before {
            drop(wanted);
            self.look();
        }
    }

    #[cfg(test)]
    pub(super) fn preferences_for_test(&self) -> Preferences {
        self.wanted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .preferences
    }
}

/// What Settings says about where `device`'s notices appear.
pub(super) fn explanation(device: &str, place: Option<&Place>) -> String {
    match place {
        None | Some(Place::Here) => format!(
            "{device}'s notifications appear on this computer and start with its name. If someone is using cagents on {device} itself, they appear there. These settings are this computer's; previews from {device} also need Show what was said turned on there."
        ),
        Some(Place::Off) => format!(
            "Notifications are off on this computer. {device} shows its own by its own settings."
        ),
        Some(Place::DeviceOutdated) => format!(
            "{device} runs an older cagents that shows its notifications only on its own desktop. Run `cagents device update {device}`."
        ),
        Some(Place::HereOutdated) => format!(
            "The background service on this computer is an older version that can't show {device}'s notifications, so they appear on {device}. Update cagents here, or run `cagents daemon restart` if you already have."
        ),
        Some(Place::Unavailable(cause)) => format!(
            "This computer can't show notifications now, so {device}'s appear on {device}: {cause}"
        ),
    }
}

/// The device's daemon, as the courier needs it.
trait Device {
    /// Whether it can hand its notices to another computer.
    fn hands_over(&mut self) -> Result<bool, String>;
    /// `Ok(None)` when it predates the request.
    fn present(&mut self, offer: PresentNotices) -> Result<Option<PresentNoticesReply>, String>;
    /// Whether the connection it last answered on still stands.
    fn is_open(&self) -> bool;
}

/// This computer's desktop, as the courier needs it.
trait Desktop {
    /// `Ok(None)` when this computer's daemon predates the request.
    fn show(
        &mut self,
        notices: &[CarriedNotice],
        shown: &[CarriedNotice],
    ) -> Result<Option<ShowDeviceNoticesReply>, String>;
    fn preferences(&mut self, preferences: Preferences) -> Result<(), String>;
    /// Whether the desktop still shows what it was last given.
    fn is_open(&self) -> bool;
    /// Takes everything back.
    fn close(&mut self);
}

/// A connection kept between requests, and used only while it is quiet, as
/// [`deliver_control`] keeps its own.
struct Kept<F> {
    client: Option<ControlClient>,
    connect: F,
}

impl<F: FnMut() -> Result<ControlClient, String>> Kept<F> {
    fn new(connect: F) -> Self {
        Self {
            client: None,
            connect,
        }
    }

    fn is_open(&self) -> bool {
        self.client.as_ref().is_some_and(ControlClient::is_quiet)
    }

    /// Sends one request, on a new connection where the kept one is gone.
    fn request<T>(
        &mut self,
        request: impl FnOnce(&mut ControlClient) -> Result<T, crate::control::ControlError>,
    ) -> Result<T, String> {
        if !self.is_open() {
            self.client = None;
        }
        let mut client = match self.client.take() {
            Some(client) => client,
            None => (self.connect)()?,
        };
        let answer = request(&mut client).map_err(|error| error.to_string())?;
        self.client = Some(client);
        Ok(answer)
    }
}

impl<F: FnMut() -> Result<ControlClient, String>> Device for Kept<F> {
    fn hands_over(&mut self) -> Result<bool, String> {
        self.request(|client| Ok(client.supports(Capability::PresentNotices)))
    }

    fn present(&mut self, offer: PresentNotices) -> Result<Option<PresentNoticesReply>, String> {
        self.request(|client| client.present_notices(offer))
    }

    fn is_open(&self) -> bool {
        Kept::is_open(self)
    }
}

struct ThisDesktop<F> {
    daemon: Kept<F>,
    device: String,
    window: String,
    /// The daemon that last showed something.
    last: Option<HostSessionProof>,
}

impl<F: FnMut() -> Result<ControlClient, String>> Desktop for ThisDesktop<F> {
    fn show(
        &mut self,
        notices: &[CarriedNotice],
        shown: &[CarriedNotice],
    ) -> Result<Option<ShowDeviceNoticesReply>, String> {
        let Self {
            daemon,
            device,
            window,
            last,
        } = self;
        daemon.request(|client| {
            // A daemon started in the last one's place finds its notices on
            // the desktop. The same daemon took them down with the connection.
            let posted = if last.as_ref().is_some_and(|last| last != client.proof()) {
                shown.iter().map(|notice| notice.id).collect()
            } else {
                Vec::new()
            };
            let reply = client.show_device_notices(ShowDeviceNotices {
                device: device.clone(),
                window: window.clone(),
                notices: notices.to_vec(),
                posted,
            })?;
            *last = Some(client.proof().clone());
            Ok(reply)
        })
    }

    fn preferences(&mut self, preferences: Preferences) -> Result<(), String> {
        self.daemon
            .request(|client| client.notification_preferences(Some(preferences)))
    }

    fn is_open(&self) -> bool {
        self.daemon.is_open()
    }

    fn close(&mut self) {
        self.daemon.client = None;
    }
}

/// How many more new notices this desktop takes from the device.
struct Allowance {
    left: usize,
    since: Instant,
}

impl Allowance {
    fn new(now: Instant) -> Self {
        Self {
            left: MAX_CARRIED_NOTICES,
            since: now,
        }
    }

    fn take(&mut self, now: Instant) -> bool {
        while self.left < MAX_CARRIED_NOTICES && now >= self.since + ALLOWANCE {
            self.left += 1;
            self.since += ALLOWANCE;
        }
        if self.left == MAX_CARRIED_NOTICES {
            self.since = now;
        }
        let left = self.left.checked_sub(1);
        self.left = left.unwrap_or_default();
        left.is_some()
    }
}

/// Whether `new` is what this desktop already shows as `old`: a device that
/// changes what a notice is about raises a new one here.
fn same_toast(old: &CarriedNotice, new: &CarriedNotice) -> bool {
    old == new
        || old.id == new.id
            && matches!((old.event(), new.event()), (Some(old), Some(new)) if old.target == new.target)
}

/// Whether `notice` came with something of its conversation to quote.
fn quotable(notice: &CarriedNotice) -> bool {
    notice.event().is_some_and(|event| event.content.is_some())
}

struct Courier<D, H> {
    device: D,
    here: H,
    /// Which window this is to the device, on every connection.
    window: uuid::Uuid,
    /// What this desktop shows.
    shown: Vec<CarriedNotice>,
    /// Whether previews were on when it last showed them.
    previews: bool,
    /// Notices this desktop turned away or took down, until the device hears.
    returned: Vec<uuid::Uuid>,
    allowance: Allowance,
    /// The preferences this computer's daemon last took from here.
    told: Option<Preferences>,
    /// Whether the device may hold an offer from here.
    offering: bool,
    /// A desktop that couldn't show anything, and when to try it again.
    unavailable: Option<(Place, Instant)>,
}

impl<D: Device, H: Desktop> Courier<D, H> {
    fn new(device: D, here: H) -> Self {
        Self {
            device,
            here,
            window: uuid::Uuid::new_v4(),
            shown: Vec::new(),
            previews: false,
            returned: Vec::new(),
            allowance: Allowance::new(Instant::now()),
            told: None,
            offering: false,
            unavailable: None,
        }
    }

    fn run(
        &mut self,
        wake: &crossbeam_channel::Receiver<()>,
        wanted: &Mutex<Wanted>,
        sender: &async_channel::Sender<Action>,
    ) {
        use crossbeam_channel::RecvTimeoutError;
        let mut place = None;
        let mut settled = false;
        loop {
            match wake.recv_timeout(if settled { HEARTBEAT } else { RETRY }) {
                Ok(()) => {}
                Err(RecvTimeoutError::Timeout) if settled && self.is_open() => continue,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if sender.is_closed() {
                break;
            }
            let now = *wanted.lock().unwrap_or_else(|p| p.into_inner());
            let before = self.shown.clone();
            match self.round(now, Instant::now()) {
                Ok(at) => {
                    settled = matches!(at, Place::Here | Place::Off | Place::DeviceOutdated);
                    if place.as_ref() != Some(&at) {
                        place = Some(at.clone());
                        if sender
                            .send_blocking(Action::DeviceNoticesAppear(at))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                Err(error) => {
                    // The device can't be reached, which the window says
                    // elsewhere. What it already sent stays up.
                    tracing::debug!(%error, "could not carry the device's notices");
                    settled = false;
                }
            }
            if self.shown != before {
                thread::sleep(SPACING);
            }
        }
    }

    fn is_open(&self) -> bool {
        self.device.is_open() && (!self.offering || self.here.is_open())
    }

    /// Brings this desktop in line with the device's list, and says where its
    /// notices appear. Fails when the device doesn't answer.
    fn round(&mut self, wanted: Wanted, now: Instant) -> Result<Place, String> {
        let mut changed = self.told != Some(wanted.preferences);
        if changed {
            self.unavailable = None;
            // Best effort: this computer's own windows tell it too, and its
            // daemon reads the settings file when it starts.
            match self.here.preferences(wanted.preferences) {
                Ok(()) => self.told = Some(wanted.preferences),
                Err(error) => tracing::debug!(%error, "this computer's daemon missed a setting"),
            }
        }
        if !wanted.preferences.enabled {
            self.take_down();
            return self.withdraw(Place::Off);
        }
        // Asked first, so an older device costs this desktop nothing.
        if !self.device.hands_over()? {
            return Ok(self.device_outdated());
        }
        if let Some((place, until)) = &self.unavailable
            && now < *until
        {
            let place = place.clone();
            return self.withdraw(place);
        }
        self.unavailable = None;
        let preferences = serde_json::to_string(&wanted.preferences)
            .map_err(|error| format!("could not send notification settings: {error}"))?;
        let mut notices = self.shown.clone();
        for _ in 0..FOLLOWED {
            if std::mem::take(&mut changed)
                || !self.here.is_open()
                || notices != self.shown
                || !self.offering
            {
                notices.retain(|notice| {
                    let allowed = self.shown.iter().any(|shown| same_toast(shown, notice))
                        || self.allowance.take(now);
                    if !allowed {
                        self.returned.push(notice.id);
                    }
                    allowed
                });
                let left = self.left_as_shown(&notices, wanted.preferences.message_previews);
                match self.here.show(&notices, &left) {
                    Ok(Some(ShowDeviceNoticesReply {
                        problem: None,
                        declined,
                    })) => {
                        notices.retain(|notice| !declined.contains(&notice.id));
                        self.returned.extend(declined);
                        self.shown.clone_from(&notices);
                        self.previews = wanted.preferences.message_previews;
                    }
                    Err(error) => {
                        // What its daemon showed is still on the desktop, for
                        // the next one to take over.
                        let place = Place::Unavailable(error);
                        self.unavailable = Some((place.clone(), now + RETRY));
                        self.here.close();
                        return self.withdraw(place);
                    }
                    refused => {
                        let place = match refused {
                            Ok(Some(ShowDeviceNoticesReply {
                                problem: Some(problem),
                                ..
                            })) => Place::Unavailable(problem),
                            _ => Place::HereOutdated,
                        };
                        self.unavailable = Some((place.clone(), now + HEARTBEAT));
                        self.take_down();
                        return self.withdraw(place);
                    }
                }
            }
            let Some(reply) = self.tell(Some(preferences.clone()), wanted.used.elapsed())? else {
                return Ok(self.device_outdated());
            };
            self.offering = true;
            if reply.notices == self.shown {
                break;
            }
            notices = reply.notices;
            let mut ids = std::collections::BTreeSet::new();
            notices.retain(|notice| ids.insert(notice.id));
            notices.truncate(MAX_CARRIED_NOTICES);
        }
        Ok(Place::Here)
    }

    /// Withdraws the offer, so the device's notices go to its own desktop,
    /// with any this one took down.
    fn withdraw(&mut self, place: Place) -> Result<Place, String> {
        if self.offering || !self.returned.is_empty() {
            self.tell(None, Duration::ZERO)?;
            self.offering = false;
        }
        Ok(place)
    }

    /// Says what this desktop holds and what it gave back, with the
    /// `preferences` of an offer.
    fn tell(
        &mut self,
        preferences: Option<String>,
        idle: Duration,
    ) -> Result<Option<PresentNoticesReply>, String> {
        let declined: Vec<_> = self
            .returned
            .iter()
            .copied()
            .take(MAX_CARRIED_NOTICES)
            .collect();
        let told = declined.len();
        let reply = self.device.present(PresentNotices {
            window: self.window,
            idle_ms: u64::try_from(idle.as_millis()).unwrap_or(u64::MAX),
            preferences,
            posted: self.shown.iter().map(|notice| notice.id).collect(),
            declined,
        })?;
        self.returned.drain(..told);
        Ok(reply)
    }

    fn device_outdated(&mut self) -> Place {
        self.offering = false;
        self.take_down();
        self.returned.clear();
        Place::DeviceOutdated
    }

    /// What a new daemon here may leave on the desktop as the last one posted
    /// it. One that may quote what is no longer to be quoted isn't among
    /// them, as previews can be turned off here or there while none runs.
    fn left_as_shown(&self, notices: &[CarriedNotice], previews: bool) -> Vec<CarriedNotice> {
        self.shown
            .iter()
            .filter(|shown| {
                let quoted = self.previews && quotable(shown);
                let quotes = previews
                    && notices
                        .iter()
                        .any(|notice| notice.id == shown.id && quotable(notice));
                !quoted || quotes
            })
            .cloned()
            .collect()
    }

    fn take_down(&mut self) {
        self.returned
            .extend(self.shown.drain(..).map(|notice| notice.id));
        self.here.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A device daemon that keeps whatever offer it last had, and what came
    /// back to its own desktop.
    #[derive(Default)]
    struct FixtureDevice {
        outdated: bool,
        away: bool,
        belongs: Vec<CarriedNotice>,
        offer: Option<PresentNotices>,
        own: Vec<uuid::Uuid>,
        /// Every notice it was told came back, held or not.
        returned: Vec<uuid::Uuid>,
        windows: std::collections::BTreeSet<uuid::Uuid>,
    }

    impl Device for FixtureDevice {
        fn hands_over(&mut self) -> Result<bool, String> {
            if self.away {
                return Err("the device is away".into());
            }
            Ok(!self.outdated)
        }

        fn present(
            &mut self,
            offer: PresentNotices,
        ) -> Result<Option<PresentNoticesReply>, String> {
            if self.away {
                return Err("the device is away".into());
            }
            if self.outdated {
                return Ok(None);
            }
            self.windows.insert(offer.window);
            self.returned.extend(&offer.declined);
            let offered = offer.preferences.is_some();
            for notice in std::mem::take(&mut self.belongs) {
                if offer.declined.contains(&notice.id)
                    || !(offered || offer.posted.contains(&notice.id))
                {
                    self.own.push(notice.id);
                } else {
                    self.belongs.push(notice);
                }
            }
            self.offer = offered.then_some(offer);
            Ok(Some(PresentNoticesReply {
                notices: if offered {
                    self.belongs.clone()
                } else {
                    Vec::new()
                },
            }))
        }

        fn is_open(&self) -> bool {
            !self.away
        }
    }

    #[derive(Default)]
    struct FixtureDesktop {
        outdated: bool,
        stopped: bool,
        problem: Option<String>,
        /// What its settings leave out.
        unwanted: Vec<uuid::Uuid>,
        open: bool,
        shown: Vec<CarriedNotice>,
        kept: Vec<CarriedNotice>,
        shows: usize,
        preferences: Option<Preferences>,
    }

    impl Desktop for FixtureDesktop {
        fn show(
            &mut self,
            notices: &[CarriedNotice],
            shown: &[CarriedNotice],
        ) -> Result<Option<ShowDeviceNoticesReply>, String> {
            self.shows += 1;
            if self.stopped {
                return Err("the daemon is stopped".into());
            }
            if self.outdated {
                return Ok(None);
            }
            self.open = true;
            self.kept = shown.to_vec();
            let (declined, wanted): (Vec<_>, Vec<_>) = notices
                .iter()
                .cloned()
                .partition(|notice| self.unwanted.contains(&notice.id));
            if self.problem.is_none() {
                self.shown = wanted;
            }
            Ok(Some(ShowDeviceNoticesReply {
                problem: self.problem.clone(),
                declined: declined.iter().map(|notice| notice.id).collect(),
            }))
        }

        fn preferences(&mut self, preferences: Preferences) -> Result<(), String> {
            self.preferences = Some(preferences);
            Ok(())
        }

        fn is_open(&self) -> bool {
            self.open
        }

        fn close(&mut self) {
            self.open = false;
            self.shown.clear();
        }
    }

    fn notice(event: &str) -> CarriedNotice {
        CarriedNotice {
            id: uuid::Uuid::new_v4(),
            event: event.into(),
        }
    }

    fn wanted() -> Wanted {
        Wanted {
            preferences: Preferences::default(),
            focused: true,
            used: Instant::now(),
        }
    }

    fn courier() -> Courier<FixtureDevice, FixtureDesktop> {
        Courier::new(FixtureDevice::default(), FixtureDesktop::default())
    }

    #[test]
    fn a_devices_notices_are_shown_confirmed_and_taken_back() {
        let mut courier = courier();
        let now = Instant::now();
        assert_eq!(courier.round(wanted(), now), Ok(Place::Here));
        assert_eq!(courier.here.preferences, Some(Preferences::default()));
        let asked = notice("asked");
        courier.device.belongs = vec![asked.clone()];
        assert_eq!(courier.round(wanted(), now), Ok(Place::Here));
        assert_eq!(courier.here.shown, [asked.clone()]);
        let offer = courier.device.offer.clone().unwrap();
        assert_eq!(offer.posted, [asked.id], "the device hears it is shown");

        let shows = courier.here.shows;
        assert_eq!(courier.round(wanted(), now), Ok(Place::Here));
        assert_eq!(courier.here.shows, shows, "nothing changed");

        // Read on either computer.
        courier.device.belongs.clear();
        assert_eq!(courier.round(wanted(), now), Ok(Place::Here));
        assert!(courier.here.shown.is_empty());
        assert!(courier.device.offer.unwrap().posted.is_empty());
    }

    #[test]
    fn a_desktop_that_cannot_show_them_leaves_them_to_the_device() {
        let mut courier = courier();
        let now = Instant::now();
        courier.here.problem = Some("No portal".into());
        let unavailable = Ok(Place::Unavailable("No portal".into()));
        assert_eq!(courier.round(wanted(), now), unavailable);
        assert_eq!(courier.device.offer, None);
        assert_eq!(courier.round(wanted(), now), unavailable);
        assert_eq!(courier.here.shows, 1, "a busy device doesn't hammer it");

        // It comes back, holds a notice, and fails again.
        courier.here.problem = None;
        let (asked, again) = (notice("asked"), notice("again"));
        courier.device.belongs = vec![asked.clone()];
        let later = now + HEARTBEAT;
        assert_eq!(courier.round(wanted(), later), Ok(Place::Here));
        assert!(courier.device.offer.is_some());
        courier.here.problem = Some("No portal".into());
        courier.device.belongs.push(again.clone());
        assert_eq!(courier.round(wanted(), later), unavailable);
        assert_eq!(courier.device.offer, None);
        assert_eq!(
            courier.device.own,
            [asked.id, again.id],
            "the device shows them itself, with the one taken down here"
        );
        assert!(courier.here.shown.is_empty());
    }

    #[test]
    fn a_notice_this_desktop_leaves_out_goes_to_the_devices() {
        let mut courier = courier();
        let now = Instant::now();
        let (asked, done) = (notice("asked"), notice("done"));
        courier.here.unwanted = vec![done.id];
        courier.device.belongs = vec![asked.clone(), done.clone()];
        assert_eq!(courier.round(wanted(), now), Ok(Place::Here));
        assert_eq!(courier.here.shown, [asked.clone()]);
        assert_eq!(courier.device.own, [done.id]);
        assert_eq!(courier.device.offer.unwrap().posted, [asked.id]);
    }

    #[test]
    fn a_device_cannot_flood_this_desktop() {
        let mut courier = courier();
        let now = Instant::now();
        let mut posted = 0;
        for _ in 0..20 {
            courier.device.belongs = (0..MAX_CARRIED_NOTICES).map(|_| notice("spam")).collect();
            assert_eq!(courier.round(wanted(), now), Ok(Place::Here));
            posted += courier.here.shown.len();
        }
        assert_eq!(posted, MAX_CARRIED_NOTICES);
        assert_eq!(courier.device.own.len(), MAX_CARRIED_NOTICES * 19);

        // It is given a little more as time passes.
        courier.device.belongs = vec![notice("later"), notice("too many")];
        let later = now + ALLOWANCE;
        assert_eq!(courier.round(wanted(), later), Ok(Place::Here));
        assert_eq!(courier.here.shown.len(), 1);
    }

    #[test]
    fn a_device_cannot_flood_this_desktop_by_changing_what_its_notices_are_about() {
        let mut courier = courier();
        let now = Instant::now();
        let ids: Vec<_> = (0..MAX_CARRIED_NOTICES)
            .map(|_| uuid::Uuid::new_v4())
            .collect();
        let mut posted = 0;
        for round in 0..20 {
            courier.device.belongs = ids
                .iter()
                .chain(&ids)
                .map(|id| CarriedNotice {
                    id: *id,
                    event: format!("spam {round}"),
                })
                .collect();
            assert_eq!(courier.round(wanted(), now), Ok(Place::Here));
            posted += courier.here.shown.len();
        }
        assert_eq!(posted, MAX_CARRIED_NOTICES);
    }

    #[test]
    fn a_notice_taken_down_while_the_device_is_away_is_given_back_to_it() {
        let mut courier = courier();
        let now = Instant::now();
        let asked = notice("asked");
        courier.device.belongs = vec![asked.clone()];
        assert_eq!(courier.round(wanted(), now), Ok(Place::Here));

        // The connection drops, and the device forgets what was confirmed.
        courier.device.away = true;
        courier.device.belongs.clear();
        let off = Wanted {
            preferences: Preferences {
                enabled: false,
                ..Default::default()
            },
            ..wanted()
        };
        assert!(courier.round(off, now).is_err());
        assert!(courier.here.shown.is_empty());
        courier.device.away = false;
        assert_eq!(courier.round(off, now), Ok(Place::Off));
        assert_eq!(courier.device.returned, [asked.id]);
        assert_eq!(courier.round(off, now), Ok(Place::Off));
        assert_eq!(courier.device.returned.len(), 1, "told once");
    }

    #[test]
    fn an_older_daemon_at_either_end_is_named() {
        let mut courier = courier();
        let now = Instant::now();
        courier.device.outdated = true;
        assert_eq!(courier.round(wanted(), now), Ok(Place::DeviceOutdated));
        assert_eq!(courier.here.shows, 0);
        courier.device.outdated = false;
        courier.here.outdated = true;
        assert_eq!(courier.round(wanted(), now), Ok(Place::HereOutdated));
        assert_eq!(courier.device.offer, None);

        let text = explanation("build-host", Some(&Place::DeviceOutdated));
        assert!(
            text.contains("`cagents device update build-host`"),
            "{text}"
        );
        let text = explanation("build-host", Some(&Place::HereOutdated));
        assert!(text.contains("`cagents daemon restart`"), "{text}");
    }

    #[test]
    fn turning_notifications_off_here_gives_the_device_its_own_back() {
        let mut courier = courier();
        let now = Instant::now();
        courier.device.belongs = vec![notice("asked")];
        assert_eq!(courier.round(wanted(), now), Ok(Place::Here));
        let off = Wanted {
            preferences: Preferences {
                enabled: false,
                ..Default::default()
            },
            ..wanted()
        };
        assert_eq!(courier.round(off, now), Ok(Place::Off));
        assert_eq!(courier.device.own.len(), 1);
        assert_eq!(courier.device.offer, None);
        assert!(courier.here.shown.is_empty());
        assert_eq!(courier.here.preferences, Some(off.preferences));
    }

    #[test]
    fn a_lost_daemon_at_either_end_loses_no_notice() {
        let mut courier = courier();
        let now = Instant::now();
        let asked = notice("asked");
        courier.device.belongs = vec![asked.clone()];
        assert_eq!(courier.round(wanted(), now), Ok(Place::Here));

        // The network drops: what came stays up, and is still known after.
        courier.device.away = true;
        assert!(courier.round(wanted(), now).is_err());
        assert_eq!(courier.here.shown, [asked.clone()]);
        courier.device.away = false;
        assert_eq!(courier.round(wanted(), now), Ok(Place::Here));
        assert_eq!(courier.device.offer.as_ref().unwrap().posted, [asked.id]);
        assert_eq!(courier.device.windows.len(), 1, "still the same window");

        // This computer's daemon restarts: the next one is given everything,
        // and told what the last one left on the desktop.
        courier.here.open = false;
        courier.here.stopped = true;
        courier.here.shown.clear();
        assert!(matches!(
            courier.round(wanted(), now),
            Ok(Place::Unavailable(_))
        ));
        assert_eq!(
            courier.device.offer, None,
            "new ones appear there meanwhile"
        );
        assert!(courier.device.own.is_empty(), "this one is still up here");
        courier.here.stopped = false;
        let later = now + RETRY;
        assert_eq!(courier.round(wanted(), later), Ok(Place::Here));
        assert_eq!(courier.here.shown, [asked.clone()]);
        assert_eq!(courier.here.kept, [asked.clone()]);
        assert_eq!(courier.device.offer.unwrap().posted, [asked.id]);
    }

    /// Previews turned off while no daemon runs here: the next one replaces
    /// what the last one quoted, and leaves the rest where it is.
    #[test]
    fn a_quote_does_not_outlive_previews_turned_off_between_daemons() {
        use crate::{
            model::TerminalId,
            notifications::{Content, Event, Evidence, Notice},
        };
        let carried = |content: Option<Content>| {
            CarriedNotice::new(&Notice {
                id: uuid::Uuid::new_v4(),
                event: Event {
                    target: Target::Session(TerminalId::new()),
                    source_session: None,
                    provider: Some(crate::agent::Provider::Codex),
                    directory: Some("/srv/project".into()),
                    destination: None,
                    evidence: Evidence {
                        key: "turn".into(),
                        kind: Kind::Succeeded,
                    },
                    content,
                },
                delivered: false,
                acknowledged: false,
                window: None,
            })
            .unwrap()
        };
        let quoting = carried(Some(Content {
            conversation: "Fix the parser".into(),
            preview: "It is fixed".into(),
            request: None,
        }));
        let plain = carried(None);
        let previews = |message_previews| Wanted {
            preferences: Preferences {
                message_previews,
                ..Default::default()
            },
            ..wanted()
        };
        let now = Instant::now();
        for (still_on, there, left) in [
            (true, quoting.clone(), vec![quoting.clone(), plain.clone()]),
            (false, quoting.clone(), vec![plain.clone()]),
            // Turned off on the device: what it sends quotes nothing.
            (
                true,
                CarriedNotice {
                    id: quoting.id,
                    ..carried(None)
                },
                vec![plain.clone()],
            ),
        ] {
            let mut courier = courier();
            courier.device.belongs = vec![quoting.clone(), plain.clone()];
            assert_eq!(courier.round(previews(true), now), Ok(Place::Here));

            courier.here.open = false;
            courier.device.belongs[0] = there;
            assert_eq!(courier.round(previews(still_on), now), Ok(Place::Here));
            assert_eq!(courier.here.kept, left, "previews here: {still_on}");
        }
    }

    #[test]
    fn a_setting_changed_here_is_applied_to_what_is_already_shown() {
        let mut courier = courier();
        let now = Instant::now();
        let done = notice("done");
        courier.device.belongs = vec![done.clone()];
        assert_eq!(courier.round(wanted(), now), Ok(Place::Here));
        courier.here.unwanted = vec![done.id];
        let quiet = Wanted {
            preferences: Preferences {
                success: false,
                ..Default::default()
            },
            ..wanted()
        };
        assert_eq!(courier.round(quiet, now), Ok(Place::Here));
        assert!(courier.here.shown.is_empty());
        assert_eq!(courier.device.own, [done.id]);
    }
}
