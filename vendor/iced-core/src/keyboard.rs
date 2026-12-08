//! Listen to keyboard events.
pub mod key;

mod event;
mod held;
mod location;
mod modifiers;

pub use event::Event;
pub use held::Held;
pub use key::Key;
pub use location::Location;
pub use modifiers::Modifiers;

/// The keyboard's printable base and Shift characters.
pub type Layout = std::sync::Arc<[LayoutKey]>;

/// The two ordinary levels of a physical key in a keyboard layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutKey {
    /// The physical identity of the key.
    pub physical: key::Physical,
    /// The printable character without modifiers.
    pub base: Option<char>,
    /// The printable character with Shift held.
    pub shifted: Option<char>,
}
