//! Encoding mouse input for programs that track the mouse.

use std::{mem::MaybeUninit, ptr::NonNull};

use crate::{
    error::{Error, Result, from_result, from_result_with_len, infallible},
    ffi::{self, MouseEncoderOption as Opt},
    key,
    terminal::Terminal,
};

#[doc(inline)]
pub use ffi::MousePosition as Position;

/// Encodes mouse events in the tracking mode and format the terminal's
/// program asked for.
#[derive(Debug)]
pub struct Encoder(NonNull<ffi::MouseEncoderImpl>);

impl Encoder {
    /// An encoder with the default options.
    pub fn new() -> Result<Self> {
        let mut raw = std::ptr::null_mut();
        // SAFETY: a null allocator selects the library's default.
        from_result(unsafe { ffi::ghostty_mouse_encoder_new(std::ptr::null(), &raw mut raw) })?;
        NonNull::new(raw).map(Self).ok_or(Error::OutOfMemory)
    }

    fn set<T>(&mut self, option: ffi::MouseEncoderOption::Type, value: &T) -> &mut Self {
        // SAFETY: each option is passed the type its documentation names.
        infallible(unsafe {
            ffi::ghostty_mouse_encoder_set(
                self.0.as_ptr(),
                option,
                std::ptr::from_ref(value).cast(),
            )
        });
        self
    }

    /// Takes the tracking mode and format from the terminal's current modes.
    pub fn set_options_from_terminal(&mut self, terminal: &Terminal<'_>) -> &mut Self {
        // SAFETY: both handles are live.
        infallible(unsafe {
            ffi::ghostty_mouse_encoder_set_from_terminal(self.0.as_ptr(), terminal.as_raw())
        });
        self
    }

    /// The screen and cell sizes that turn positions into cells.
    pub fn set_size(&mut self, size: EncoderSize) -> &mut Self {
        let size = ffi::MouseEncoderSize {
            size: std::mem::size_of::<ffi::MouseEncoderSize>(),
            screen_width: size.screen_width,
            screen_height: size.screen_height,
            cell_width: size.cell_width,
            cell_height: size.cell_height,
            padding_top: size.padding_top,
            padding_bottom: size.padding_bottom,
            padding_right: size.padding_right,
            padding_left: size.padding_left,
        };
        self.set(Opt::SIZE, &size)
    }

    /// Whether a button is held, which makes motion a drag.
    pub fn set_any_button_pressed(&mut self, pressed: bool) -> &mut Self {
        self.set(Opt::ANY_BUTTON_PRESSED, &pressed)
    }

    /// Appends the event's encoding to `out`, growing it when it is short.
    /// Events the tracking mode does not report append nothing.
    pub fn encode_to_vec(&mut self, event: &Event, out: &mut Vec<u8>) -> Result<()> {
        let written = match self.encode_into(event, out.spare_capacity_mut()) {
            Err(Error::OutOfSpace { required }) => {
                out.reserve(required);
                self.encode_into(event, out.spare_capacity_mut())
            }
            result => result,
        }?;
        // SAFETY: the encoder initialized `written` bytes of the spare capacity.
        unsafe { out.set_len(out.len() + written) };
        Ok(())
    }

    fn encode_into(&mut self, event: &Event, buf: &mut [MaybeUninit<u8>]) -> Result<usize> {
        let mut written = 0;
        // SAFETY: `buf` is writable for its length.
        let result = unsafe {
            ffi::ghostty_mouse_encoder_encode(
                self.0.as_ptr(),
                event.0.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &raw mut written,
            )
        };
        from_result_with_len(result, written)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: the encoder is live and dropped once.
        unsafe { ffi::ghostty_mouse_encoder_free(self.0.as_ptr()) }
    }
}

/// A mouse button press, release or motion.
#[derive(Debug)]
pub struct Event(NonNull<ffi::MouseEventImpl>);

impl Event {
    /// A press of no button at the origin.
    pub fn new() -> Result<Self> {
        let mut raw = std::ptr::null_mut();
        // SAFETY: a null allocator selects the library's default.
        from_result(unsafe { ffi::ghostty_mouse_event_new(std::ptr::null(), &raw mut raw) })?;
        NonNull::new(raw).map(Self).ok_or(Error::OutOfMemory)
    }

    /// What the mouse did.
    pub fn set_action(&mut self, action: Action) -> &mut Self {
        let action = match action {
            Action::Press => ffi::MouseAction::PRESS,
            Action::Release => ffi::MouseAction::RELEASE,
            Action::Motion => ffi::MouseAction::MOTION,
        };
        // SAFETY: the event is live.
        infallible(unsafe { ffi::ghostty_mouse_event_set_action(self.0.as_ptr(), action) });
        self
    }

    /// The button, or none for motion with no button held.
    pub fn set_button(&mut self, button: Option<Button>) -> &mut Self {
        // SAFETY: the event is live, and `Button`'s values are the library's.
        infallible(unsafe {
            match button {
                Some(button) => ffi::ghostty_mouse_event_set_button(
                    self.0.as_ptr(),
                    button as ffi::MouseButton::Type,
                ),
                None => ffi::ghostty_mouse_event_clear_button(self.0.as_ptr()),
            }
        });
        self
    }

    /// The modifiers held.
    pub fn set_mods(&mut self, mods: key::Mods) -> &mut Self {
        // SAFETY: the event is live.
        infallible(unsafe { ffi::ghostty_mouse_event_set_mods(self.0.as_ptr(), mods.bits()) });
        self
    }

    /// Where the pointer is, in pixels from the screen's top left.
    pub fn set_position(&mut self, position: Position) -> &mut Self {
        // SAFETY: the event is live.
        infallible(unsafe { ffi::ghostty_mouse_event_set_position(self.0.as_ptr(), position) });
        self
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the event is live and dropped once.
        unsafe { ffi::ghostty_mouse_event_free(self.0.as_ptr()) }
    }
}

/// The sizes that turn pixel positions into cells, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(missing_docs, reason = "self-explanatory")]
pub struct EncoderSize {
    pub screen_width: u32,
    pub screen_height: u32,
    pub cell_width: u32,
    pub cell_height: u32,
    pub padding_top: u32,
    pub padding_bottom: u32,
    pub padding_right: u32,
    pub padding_left: u32,
}

/// What the mouse did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(missing_docs, reason = "self-explanatory")]
pub enum Action {
    Press,
    Release,
    Motion,
}

/// A mouse button. Four to seven are the wheel's directions.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(missing_docs, reason = "self-explanatory")]
pub enum Button {
    Unknown = ffi::MouseButton::UNKNOWN,
    Left = ffi::MouseButton::LEFT,
    Right = ffi::MouseButton::RIGHT,
    Middle = ffi::MouseButton::MIDDLE,
    Four = ffi::MouseButton::FOUR,
    Five = ffi::MouseButton::FIVE,
    Six = ffi::MouseButton::SIX,
    Seven = ffi::MouseButton::SEVEN,
    Eight = ffi::MouseButton::EIGHT,
    Nine = ffi::MouseButton::NINE,
    Ten = ffi::MouseButton::TEN,
    Eleven = ffi::MouseButton::ELEVEN,
}
