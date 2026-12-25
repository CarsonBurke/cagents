//! Whether a Mac's Option key is Alt in a terminal, or types the keyboard
//! layout's further characters.
//!
//! cagents: the rule is Ghostty's default (`Layout.mapAppleId` and
//! `detectOptionAsAlt` in its `src/input/keyboard.zig`), and ABC. A US layout
//! has only symbols such as `∫` behind Option, and a terminal's user means
//! Alt+B. Many other layouts have `{`, `[`, `|` and `@` there, which can be
//! typed no other way.

use std::sync::atomic::{AtomicBool, Ordering};

static IS_ALT: AtomicBool = AtomicBool::new(false);

/// Whether Option is Alt on the layout macOS names `layout`. On one that could
/// not be read it types its character.
///
/// Ghostty leaves out ABC, so Option+B types `∫` there. Other projects' key
/// maps, VS Code's among them, give ABC the same keys as U.S., so Option is Alt
/// on it too. That has not been checked on a Mac. Identifiers are compared
/// whole: `ABC-AZERTY` and `ABC-QWERTZ` are other layouts, and ABC Extended,
/// `USExtended`, is for typing accents with Option.
pub fn is_alt_on(layout: Option<&str>) -> bool {
    matches!(
        layout,
        Some(
            "com.apple.keylayout.US"
                | "com.apple.keylayout.USInternational"
                | "com.apple.keylayout.ABC"
        )
    )
}

/// Whether the key iced reports as Alt is Alt in a terminal. Only a Mac's
/// Option can be anything else.
pub fn is_alt() -> bool {
    !cfg!(target_os = "macos") || IS_ALT.load(Ordering::Relaxed)
}

/// Reads the keyboard's layout anew. The shell does so as Option goes down and
/// as a window gains the keyboard, so a layout chosen meanwhile counts for the
/// next key without a read for each.
#[cfg(target_os = "macos")]
pub(crate) fn read_layout() {
    IS_ALT.store(
        is_alt_on(text_input::layout().as_deref()),
        Ordering::Relaxed,
    );
}

#[cfg(target_os = "macos")]
mod text_input {
    use std::ffi::{CStr, c_char, c_void};

    /// `kCFStringEncodingUTF8` from `<CoreFoundation/CFString.h>`.
    const UTF8: u32 = 0x0800_0100;

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        static kTISPropertyInputSourceID: *const c_void;
        fn TISCopyCurrentKeyboardLayoutInputSource() -> *const c_void;
        fn TISGetInputSourceProperty(
            source: *const c_void,
            property: *const c_void,
        ) -> *const c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringGetCString(
            string: *const c_void,
            buffer: *mut c_char,
            size: isize,
            encoding: u32,
        ) -> u8;
        fn CFRelease(object: *const c_void);
    }

    /// The identifier of the keyboard's layout, such as
    /// `com.apple.keylayout.German`. Text input sources belong to the main
    /// thread, which runs the event loop.
    pub(super) fn layout() -> Option<String> {
        // Ghostty's bound. A longer identifier is neither of those it knows.
        let mut name = [0_u8; 256];
        // SAFETY: called on the main thread. The source is null or owned here
        // until it is released. Its identifier is a CFString the source owns,
        // read before that into a buffer of the size given.
        let read = unsafe {
            let source = TISCopyCurrentKeyboardLayoutInputSource();
            if source.is_null() {
                return None;
            }
            let identifier =
                TISGetInputSourceProperty(source, kTISPropertyInputSourceID);
            let read = !identifier.is_null()
                && CFStringGetCString(
                    identifier,
                    name.as_mut_ptr().cast(),
                    name.len() as isize,
                    UTF8,
                ) != 0;
            CFRelease(source);
            read
        };
        if !read {
            return None;
        }
        let name = CStr::from_bytes_until_nul(&name).ok()?;
        name.to_str().ok().map(str::to_owned)
    }
}
