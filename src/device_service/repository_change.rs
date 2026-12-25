//! A change to a device's checkout that the window asking for it can cancel.
//!
//! [`Operation::Repository`](super::Operation::Repository) runs Git to its
//! end, whatever becomes of the window. A commit, push, pull or fetch can wait
//! minutes for a hook or the network, so the window names each one it starts
//! and can have the device stop it by that name, on a connection of its own.
//! So can checking a pull request out into a worktree that exists already, and
//! fetching one for a review that is then left.
//!
//! The name is a random one that no reply or log repeats, so only the window
//! that started a change can cancel it. A connection that ends cancels
//! nothing: the change goes on, as it does when the window closes.
//!
//! [`Request`] and [`Reply`] cross the wire as JSON inside
//! [`RepositoryChange`](crate::terminal_ipc::named::RepositoryChange).

#[cfg(feature = "ui")]
mod window;
#[cfg(feature = "ui")]
pub use window::*;

use crate::repository::{ExistingPrCheckoutPlan, VerifiedPrCheckout};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use uuid::Uuid;

/// How long a window waits for a device to fetch a pull request for review:
/// [`REVIEW_FETCH_LIMIT`](crate::repository::REVIEW_FETCH_LIMIT), and time for
/// what goes before and after it.
pub const REVIEW_FETCH_WITHIN: Duration = Duration::from_secs(270);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Carries out `request`, a [`RepositoryRequest`] as JSON that is
    /// [`stoppable`], and answers once it has ended.
    ///
    /// [`RepositoryRequest`]: crate::repository::RepositoryRequest
    /// [`stoppable`]: crate::repository::RepositoryRequest::stoppable
    Run { operation: Uuid, request: String },
    /// Checks a pull request out as `plan` was confirmed, and answers once
    /// that has ended. Stopping it leaves the checkout as it was, unless it had
    /// already begun to change it: then it runs to its end.
    CheckOut {
        operation: Uuid,
        plan: Box<ExistingPrCheckoutPlan>,
    },
    /// Stops `operation`, or keeps it from starting if it has yet to arrive.
    /// Answered at once; what became of the change is told where it was asked
    /// for.
    Cancel { operation: Uuid },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    /// A [`RepositoryReply`](crate::repository::RepositoryReply) as JSON.
    Answered(String),
    CheckedOut(Box<VerifiedPrCheckout>),
    Cancel(Cancel),
}

/// What a [`Request::Cancel`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Cancel {
    Stopping,
    /// It has ended already, or has yet to arrive.
    NotRunning,
}

impl Request {
    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| error.to_string())
    }

    pub fn decode(request: &str) -> Result<Self, String> {
        serde_json::from_str(request).map_err(|error| error.to_string())
    }
}

impl Reply {
    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| error.to_string())
    }

    pub fn decode(reply: &str) -> Result<Self, String> {
        serde_json::from_str(reply).map_err(|error| error.to_string())
    }
}
