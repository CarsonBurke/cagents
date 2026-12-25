//! Pointers, keyboards, touch, clipboards and input methods: where each of them stands, so
//! that whoever gets the window can take it over and be told.

use std::{
    collections::BTreeSet,
    fs::File,
    hash::{DefaultHasher, Hasher},
    os::{fd::OwnedFd, unix::fs::FileExt},
};

use crate::{
    protocol::{Interface as I, event as ev, request as rq},
    proxy::{Proxy, Up},
    wire::Message,
};

/// Where a device is. Numbers are the compositor's.
#[derive(Clone, Copy, Debug)]
struct Focus {
    surface: u32,
    serial: u32,
    at: [u32; 2],
}

#[derive(Debug)]
pub(crate) struct Device {
    face: I,
    /// The seat's global.
    pub seat: u32,
    /// What the keymap says, as one number.
    pub generation: u64,
    /// What another program has copied.
    pub selection: Option<u32>,
    /// How many commits of an input method were those of earlier owners.
    pub base: u32,
    commits: u32,
    focus: Option<Focus>,
    /// Buttons, keys or fingers that are down.
    pressed: BTreeSet<u32>,
    keymap: Option<Message>,
    repeat: Option<Message>,
    modifiers: Option<Message>,
    /// What is being dragged over the window; 0 for something without a content.
    drag: Option<u32>,
    preedit: bool,
    composing: bool,
}

impl Device {
    fn new(face: I, seat: u32) -> Self {
        Self {
            face,
            seat,
            generation: 0,
            selection: None,
            base: 0,
            commits: 0,
            focus: None,
            pressed: BTreeSet::new(),
            keymap: None,
            repeat: None,
            modifiers: None,
            drag: None,
            preedit: false,
            composing: false,
        }
    }

    /// Whether nothing is under way that only the present owner can finish. A key that is
    /// held isn't: a new owner is told which are down.
    pub fn quiet(&self) -> bool {
        let held = matches!(self.face, I::WlPointer | I::WlTouch) && !self.pressed.is_empty();
        !held && self.drag.is_none() && !self.composing
    }

    /// The keymap and how fast keys repeat, said to a program's keyboard.
    pub fn keymap(&self, keyboard: u32) -> Vec<Message> {
        [&self.keymap, &self.repeat]
            .into_iter()
            .flatten()
            .filter_map(|message| message.again().ok())
            .map(|mut message| {
                message.object = keyboard;
                message
            })
            .collect()
    }

    pub fn forget(&mut self, object: u32) {
        if self.selection == Some(object) {
            self.selection = None;
        }
        if self.drag == Some(object) {
            self.drag = None;
        }
    }

