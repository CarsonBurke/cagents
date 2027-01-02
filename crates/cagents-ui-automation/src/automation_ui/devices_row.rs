//! Which linked devices' permission prompts a bot answers, as the Devices row
//! of its form. The choice is kept beside the bot, not in it, so it is read
//! and saved on its own; see [`crate::automations::prompts::devices`].

use cosmic::iced::Task;

use super::{
    Automation, BTreeSet, Draft, Effect, PAGE, Pending, PromptScope, SAVED_PAUSED,
    SAVED_STILL_PAUSED, State, Uuid, When, formatting::button,
};
use crate::{
    automations::{
        UnsentDevices,
        prompts::devices::{Device, Devices, Request, Standing, seen_from},
    },
    device_trust::RelayState,
    hidden_text::shown_line,
    settings_widgets::{Setting, field},
    ui_controls::{
        Icon,
        multi_select::{
            Changed, Chosen, MultiOption, MultiSelectAction, MultiSelectState, multi_select,
        },
    },
};

/// Leads what to do where the bot was saved and its devices weren't.
const DEVICES_UNSAVED: &str = "Saved, but its devices weren’t.";

/// A computer whose prompts the bot may answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// This one, which it always does.
    Here,
    /// The linked device of this name.
    Device(String),
}

pub type Action = MultiSelectAction<Place>;

/// What an open form knows of the linked devices.
#[derive(Default)]
pub(super) struct FormDevices {
    /// Whether they were asked for, since the list last opened.
    asked: bool,
    failure: Option<String>,
    /// What was chosen in the form before the window went, until the devices
    /// are read.
    left: Option<UnsentDevices>,
    /// The person was told that [`Self::left`] couldn't be saved, and that
    /// saving again goes on without it. Not once the devices are read.
    told: bool,
    /// The save under way goes on without what was chosen, whatever is read
    /// meanwhile: that is what the person was told as they pressed.
    goes_on: bool,
    /// The bot was made in this form, so it had no devices.
    new: bool,
    row: Option<DevicesRow>,
}

impl FormDevices {
    /// What was chosen and not saved.
    pub(super) fn unsent(&self) -> Option<UnsentDevices> {
        self.row
            .as_ref()
            .and_then(DevicesRow::choice)
            .or_else(|| self.left.clone())
    }

    pub(super) fn put_back(&mut self, left: Option<UnsentDevices>) {
        self.left = left;
    }

    fn read(&mut self, result: Result<Devices, String>) {
        match (result, &mut self.row) {
            (Ok(devices), Some(row)) => row.read(devices),
            (Ok(devices), None) => {
                let mut row = DevicesRow::new(devices);
                if let Some(left) = self.left.take() {
                    row.put_back(left);
                }
                self.row = Some(row);
                self.failure = None;
                self.told = false;
            }
            // What was read before still shows.
            (Err(_), Some(_)) => {}
            (Err(error), None) => self.failure = Some(error),
        }
    }
}

/// Which devices an open form asks for; see [`State::devices_to_read`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DevicesRead {
    /// The form, for its [`super::Action::DevicesRead`].
    pub form: Uuid,
    /// The bot whose devices are to be read. One not saved yet needs only the
    /// devices linked here.
    pub automation: Option<Uuid>,
}

/// The row, from when the form opened.
struct DevicesRow {
    /// The devices linked here, as last read.
    devices: Devices,
    chosen: Chosen<Place>,
    /// Of those chosen, the devices the person ticked by hand. Only these
    /// answer again where someone stopped the bot.
    by_hand: BTreeSet<String>,
    /// The devices there were as every device was chosen, but for any that
    /// stopped the bot. One that an agent linked since is none of them.
    covered: BTreeSet<String>,
    list: MultiSelectState<Place>,
}

impl DevicesRow {
    fn new(devices: Devices) -> Self {
        Self {
            chosen: chosen(&devices),
            devices,
            by_hand: BTreeSet::new(),
            covered: BTreeSet::new(),
            list: MultiSelectState::default(),
        }
    }

