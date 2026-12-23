//! Client-side attachment, reconnect, and terminal presentation.

const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

mod hosted;
mod projection;
#[cfg(feature = "ui")]
mod surface;

#[cfg(all(any(test, feature = "test-support"), feature = "host"))]
#[doc(hidden)]
pub use hosted::RetainedPresentationFixture;
pub use hosted::{
    HostedTerminalHandle, InputOutcome, ScrollbackClearUpdates, TerminalCommandRefusal,
};
pub use projection::{SnapshotApplyError, apply_snapshot};
#[cfg(feature = "ui")]
pub use surface::{PendingInput, TerminalSurface};

cagents::test_binary_setup!();