    /// Notes an event. False: it ends or goes on with something the owner never heard of.
    fn hear(&mut self, message: &Message) -> bool {
        let word = |at: usize| message.words.get(at).copied().unwrap_or_default();
        match (self.face, message.opcode) {
            (I::WlPointer, ev::wl_pointer::enter) => {
                self.focus = Some(Focus {
                    surface: word(1),
                    serial: word(0),
                    at: [word(2), word(3)],
                });
            }
            (I::WlPointer, ev::wl_pointer::leave) => {
                self.pressed.clear();
                return self.focus.take().is_some();
            }
            // It was over a popup of the last owner, and is nowhere until it enters again.
            (
                I::WlPointer,
                ev::wl_pointer::motion | ev::wl_pointer::warp | ev::wl_pointer::button,
            ) if self.focus.is_none() => return false,
            (I::WlPointer, ev::wl_pointer::motion) => {
                if let Some(focus) = &mut self.focus {
                    focus.at = [word(1), word(2)];
                }
            }
            (I::WlPointer, ev::wl_pointer::warp) => {
                if let Some(focus) = &mut self.focus {
                    focus.at = [word(0), word(1)];
                }
            }
            (I::WlPointer, ev::wl_pointer::button) => {
                if word(3) == 0 {
                    return self.pressed.remove(&word(2));
                }
                self.pressed.insert(word(2));
            }

            (I::WlKeyboard, ev::wl_keyboard::keymap) => {
                self.keymap = message.again().ok();
                self.generation = message
                    .fds
                    .first()
                    .map_or(0, |fd| content(fd, word(1) as usize));
            }
            (I::WlKeyboard, ev::wl_keyboard::repeat_info) => self.repeat = message.again().ok(),
            (I::WlKeyboard, ev::wl_keyboard::modifiers) => self.modifiers = message.again().ok(),
            (I::WlKeyboard, ev::wl_keyboard::enter) => {
                self.focus = Some(Focus {
                    surface: word(1),
                    serial: word(0),
                    at: [0; 2],
                });
                let keys = message.words.get(3..).unwrap_or_default();
                self.pressed = keys.iter().copied().collect();
            }
            (I::WlKeyboard, ev::wl_keyboard::leave) => {
                self.pressed.clear();
                return self.focus.take().is_some();
            }
            (I::WlKeyboard, ev::wl_keyboard::key) => {
                if word(3) == 0 {
                    self.pressed.remove(&word(2));
                } else {
                    self.pressed.insert(word(2));
                }
            }

            (I::WlTouch, ev::wl_touch::down) => {
                self.pressed.insert(word(3));
            }
            (I::WlTouch, ev::wl_touch::up) => return self.pressed.remove(&word(2)),
            (I::WlTouch, ev::wl_touch::motion) => return self.pressed.contains(&word(1)),
            (I::WlTouch, ev::wl_touch::shape | ev::wl_touch::orientation) => {
                return self.pressed.contains(&word(0));
            }
            (I::WlTouch, ev::wl_touch::cancel) => self.pressed.clear(),

            (I::WlDataDevice, ev::wl_data_device::enter) => self.drag = Some(word(4)),
            (I::WlDataDevice, ev::wl_data_device::leave) => return self.drag.take().is_some(),
            (I::WlDataDevice, ev::wl_data_device::motion) => return self.drag.is_some(),
            (I::WlDataDevice, ev::wl_data_device::drop) => {
                // Over only when the program has read what was dropped.
                let known = self.drag.is_some();
                self.drag = self.drag.filter(|offer| *offer != 0);
                return known;
            }
            (I::WlDataDevice, ev::wl_data_device::selection)
            | (I::ZwpPrimarySelectionDeviceV1, ev::zwp_primary_selection_device_v1::selection) => {
                self.selection = Some(word(0)).filter(|offer| *offer != 0);
            }

            (I::ZwpTextInputV3, ev::zwp_text_input_v3::enter) => {
                self.focus = Some(Focus {
                    surface: word(0),
                    serial: 0,
                    at: [0; 2],
                });
            }
            (I::ZwpTextInputV3, ev::zwp_text_input_v3::leave) => {
                self.composing = false;
                return self.focus.take().is_some();
            }
            (I::ZwpTextInputV3, ev::zwp_text_input_v3::preedit_string) => {
                // Its length counts the final zero.
                self.preedit = word(0) > 1;
            }
            (I::ZwpTextInputV3, ev::zwp_text_input_v3::done) => {
                self.composing = std::mem::take(&mut self.preedit);
            }
            _ => {}
        }
        true
    }

