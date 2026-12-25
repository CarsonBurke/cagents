//! Encoding key presses for the program in the terminal.

use std::{mem::MaybeUninit, ptr::NonNull};

use crate::{
    error::{Error, Result, from_result, from_result_with_len, infallible},
    ffi,
    terminal::Terminal,
};

/// Encodes key events the way the terminal's modes ask for: legacy
/// sequences, xterm's modifyOtherKeys or the Kitty keyboard protocol.
#[derive(Debug)]
pub struct Encoder(NonNull<ffi::KeyEncoderImpl>);

impl Encoder {
    /// An encoder with the default options.
    pub fn new() -> Result<Self> {
        let mut raw = std::ptr::null_mut();
        // SAFETY: a null allocator selects the library's default.
        from_result(unsafe { ffi::ghostty_key_encoder_new(std::ptr::null(), &raw mut raw) })?;
        NonNull::new(raw).map(Self).ok_or(Error::OutOfMemory)
    }

    /// Takes the encoding options from the terminal's current modes.
    pub fn set_options_from_terminal(&mut self, terminal: &Terminal<'_>) -> &mut Self {
        // SAFETY: both handles are live.
        infallible(unsafe {
            ffi::ghostty_key_encoder_set_from_terminal(self.0.as_ptr(), terminal.as_raw())
        });
        self
    }

    /// Whether an event's Alt is Alt in a library built for macOS, which
    /// otherwise takes it for an Option that went into the text. Elsewhere it
    /// always is. Taking the options from a terminal resets this to false.
    pub fn set_option_as_alt(&mut self, is_alt: bool) -> &mut Self {
        let value = if is_alt {
            ffi::OptionAsAlt::TRUE
        } else {
            ffi::OptionAsAlt::FALSE
        };
        // SAFETY: the encoder is live, and the option takes an `OptionAsAlt`,
        // which is only read during the call.
        infallible(unsafe {
            ffi::ghostty_key_encoder_set(
                self.0.as_ptr(),
                ffi::KeyEncoderOption::MACOS_OPTION_AS_ALT,
                (&raw const value).cast(),
            )
        });
        self
    }

    /// Appends the event's encoding to `out`, growing it when it is short.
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
            ffi::ghostty_key_encoder_encode(
                self.0.as_ptr(),
                event.inner.as_ptr(),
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
        unsafe { ffi::ghostty_key_encoder_free(self.0.as_ptr()) }
    }
}

/// A key press, repeat or release.
#[derive(Debug)]
pub struct Event {
    inner: NonNull<ffi::KeyEventImpl>,
    /// The text the event borrows into the library, kept alive with it.
    text: Option<String>,
}

impl Event {
    /// A press of no key.
    pub fn new() -> Result<Self> {
        let mut raw = std::ptr::null_mut();
        // SAFETY: a null allocator selects the library's default.
        from_result(unsafe { ffi::ghostty_key_event_new(std::ptr::null(), &raw mut raw) })?;
        Ok(Self {
            inner: NonNull::new(raw).ok_or(Error::OutOfMemory)?,
            text: None,
        })
    }

    /// Whether the key went down, repeated or came up.
    pub fn set_action(&mut self, action: Action) -> &mut Self {
        let action = match action {
            Action::Press => ffi::KeyAction::PRESS,
            Action::Release => ffi::KeyAction::RELEASE,
            Action::Repeat => ffi::KeyAction::REPEAT,
        };
        // SAFETY: the event is live.
        infallible(unsafe { ffi::ghostty_key_event_set_action(self.inner.as_ptr(), action) });
        self
    }

    /// The physical key.
    pub fn set_key(&mut self, key: Key) -> &mut Self {
        // SAFETY: the event is live, and `Key`'s values are the library's.
        infallible(unsafe {
            ffi::ghostty_key_event_set_key(self.inner.as_ptr(), key as ffi::Key::Type)
        });
        self
    }

    /// The modifiers held.
    pub fn set_mods(&mut self, mods: Mods) -> &mut Self {
        // SAFETY: the event is live.
        infallible(unsafe { ffi::ghostty_key_event_set_mods(self.inner.as_ptr(), mods.bits()) });
        self
    }

    /// The modifiers held that went into the key's text, which are then no
    /// chord with it. A key without text ignores them.
    pub fn set_consumed_mods(&mut self, mods: Mods) -> &mut Self {
        // SAFETY: the event is live.
        infallible(unsafe {
            ffi::ghostty_key_event_set_consumed_mods(self.inner.as_ptr(), mods.bits())
        });
        self
    }