    /// Takes in how the devices stand now. What the person chose since the form
    /// opened stays, but for a device that stopped the bot meanwhile.
    fn read(&mut self, devices: Devices) {
        if self.choice().is_none() {
            let list = std::mem::take(&mut self.list);
            *self = Self {
                list,
                ..Self::new(devices)
            };
            return;
        }
        let known = std::mem::replace(&mut self.devices, devices).devices;
        let had_stopped = |name: &str| {
            let mut known = known.iter();
            known.any(|device| device.device == name && device.standing == Standing::Stopped)
        };
        let stopped =
            self.devices.devices.iter().filter(|device| {
                device.standing == Standing::Stopped && !had_stopped(&device.device)
            });
        for Device { device, .. } in stopped {
            self.by_hand.remove(device);
            self.covered.remove(device);
            if let Chosen::These(places) = &mut self.chosen {
                places.retain(|place| *place != Place::Device(device.clone()));
            }
        }
    }

    /// Shows what was chosen in the form before the window went. A device that
    /// is stopped now may have been stopped since, so it is to be ticked again.
    fn put_back(&mut self, left: UnsentDevices) {
        let linked = |name: &String| {
            let mut devices = self.devices.devices.iter();
            devices.any(|device| device.device == *name && device.standing != Standing::Stopped)
        };
        let kept = |names: Vec<String>| names.into_iter().filter(linked).collect::<BTreeSet<_>>();
        let (devices, by_hand) = (kept(left.devices), kept(left.by_hand));
        self.by_hand = by_hand;
        if left.every {
            self.chosen = Chosen::All;
            self.covered = devices;
        } else {
            self.chosen = these(devices);
        }
    }