    /// What a new owner has to hear, as if the compositor said it now. `offers` are the kinds
    /// of content of each offer, `keymap_known` whether it has read this keymap before.
    fn stand(
        &mut self,
        up: u32,
        window: Option<u32>,
        keymap_known: bool,
        offer: Option<&[String]>,
    ) -> Vec<Message> {
        // What was begun with the owner before isn't this one's to finish.
        if self.face != I::WlKeyboard {
            self.pressed.clear();
        }
        self.drag = None;
        self.composing = false;
        // A popup of the last owner is gone, and the compositor says where the pointer is now.
        self.focus = self.focus.filter(|focus| Some(focus.surface) == window);
        let mut say = Vec::new();
        match self.face {
            I::WlPointer => {
                if let Some(focus) = self.focus {
                    let enter = Message::new(up, ev::wl_pointer::enter);
                    say.push(enter.words(&[focus.serial, focus.surface]).words(&focus.at));
                    say.push(Message::new(up, ev::wl_pointer::frame));
                }
            }
            I::WlKeyboard => {
                if !keymap_known {
                    say.extend(self.keymap(up));
                }
                if let Some(focus) = self.focus {
                    let keys: Vec<u8> = self.pressed.iter().flat_map(|k| k.to_ne_bytes()).collect();
                    let enter = Message::new(up, ev::wl_keyboard::enter);
                    say.push(enter.words(&[focus.serial, focus.surface]).bytes(&keys));
                    say.extend(self.modifiers.as_ref().and_then(|m| m.again().ok()));
                }
            }
            I::WlDataDevice | I::ZwpPrimarySelectionDeviceV1 => {
                let (announce, kind, select) = if self.face == I::WlDataDevice {
                    (
                        ev::wl_data_device::data_offer,
                        ev::wl_data_offer::offer,
                        ev::wl_data_device::selection,
                    )
                } else {
                    (
                        ev::zwp_primary_selection_device_v1::data_offer,
                        ev::zwp_primary_selection_offer_v1::offer,
                        ev::zwp_primary_selection_device_v1::selection,
                    )
                };
                if let (Some(selection), Some(kinds)) = (self.selection, offer) {
                    say.push(Message::new(up, announce).word(selection));
                    say.extend(
                        kinds
                            .iter()
                            .map(|name| Message::new(selection, kind).text(name)),
                    );
                    say.push(Message::new(up, select).word(selection));
                }
            }
            I::ZwpTextInputV3 => {
                if let Some(focus) = self.focus {
                    let enter = Message::new(up, ev::zwp_text_input_v3::enter);
                    say.push(enter.word(focus.surface));
                }
            }
            _ => {}
        }
        say
    }
}

/// Two keymaps are the same if they say the same, whichever keyboard they came with.
fn content(fd: &OwnedFd, size: usize) -> u64 {
    let Ok(file) = fd.try_clone().map(File::from) else {
        return 0;
    };
    let mut bytes = vec![0; size.min(4 << 20)];
    let mut read = 0;
    while let Ok(count @ 1..) = file.read_at(&mut bytes[read..], read as u64) {
        read += count;
    }
    let mut hasher = DefaultHasher::new();
    hasher.write(&bytes[..read]);
    hasher.finish()
}

impl Proxy {
    /// Before a request concerning a device is passed on.
    pub(crate) fn note_device_request(
        &mut self,
        id: u32,
        face: I,
        up: Option<u32>,
        message: &Message,
    ) {
        let Some(up) = up else { return };
        let word = |at: usize| message.words.get(at).copied().unwrap_or_default();
        match (face, message.opcode) {
            (I::WlDataSource, rq::wl_data_source::offer)
            | (I::ZwpPrimarySelectionSourceV1, rq::zwp_primary_selection_source_v1::offer) => {
                if let Some(kind) = message.read_text(0) {
                    self.sources.offer(up, kind);
                }
            }
            (I::WlDataDevice, rq::wl_data_device::set_selection)
            | (
                I::ZwpPrimarySelectionDeviceV1,
                rq::zwp_primary_selection_device_v1::set_selection,
            ) => self.keep_selection(id, word(0)),
            (I::WlDataDevice, rq::wl_data_device::start_drag) => {
                if let Some(source) = self.up_of(id, word(0)) {
                    self.sources.drag(source);
                }
            }
            (I::ZwpTextInputV3, rq::zwp_text_input_v3::commit) => {
                if let Some(device) = self.devices.get_mut(&up) {
                    device.commits = device.commits.wrapping_add(1);
                }
            }
            _ => {}
        }
    }