    /// The text the key produced, if any.
    pub fn set_utf8<S: Into<String>>(&mut self, text: Option<S>) -> &mut Self {
        self.text = text.map(Into::into);
        let text = self.text.as_deref().map_or(
            ffi::String {
                ptr: std::ptr::null(),
                len: 0,
            },
            Into::into,
        );
        // SAFETY: the event borrows the text, which `self.text` keeps alive
        // and unchanged until it is replaced here or the event is dropped.
        infallible(unsafe { ffi::ghostty_key_event_set_utf8(self.inner.as_ptr(), text) });
        self
    }

    /// The character the key produces without modifiers.
    pub fn set_unshifted_codepoint(&mut self, codepoint: char) -> &mut Self {
        // SAFETY: the event is live.
        infallible(unsafe {
            ffi::ghostty_key_event_set_unshifted_codepoint(self.inner.as_ptr(), codepoint.into())
        });
        self
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the event is live and dropped once.
        unsafe { ffi::ghostty_key_event_free(self.inner.as_ptr()) }
    }
}

/// What happened to the key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(missing_docs, reason = "self-explanatory")]
pub enum Action {
    Press,
    Release,
    Repeat,
}

/// A physical key, named by the W3C UI Events `code` of its US layout key.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[expect(missing_docs, reason = "the UI Events codes")]
pub enum Key {
    Unidentified = ffi::Key::UNIDENTIFIED,
    Backquote = ffi::Key::BACKQUOTE,
    Backslash = ffi::Key::BACKSLASH,
    BracketLeft = ffi::Key::BRACKET_LEFT,
    BracketRight = ffi::Key::BRACKET_RIGHT,
    Comma = ffi::Key::COMMA,
    Digit0 = ffi::Key::DIGIT_0,
    Digit1 = ffi::Key::DIGIT_1,
    Digit2 = ffi::Key::DIGIT_2,
    Digit3 = ffi::Key::DIGIT_3,
    Digit4 = ffi::Key::DIGIT_4,
    Digit5 = ffi::Key::DIGIT_5,
    Digit6 = ffi::Key::DIGIT_6,
    Digit7 = ffi::Key::DIGIT_7,
    Digit8 = ffi::Key::DIGIT_8,
    Digit9 = ffi::Key::DIGIT_9,
    Equal = ffi::Key::EQUAL,
    IntlBackslash = ffi::Key::INTL_BACKSLASH,
    IntlRo = ffi::Key::INTL_RO,
    IntlYen = ffi::Key::INTL_YEN,
    A = ffi::Key::A,
    B = ffi::Key::B,
    C = ffi::Key::C,
    D = ffi::Key::D,
    E = ffi::Key::E,
    F = ffi::Key::F,
    G = ffi::Key::G,
    H = ffi::Key::H,
    I = ffi::Key::I,
    J = ffi::Key::J,
    K = ffi::Key::K,
    L = ffi::Key::L,
    M = ffi::Key::M,
    N = ffi::Key::N,
    O = ffi::Key::O,
    P = ffi::Key::P,
    Q = ffi::Key::Q,
    R = ffi::Key::R,
    S = ffi::Key::S,
    T = ffi::Key::T,
    U = ffi::Key::U,
    V = ffi::Key::V,
    W = ffi::Key::W,
    X = ffi::Key::X,
    Y = ffi::Key::Y,
    Z = ffi::Key::Z,
    Minus = ffi::Key::MINUS,
    Period = ffi::Key::PERIOD,
    Quote = ffi::Key::QUOTE,
    Semicolon = ffi::Key::SEMICOLON,
    Slash = ffi::Key::SLASH,
    AltLeft = ffi::Key::ALT_LEFT,
    AltRight = ffi::Key::ALT_RIGHT,
    Backspace = ffi::Key::BACKSPACE,
    CapsLock = ffi::Key::CAPS_LOCK,
    ContextMenu = ffi::Key::CONTEXT_MENU,
    ControlLeft = ffi::Key::CONTROL_LEFT,
    ControlRight = ffi::Key::CONTROL_RIGHT,
    Enter = ffi::Key::ENTER,
    MetaLeft = ffi::Key::META_LEFT,
    MetaRight = ffi::Key::META_RIGHT,
    ShiftLeft = ffi::Key::SHIFT_LEFT,
    ShiftRight = ffi::Key::SHIFT_RIGHT,
    Space = ffi::Key::SPACE,
    Tab = ffi::Key::TAB,
    Convert = ffi::Key::CONVERT,
    KanaMode = ffi::Key::KANA_MODE,
    NonConvert = ffi::Key::NON_CONVERT,
    Delete = ffi::Key::DELETE,
    End = ffi::Key::END,
    Help = ffi::Key::HELP,
    Home = ffi::Key::HOME,
    Insert = ffi::Key::INSERT,
    PageDown = ffi::Key::PAGE_DOWN,
    PageUp = ffi::Key::PAGE_UP,
    ArrowDown = ffi::Key::ARROW_DOWN,
    ArrowLeft = ffi::Key::ARROW_LEFT,
    ArrowRight = ffi::Key::ARROW_RIGHT,
    ArrowUp = ffi::Key::ARROW_UP,
    NumLock = ffi::Key::NUM_LOCK,
    Numpad0 = ffi::Key::NUMPAD_0,
    Numpad1 = ffi::Key::NUMPAD_1,
    Numpad2 = ffi::Key::NUMPAD_2,
    Numpad3 = ffi::Key::NUMPAD_3,
    Numpad4 = ffi::Key::NUMPAD_4,
    Numpad5 = ffi::Key::NUMPAD_5,
    Numpad6 = ffi::Key::NUMPAD_6,
    Numpad7 = ffi::Key::NUMPAD_7,
    Numpad8 = ffi::Key::NUMPAD_8,
    Numpad9 = ffi::Key::NUMPAD_9,
    NumpadAdd = ffi::Key::NUMPAD_ADD,
    NumpadBackspace = ffi::Key::NUMPAD_BACKSPACE,
    NumpadClear = ffi::Key::NUMPAD_CLEAR,
    NumpadClearEntry = ffi::Key::NUMPAD_CLEAR_ENTRY,
    NumpadComma = ffi::Key::NUMPAD_COMMA,
    NumpadDecimal = ffi::Key::NUMPAD_DECIMAL,
    NumpadDivide = ffi::Key::NUMPAD_DIVIDE,
    NumpadEnter = ffi::Key::NUMPAD_ENTER,
    NumpadEqual = ffi::Key::NUMPAD_EQUAL,
    NumpadMemoryAdd = ffi::Key::NUMPAD_MEMORY_ADD,
    NumpadMemoryClear = ffi::Key::NUMPAD_MEMORY_CLEAR,
    NumpadMemoryRecall = ffi::Key::NUMPAD_MEMORY_RECALL,
    NumpadMemoryStore = ffi::Key::NUMPAD_MEMORY_STORE,
    NumpadMemorySubtract = ffi::Key::NUMPAD_MEMORY_SUBTRACT,
    NumpadMultiply = ffi::Key::NUMPAD_MULTIPLY,
    NumpadParenLeft = ffi::Key::NUMPAD_PAREN_LEFT,
    NumpadParenRight = ffi::Key::NUMPAD_PAREN_RIGHT,
    NumpadSubtract = ffi::Key::NUMPAD_SUBTRACT,
    NumpadSeparator = ffi::Key::NUMPAD_SEPARATOR,
    NumpadUp = ffi::Key::NUMPAD_UP,
    NumpadDown = ffi::Key::NUMPAD_DOWN,
    NumpadRight = ffi::Key::NUMPAD_RIGHT,
    NumpadLeft = ffi::Key::NUMPAD_LEFT,
    NumpadBegin = ffi::Key::NUMPAD_BEGIN,
    NumpadHome = ffi::Key::NUMPAD_HOME,
    NumpadEnd = ffi::Key::NUMPAD_END,
    NumpadInsert = ffi::Key::NUMPAD_INSERT,
    NumpadDelete = ffi::Key::NUMPAD_DELETE,
    NumpadPageUp = ffi::Key::NUMPAD_PAGE_UP,
    NumpadPageDown = ffi::Key::NUMPAD_PAGE_DOWN,
    Escape = ffi::Key::ESCAPE,
    F1 = ffi::Key::F1,
    F2 = ffi::Key::F2,
    F3 = ffi::Key::F3,
    F4 = ffi::Key::F4,
    F5 = ffi::Key::F5,
    F6 = ffi::Key::F6,
    F7 = ffi::Key::F7,
    F8 = ffi::Key::F8,
    F9 = ffi::Key::F9,
    F10 = ffi::Key::F10,
    F11 = ffi::Key::F11,
    F12 = ffi::Key::F12,
    F13 = ffi::Key::F13,
    F14 = ffi::Key::F14,
    F15 = ffi::Key::F15,
    F16 = ffi::Key::F16,
    F17 = ffi::Key::F17,
    F18 = ffi::Key::F18,
    F19 = ffi::Key::F19,
    F20 = ffi::Key::F20,
    F21 = ffi::Key::F21,
    F22 = ffi::Key::F22,
    F23 = ffi::Key::F23,
    F24 = ffi::Key::F24,
    F25 = ffi::Key::F25,
    Fn = ffi::Key::FN,
    FnLock = ffi::Key::FN_LOCK,
    PrintScreen = ffi::Key::PRINT_SCREEN,
    ScrollLock = ffi::Key::SCROLL_LOCK,
    Pause = ffi::Key::PAUSE,
    BrowserBack = ffi::Key::BROWSER_BACK,
    BrowserFavorites = ffi::Key::BROWSER_FAVORITES,
    BrowserForward = ffi::Key::BROWSER_FORWARD,
    BrowserHome = ffi::Key::BROWSER_HOME,
    BrowserRefresh = ffi::Key::BROWSER_REFRESH,
    BrowserSearch = ffi::Key::BROWSER_SEARCH,
    BrowserStop = ffi::Key::BROWSER_STOP,
    Eject = ffi::Key::EJECT,
    LaunchApp1 = ffi::Key::LAUNCH_APP_1,
    LaunchApp2 = ffi::Key::LAUNCH_APP_2,
    LaunchMail = ffi::Key::LAUNCH_MAIL,
    MediaPlayPause = ffi::Key::MEDIA_PLAY_PAUSE,
    MediaSelect = ffi::Key::MEDIA_SELECT,
    MediaStop = ffi::Key::MEDIA_STOP,
    MediaTrackNext = ffi::Key::MEDIA_TRACK_NEXT,
    MediaTrackPrevious = ffi::Key::MEDIA_TRACK_PREVIOUS,
    Power = ffi::Key::POWER,
    Sleep = ffi::Key::SLEEP,
    AudioVolumeDown = ffi::Key::AUDIO_VOLUME_DOWN,
    AudioVolumeMute = ffi::Key::AUDIO_VOLUME_MUTE,
    AudioVolumeUp = ffi::Key::AUDIO_VOLUME_UP,
    WakeUp = ffi::Key::WAKE_UP,
    Copy = ffi::Key::COPY,
    Cut = ffi::Key::CUT,
    Paste = ffi::Key::PASTE,
}