    /// Answers `action`: whether it changed which devices are chosen, and what
    /// moves the keyboard with it.
    fn update<T: Send + 'static>(&mut self, action: Action) -> (bool, Task<T>) {
        let mut chosen = self.chosen.clone();
        let (changed, task) = self.list.update(action, &mut chosen);
        let changed = match changed {
            Changed::No => false,
            Changed::Chosen => {
                self.choose(chosen);
                true
            }
            Changed::Included(place) => self.include(place),
            Changed::Excluded(place) => self.exclude(&place),
        };
        (changed, task)
    }

    /// Has every device take in one it passes over. Whether it did.
    fn include(&mut self, place: Place) -> bool {
        match place {
            Place::Here => false,
            Place::Device(device) => self.by_hand.insert(device),
        }
    }

    /// Undoes [`Self::include`]. Whether it did.
    fn exclude(&mut self, place: &Place) -> bool {
        match place {
            Place::Here => false,
            Place::Device(device) => self.by_hand.remove(device),
        }
    }

    fn choose(&mut self, chosen: Chosen<Place>) {
        let before = self.picked();
        self.chosen = chosen;
        self.covered.clear();
        if self.chosen == Chosen::All {
            // One ticked just before stays so, also if it had stopped the bot.
            let linked = self.devices.devices.iter();
            let covered = linked.filter(|device| device.standing != Standing::Stopped);
            self.covered
                .extend(covered.map(|device| device.device.clone()));
        } else {
            let now = self.picked();
            self.by_hand.retain(|device| now.contains(device));
            self.by_hand.extend(now.difference(&before).cloned());
        }
    }

    /// The devices picked one by one.
    fn picked(&self) -> BTreeSet<String> {
        match &self.chosen {
            Chosen::All => BTreeSet::new(),
            Chosen::These(places) => places
                .iter()
                .filter_map(|place| match place {
                    Place::Here => None,
                    Place::Device(device) => Some(device.clone()),
                })
                .collect(),
        }
    }

    /// Whether the bot answers `device` once this is saved.
    fn answers(&self, device: &Device) -> bool {
        match &self.chosen {
            Chosen::All => self.covers(device) || self.by_hand.contains(&device.device),
            Chosen::These(places) => places.contains(&Place::Device(device.device.clone())),
        }
    }

    /// Whether every device takes in `device` by itself, without the person
    /// ticking that one.
    fn covers(&self, device: &Device) -> bool {
        answered(device) || self.covered.contains(&device.device)
    }

    /// What is to be saved: `None` while it is as it was read.
    fn choice(&self) -> Option<UnsentDevices> {
        let every = self.chosen == Chosen::All;
        let devices = || self.devices.devices.iter();
        let differs = every != self.devices.every
            || devices().any(|device| self.answers(device) != answered(device));
        // One unlinked meanwhile is left out.
        let names = |chosen: &dyn Fn(&Device) -> bool| {
            let chosen = devices().filter(|device| chosen(device));
            chosen.map(|device| device.device.clone()).collect()
        };
        differs.then(|| UnsentDevices {
            every,
            devices: names(&|device| self.answers(device)),
            by_hand: names(&|device| self.by_hand.contains(&device.device)),
        })
    }

    /// Whether the bot answers any other device as it is saved.
    fn answers_elsewhere(&self) -> bool {
        self.devices.every || self.devices.devices.iter().any(answered)
    }

    /// The computers whose prompts the bot answers once this is saved, if not
    /// only its own.
    fn answered_on(&self) -> Option<String> {
        let devices = self.devices.devices.iter();
        let names = devices.filter(|device| self.answers(device));
        computers(
            host(),
            self.chosen == Chosen::All,
            names.map(|device| device.device.as_str()),
        )
    }

    /// Why the bot doesn't answer `device`, where one could think it does: in
    /// the list, and after the device's name.
    fn lack(&self, device: &Device) -> Option<(&'static str, &'static str)> {
        if self.answers(device) {
            return (device.connection == Some(RelayState::NeedsUpdate))
                .then_some(("Needs an update", "needs an update"));
        }
        if device.standing == Standing::Stopped {
            Some(("Stopped there", "stopped this bot"))
        } else {
            (self.chosen == Chosen::All).then_some(("Not chosen yet", "isn’t chosen yet"))
        }
    }

    /// Which of the devices chosen aren't covered, for whoever doesn't open the
    /// list.
    fn uncovered(&self) -> String {
        let devices = self.devices.devices.iter();
        let mut lacking = devices
            .filter(|device| self.chosen == Chosen::All || self.answers(device))
            .filter_map(|device| Some((device, self.lack(device)?.1)));
        match (lacking.next(), lacking.count()) {
            (None, _) => String::new(),
            (Some((device, lack)), 0) => format!("{} {lack}", shown_line(&device.device)),
            (Some(_), more) => format!("{} not covered", more + 1),
        }
    }

    /// `host` is the device the bot is on, unless that is this computer.
    fn options(&self, host: Option<&str>) -> Vec<MultiOption<Place>> {
        let here = match host {
            Some(host) => MultiOption::new(Place::Here, shown_line(host)),
            None => MultiOption::new(Place::Here, "This computer"),
        }
        .icon(Icon::computer(host.is_none()))
        .fixed();
        let devices = self.devices.devices.iter().map(|device| {
            let place = Place::Device(device.device.clone());
            let mut option = MultiOption::new(place, shown_line(&device.device).into_owned())
                .icon(Icon::computer(false));
            if self.chosen == Chosen::All && !self.covers(device) {
                option = if self.answers(device) {
                    option.taken_in()
                } else {
                    option.left_out()
                };
            }
            let note = match (self.lack(device), &device.connection) {
                (Some((note, _)), _) => Some(note),
                (None, Some(RelayState::NeedsUpdate)) => Some("Needs an update"),
                (None, Some(RelayState::BackingOff { .. })) => Some("Can’t be reached"),
                (None, _) => None,
            };
            match note {
                Some(note) => option.note(note),
                None => option,
            }
        });
        std::iter::once(here).chain(devices).collect()
    }

    /// The row, unless no device is linked. `host` is as for
    /// [`Self::options`].
    fn setting(&self, host: Option<&str>) -> Option<Setting<'_, super::Action>> {
        if self.devices.devices.is_empty() {
            return None;
        }
        let control = multi_select("bot.devices", "Devices", self.options(host), &self.chosen)
            .every("Every device", Some(Icon::Grid))
            .search("Find a device")
            .footer(footer(host))
            .view(&self.list)
            .map(super::Action::Devices);
        Some(field("Devices", self.uncovered(), control))
    }
}

/// The device this window is on, and so the bots in it, unless that is this
/// computer.
fn host() -> Option<&'static str> {
    crate::device::selected().map(|device| device.name.as_str())
}

/// The computers whose prompts a bot on `host`, or on this one, answers, unless
/// that is the only one: `every` linked device, or `devices`.
fn computers<'a>(
    host: Option<&str>,
    every: bool,
    devices: impl Iterator<Item = &'a str>,
) -> Option<String> {
    let own = host.map_or("this computer".into(), shown_line);
    let devices: Vec<_> = devices.map(shown_line).collect();
    Some(match &devices[..] {
        _ if every => format!("{own} and every linked device"),
        [] => return None,
        [one] => format!("{own} and {one}"),
        [one, other] => format!("{own}, {one} and {other}"),
        more => format!("{own} and {} linked devices", more.len()),
    })
}

/// Where the bot decides: `host`, or this computer.
fn footer(host: Option<&str>) -> String {
    match host {
        Some(host) => format!(
            "Requests from other devices are sent to {} and decided there.",
            shown_line(host)
        ),
        None => "Requests from other devices are sent to this computer and decided here.".into(),
    }
}