    /// After an owner's request that made a device.
    pub(crate) fn note_new_device(&mut self, id: u32, face: I, message: (u32, u16, &[u32])) {
        let (object, opcode, words) = message;
        let word = |at: usize| words.get(at).copied().unwrap_or_default();
        let Some((kind, seat)) = made_device(face, opcode, object, word(1)) else {
            return;
        };
        if let (Some(up), Some(name)) = (self.up_of(id, word(0)), self.seat_name(id, seat)) {
            self.devices.insert(up, Device::new(kind, name));
        }
    }

    /// Notes where a device is now. False: nobody needs to hear this.
    pub(crate) fn track(&mut self, up: &Up, message: &Message) -> bool {
        let word = || message.words.first().copied().unwrap_or_default();
        match (up.face, message.opcode) {
            (I::WlDataDevice, ev::wl_data_device::data_offer)
            | (I::ZwpPrimarySelectionDeviceV1, ev::zwp_primary_selection_device_v1::data_offer) => {
                self.offers.insert(word(), Vec::new());
            }
            (I::WlDataOffer, ev::wl_data_offer::offer)
            | (I::ZwpPrimarySelectionOfferV1, ev::zwp_primary_selection_offer_v1::offer) => {
                if let Some(kinds) = self.offers.get_mut(&message.object) {
                    kinds.extend(message.read_text(0));
                }
            }
            (I::WlDataSource, ev::wl_data_source::cancelled)
            | (I::ZwpPrimarySelectionSourceV1, ev::zwp_primary_selection_source_v1::cancelled) => {
                self.sources.cancelled(message.object)
            }
            (I::WlDataSource, ev::wl_data_source::dnd_finished) => {
                self.sources.dropped(message.object);
            }
            _ => {
                if let Some(device) = self.devices.get_mut(&message.object) {
                    return device.hear(message);
                }
            }
        }
        true
    }

    /// An input method's object goes on with another owner: what the last one asked of it
    /// doesn't, and its commits aren't counted as this one's.
    pub(crate) fn renew(&mut self, up: u32) {
        if let Some(device) = self.devices.get_mut(&up)
            && device.face == I::ZwpTextInputV3
        {
            self.up
                .send(Message::new(up, rq::zwp_text_input_v3::disable));
            self.up
                .send(Message::new(up, rq::zwp_text_input_v3::commit));
            device.commits = device.commits.wrapping_add(1);
            device.base = device.commits;
        }
    }

    /// Tells the new owner of a device where it stands.
    pub(crate) fn introduce(&mut self, up: u32, known_keymap: Option<u64>) -> std::io::Result<()> {
        let window = self.window.as_ref().map(|window| window.surface);
        let Some(device) = self.devices.get_mut(&up) else {
            return Ok(());
        };
        let offer = device.selection.and_then(|offer| self.offers.get(&offer));
        let known = known_keymap == Some(device.generation);
        for message in device.stand(up, window, known, offer.map(Vec::as_slice)) {
            self.tell(message)?;
        }
        Ok(())
    }
}

/// The kind of device a request makes, and the program's object for the seat it is of.
pub(crate) fn made_device(face: I, opcode: u16, object: u32, second: u32) -> Option<(I, u32)> {
    Some(match (face, opcode) {
        (I::WlSeat, rq::wl_seat::get_pointer) => (I::WlPointer, object),
        (I::WlSeat, rq::wl_seat::get_keyboard) => (I::WlKeyboard, object),
        (I::WlSeat, rq::wl_seat::get_touch) => (I::WlTouch, object),
        (I::WlDataDeviceManager, rq::wl_data_device_manager::get_data_device) => {
            (I::WlDataDevice, second)
        }
        (
            I::ZwpPrimarySelectionDeviceManagerV1,
            rq::zwp_primary_selection_device_manager_v1::get_device,
        ) => (I::ZwpPrimarySelectionDeviceV1, second),
        (I::ZwpTextInputManagerV3, rq::zwp_text_input_manager_v3::get_text_input) => {
            (I::ZwpTextInputV3, second)
        }
        _ => return None,
    })
}
