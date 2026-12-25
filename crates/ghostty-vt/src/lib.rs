//! A safe layer over [libghostty-vt](https://lib.ghostty.org/vt/), covering
//! what cagents' terminal host uses: the terminal, its render state, the
//! formatter, and key, mouse, focus and paste encoding.
//!
//! The library is built from the pinned release by `ghostty-vt-sys`; its raw
//! bindings are re-exported as [`ffi`] for anything this layer leaves out.
#![warn(missing_docs)]

// Track the compilation in this checkout; see docs/development.md.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

pub use ghostty_vt_sys as ffi;

mod copy;
pub mod error;
pub mod fmt;
pub mod focus;
pub mod key;
pub mod mouse;
pub mod paste;
pub mod render;
pub mod screen;
pub mod selection;
pub mod style;
pub mod terminal;

pub use error::Error;
pub use render::RenderState;
pub use terminal::{Options as TerminalOptions, Terminal};