/// Whether the bot answers `device` as it stands.
fn answered(device: &Device) -> bool {
    matches!(device.standing, Standing::Telling | Standing::Allowed)
}

/// What is chosen as `devices` stand.
fn chosen(devices: &Devices) -> Chosen<Place> {
    if devices.every {
        return Chosen::All;
    }
    let answered = devices.devices.iter().filter(|device| answered(device));
    these(answered.map(|device| device.device.clone()))
}

/// `devices`, beside this computer.
fn these(devices: impl IntoIterator<Item = String>) -> Chosen<Place> {
    let devices = devices.into_iter().map(Place::Device);
    Chosen::These(std::iter::once(Place::Here).chain(devices).collect())
}

impl Draft {
    /// Whether the form lets the person choose devices.
    fn offers_devices(&self) -> bool {
        self.answers_prompts() && self.scope == PromptScope::Everywhere
    }

    /// Whether the bot, as it was saved, can answer other devices.
    fn could_answer_devices(&self) -> bool {
        self.base.is_some()
            && self
                .saved
                .as_ref()
                .is_some_and(|saved| saved.all_triggers().any(When::answers_every_project))
    }

    /// The computers whose prompts it answers as the form stands, as far as they
    /// were read and are not only its own.
    pub(super) fn answered_on(&self) -> Option<String> {
        self.devices.row.as_ref()?.answered_on()
    }

    /// What to say where saving ends its answering other devices, because it
    /// no longer answers every project.
    pub(super) fn drops_devices(&self) -> Option<&'static str> {
        if self.offers_devices()
            || self.extra_triggers.iter().any(When::answers_every_project)
            || !self.could_answer_devices()
        {
            return None;
        }
        match &self.devices.row {
            Some(row) => row
                .answers_elsewhere()
                .then_some("Saving stops it answering your other devices."),
            // They aren't read yet, or couldn't be.
            None => Some("If it answers your other devices, saving stops that."),
        }
    }

    /// The devices chosen in the form, if saving is to change them.
    pub(super) fn devices_choice(&self) -> Option<UnsentDevices> {
        let row = self
            .devices
            .row
            .as_ref()
            .filter(|_| self.offers_devices())?;
        row.choice()
    }

    /// Decides, as a save is pressed, whether it goes on without the devices
    /// chosen in the form.
    pub(super) fn settle_devices(&mut self) {
        self.devices.goes_on = self.devices.told && self.has_unread_devices();
    }

    /// Whether devices were chosen in it that can't be saved, because none are
    /// read yet.
    fn has_unread_devices(&self) -> bool {
        self.offers_devices() && self.devices.row.is_none() && self.devices.left.is_some()
    }

    /// Whether it was saved without the devices chosen in it.
    pub(super) fn dropped_devices(&self) -> bool {
        self.devices.goes_on
    }

    /// Whether devices were chosen in the form that aren't saved.
    pub(super) fn changes_devices(&self) -> bool {
        self.offers_devices() && self.devices.unsent().is_some()
    }

    /// The devices whose prompts it answers, where it can and any is linked.
    pub(super) fn devices_setting(&self) -> Option<Setting<'_, super::Action>> {
        if !self.offers_devices() {
            return None;
        }
        match (&self.devices.row, &self.devices.failure) {
            (Some(row), _) => row.setting(host()),
            (None, Some(failure)) => Some(
                field(
                    "Devices",
                    "",
                    button("Try again", super::Action::ReadDevices, true),
                )
                .error(Some(failure)),
            ),
            (None, None) => None,
        }
    }

    /// Goes on from `before`, which was saved as this shows it, but for the
    /// devices chosen in it.
    fn go_on_from(&mut self, before: Self) {
        self.folder_look = before
            .folder_look()
            .cloned()
            .zip(self.base)
            .map(|(looked, (_, revision))| (revision, looked));
        self.new_id = before.new_id;
        // An edit pauses one that is on, which is then turned on again.
        self.enabled = before.enabled;
        self.enables = before.enables;
        self.agreed_command = before.agreed_command;
        self.command_read = before.command_read;
        self.models_asked = before.models_asked;
        self.devices = before.devices;
        self.devices.asked = false;
        self.devices.new |= before.base.is_none();
    }
}