bitflags::bitflags! {
    /// Modifier keys.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Mods: u16 {
        /// Shift.
        const SHIFT = ffi::MODS_SHIFT;
        /// Alt or Option.
        const ALT = ffi::MODS_ALT;
        /// Control.
        const CTRL = ffi::MODS_CTRL;
        /// Super, Command or the Windows key.
        const SUPER = ffi::MODS_SUPER;
        /// Caps Lock is on.
        const CAPS_LOCK = ffi::MODS_CAPS_LOCK;
        /// Num Lock is on.
        const NUM_LOCK = ffi::MODS_NUM_LOCK;
        /// The right Shift, rather than the left.
        const SHIFT_SIDE = ffi::MODS_SHIFT_SIDE;
        /// The right Alt, rather than the left.
        const ALT_SIDE = ffi::MODS_ALT_SIDE;
        /// The right Control, rather than the left.
        const CTRL_SIDE = ffi::MODS_CTRL_SIDE;
        /// The right Super, rather than the left.
        const SUPER_SIDE = ffi::MODS_SUPER_SIDE;
    }

    /// The Kitty keyboard protocol's progressive enhancements.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct KittyKeyFlags: u8 {
        /// Disambiguate escape codes.
        const DISAMBIGUATE = ffi::KITTY_KEY_DISAMBIGUATE;
        /// Report repeats and releases.
        const REPORT_EVENTS = ffi::KITTY_KEY_REPORT_EVENTS;
        /// Report the shifted and base-layout keys.
        const REPORT_ALTERNATES = ffi::KITTY_KEY_REPORT_ALTERNATES;
        /// Report every key as an escape code.
        const REPORT_ALL = ffi::KITTY_KEY_REPORT_ALL;
        /// Report the text a key produces.
        const REPORT_ASSOCIATED = ffi::KITTY_KEY_REPORT_ASSOCIATED;
    }
}
