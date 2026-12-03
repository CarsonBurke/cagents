//! What a Close may rely on to retire the shared pane of a terminal.
//!
//! It is shared with the daemon because a device window asks the device's
//! daemon to prove a terminal gone ([`crate::close_proof`]), and the daemon
//! reads the removal basis under the same authority the window holds.

use serde::{Deserialize, Serialize};

use super::views::{CapturedTerminalSource, TerminalRemovalBasis};

/// A basis read for this immutable gesture, never an unscoped inventory reply.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TerminalRemovalReceipt {
    pub basis: TerminalRemovalBasis,
    pub capture: Option<CapturedTerminalSource>,
}

impl From<TerminalRemovalBasis> for TerminalRemovalReceipt {
    fn from(basis: TerminalRemovalBasis) -> Self {
        Self {
            basis,
            capture: None,
        }
    }
}

// Derived on demand for one Close and used at once, so boxing would only add an allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum TerminalCleanupAuthority {
    Local,
    Shared {
        basis: Option<TerminalRemovalBasis>,
        capture: Option<CapturedTerminalSource>,
    },
}

impl TerminalCleanupAuthority {
    pub fn receipt(&self, basis: TerminalRemovalBasis) -> TerminalRemovalReceipt {
        TerminalRemovalReceipt {
            basis,
            capture: self.capture().cloned(),
        }
    }

    pub fn capture(&self) -> Option<&CapturedTerminalSource> {
        match self {
            Self::Shared { capture, .. } => capture.as_ref(),
            Self::Local => None,
        }
    }

    pub fn matches_source(&self, source: &crate::model::TerminalSession) -> bool {
        self.capture().is_none_or(|capture| {
            super::views::same_removal_source(
                &capture.before,
                &super::views::Pane {
                    kind: crate::model::CardKind::Terminal(source.clone()),
                    ..(*capture.before).clone()
                },
            )
        })
    }

    pub fn read_basis(
        &self,
        client: &mut crate::control::ControlClient,
        source: &crate::model::TerminalSession,
    ) -> Result<TerminalRemovalBasis, crate::control::ControlError> {
        if let Some(capture) = self.capture() {
            client.captured_terminal_removal_basis(capture.clone())
        } else {
            client.terminal_removal_basis(source.clone())
        }
    }

    pub fn worker(&self) -> Option<&TerminalRemovalBasis> {
        match self {
            Self::Shared {
                basis: Some(basis @ TerminalRemovalBasis::Worker { .. }),
                ..
            } => Some(basis),
            _ => None,
        }
    }

    /// Called only after read_basis validated the original canonical context.
    pub fn permits_resolved(&self, observed: &TerminalRemovalBasis) -> bool {
        matches!(
            self,
            Self::Shared {
                basis: None,
                capture: Some(_)
            }
        ) || self.permits(observed)
    }

    pub fn permits(&self, observed: &TerminalRemovalBasis) -> bool {
        match self {
            Self::Local => true,
            Self::Shared {
                basis: Some(expected),
                ..
            } => observed.follows_captured(Some(expected)),
            Self::Shared { basis: None, .. } => false,
        }
    }
}