impl State {
    /// Whether the devices whose prompts `automation` answers are to be read, to
    /// say so before it is turned on. The answer is an
    /// [`Action::AnswersRead`](super::Action::AnswersRead).
    pub fn answers_to_read(&mut self, automation: &Automation) -> bool {
        let mut triggers = automation.definition.all_triggers();
        if automation.enabled || !triggers.any(When::answers_every_project) {
            return false;
        }
        let read = self.answers.get(&automation.id);
        if read.is_some_and(|(revision, _)| *revision == automation.revision) {
            return false;
        }
        // What was read before shows until then.
        let before = self.answers.remove(&automation.id).and_then(|(_, on)| on);
        self.answers
            .insert(automation.id, (automation.revision, before));
        true
    }

    pub(super) fn answers_read(&mut self, automation: Uuid, result: Result<Devices, String>) {
        let Some((_, on)) = self.answers.get_mut(&automation) else {
            return;
        };
        *on = match result {
            Ok(devices) => computers(
                host(),
                devices.every,
                devices
                    .devices
                    .iter()
                    .filter(|device| answered(device))
                    .map(|device| device.device.as_str()),
            ),
            Err(_) => {
                let own = host().map_or("this computer".into(), shown_line);
                Some(format!("{own} and any device you chose for it"))
            }
        };
    }

    /// The computers whose prompts `automation` answers, as far as they were
    /// read and are not only its own.
    pub(super) fn answered_on(&self, automation: Uuid) -> Option<String> {
        self.answers.get(&automation)?.1.clone()
    }

    /// Has the devices `automation` answers read again, as after they changed.
    pub fn forget_answers(&mut self, automation: Uuid) {
        if let Some((revision, _)) = self.answers.get_mut(&automation) {
            // None is saved at this one.
            *revision = 0;
        }
    }

    /// The linked devices the open form is to show and hasn't asked for. The
    /// answer is an [`Action::DevicesRead`](super::Action::DevicesRead).
    pub fn devices_to_read(&mut self) -> Option<DevicesRead> {
        if self.saving() {
            return None;
        }
        let draft = self.draft.as_mut()?;
        if draft.devices.asked || !(draft.could_answer_devices() || draft.offers_devices()) {
            return None;
        }
        draft.devices.asked = true;
        Some(DevicesRead {
            form: draft.new_id,
            automation: draft.base.map(|(id, _)| id),
        })
    }

    pub(super) fn devices_read(&mut self, form: Uuid, result: Result<Devices, String>) {
        let Some(draft) = self.draft.as_mut().filter(|draft| draft.new_id == form) else {
            return;
        };
        let told = draft.devices.told;
        draft.devices.read(result);
        // A save under way says itself what came of it.
        if self.saving() || !self.says_devices_unsaved() {
            return;
        }
        let Some(draft) = &mut self.draft else {
            return;
        };
        match (&draft.devices.row, draft.devices.failure.clone()) {
            (Some(_), _) if draft.devices.unsent().is_none() => self.say_devices_kept(),
            (Some(_), _) if told => self.say_devices_unsaved(None, false),
            (None, Some(why)) if !told && draft.has_unread_devices() => {
                draft.devices.told = true;
                self.say_devices_unsaved(Some(&why), true);
            }
            _ => {}
        }
    }

    pub(super) fn read_devices_again(&mut self) {
        if let Some(draft) = &mut self.draft {
            draft.devices.failure = None;
            draft.devices.asked = false;
            if std::mem::take(&mut draft.devices.told) {
                self.save_devices_again();
            }
        }
    }

    /// Saving again no longer goes on without the devices chosen, as the form
    /// said. It still has to say that the bot is saved, which may have paused it.
    fn save_devices_again(&mut self) {
        if self.says_devices_unsaved() {
            self.say_devices_unsaved(None, false);
        }
    }

    fn says_devices_unsaved(&self) -> bool {
        let said = self.error.as_deref();
        said.is_some_and(|error| error.starts_with(DEVICES_UNSAVED))
    }

    pub(super) fn act_on_devices(&mut self, action: Action) -> Option<Effect> {
        if self.saving() {
            return None;
        }
        let devices = &mut self.draft.as_mut()?.devices;
        let row = devices.row.as_mut()?;
        let was_open = row.list.is_open();
        let (changed, task) = row.update(action);
        // How each stands is read as the person comes to look.
        devices.asked &= was_open || !row.list.is_open();
        if changed {
            self.clear_error();
        }
        Some(Effect::Widget(task))
    }

    /// Saves the devices chosen in the form, once the bot is. The form stays
    /// until that is done, and shows the bot as it was saved.
    pub(super) fn choose_devices(&mut self) -> Option<Effect> {
        let UnsentDevices {
            every,
            devices,
            by_hand,
        } = self
            .draft
            .as_ref()
            .filter(|draft| !draft.dropped_devices())?
            .devices_choice()?;
        let automation = self.show_saved()?;
        self.sequence = self.sequence.wrapping_add(1);
        self.pending = Some((self.sequence, Pending::ChooseDevices));
        Some(Effect::ChooseDevices {
            sequence: self.sequence,
            request: Request::Choose {
                automation,
                every,
                devices,
                again: by_hand,
            },
        })
    }

    /// Keeps the form, once the bot is saved, where the devices chosen in it
    /// before the window went can't be saved because none are read yet. Whether
    /// it did. Where they can't be read, saving again goes on without them.
    pub(super) fn keeps_unread_devices(&mut self) -> bool {
        let Some(draft) = self
            .draft
            .as_mut()
            .filter(|draft| !draft.dropped_devices() && draft.has_unread_devices())
        else {
            return false;
        };
        let why = draft.devices.failure.clone();
        draft.devices.told = why.is_some();
        if self.show_saved().is_none() {
            return false;
        }
        let goes_on = why.is_some();
        self.say_devices_unsaved(why.as_deref(), goes_on);
        true
    }

    /// Has the form show the bot as it was saved, with the devices chosen in it
    /// still to be. The bot's ID.
    fn show_saved(&mut self) -> Option<Uuid> {
        let saved = self.selected.as_ref()?;
        let id = saved.id;
        let mut form = self.draft_of(saved);
        form.go_on_from(self.draft.take()?);
        self.draft = Some(form);
        Some(id)
    }

    /// What to press to save the form again, and that it turns the bot on, if
    /// it does.
    fn save_again(&self) -> (&'static str, &'static str) {
        let off = self.selected.as_ref().is_some_and(|saved| !saved.enabled);
        // One that was on has only Save, which turns it on again.
        match self.draft.as_ref().filter(|_| off) {
            Some(draft) if draft.enabled => ("Save again", " to turn it on"),
            Some(draft) if draft.enables => ("Save and turn on again", " to turn it on"),
            _ => ("Save again", ""),
        }
    }

    /// The bot already has the devices chosen in the form, as is seen once they
    /// are read, so nothing of it is left to save. It may still be off.
    fn say_devices_kept(&mut self) {
        let (press, on) = self.save_again();
        if !on.is_empty() {
            self.set_error(format!("{SAVED_STILL_PAUSED} {press}{on}."), true);
            return;
        }
        self.clear_error();
        let enabled = self.selected.as_ref().is_some_and(|saved| saved.enabled);
        let saved = if enabled { "Saved." } else { SAVED_PAUSED };
        self.notice = Some(saved.into());
    }

    /// `goes_on` if saving again leaves the devices as they were.
    fn say_devices_unsaved(&mut self, why: Option<&str>, goes_on: bool) {
        let (press, on) = self.save_again();
        let new = self.draft.as_ref().is_some_and(|draft| draft.devices.new);
        let here = host().map(shown_line);
        let devices = match (goes_on, new) {
            (false, _) => String::new(),
            (true, true) => format!(" for {} only", here.as_deref().unwrap_or("this computer")),
            (true, false) if on.is_empty() => " to keep the devices it had".into(),
            (true, false) => " with the devices it had".into(),
        };
        let mut error = format!("{DEVICES_UNSAVED} {press}{on}{devices}.");
        if let Some(why) = why {
            error.push('\n');
            error.push_str(&seen_from(
                here.as_deref(),
                crate::design::failure_cause(why),
            ));
        }
        self.set_error(error, true);
    }

    pub(super) fn devices_chosen(
        &mut self,
        sequence: u64,
        result: Result<(), String>,
    ) -> Option<Effect> {
        if !matches!(self.pending, Some((expected, Pending::ChooseDevices)) if expected == sequence)
        {
            return None;
        }
        self.pending = None;
        if let Err(why) = result {
            self.say_devices_unsaved(Some(&why), false);
            return None;
        }
        let form = self.draft.take();
        if let Some(id) = self.selected.as_ref().map(|saved| saved.id) {
            self.forget_answers(id);
        }
        self.saved(form).or_else(|| {
            let id = self.selected.as_ref()?.id;
            self.request(
                Pending::History { append: false },
                super::Request::History {
                    id: Some(id),
                    before: None,
                    limit: PAGE,
                },
            )
        })
    }
}

#[cfg(test)]
mod tests;
