//! Device worktree removal preflight and removal bound to the inspected
//! checkout and Git registration.
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{fs_safety::FileRevision, terminal_ipc::capabilities::Capability};

/// The exact checkout directory and Git registration inspected during
/// preflight and required again when the confirmed removal starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutIdentity {
    /// Canonical path of the checkout directory `<root>/.worktrees/<name>`.
    pub checkout_path: PathBuf,
    /// Device and inode of the checkout directory.
    pub checkout_device: u64,
    pub checkout_inode: u64,
    /// Exact revision of the checkout's `.git` gitfile.
    pub gitfile: FileRevision,
    /// Canonical path of the repository's Git common directory.
    pub common_dir: PathBuf,
    /// Device and inode of the repository's Git common directory.
    pub common_device: u64,
    pub common_inode: u64,
    /// Canonical path of the worktree's Git administrative directory.
    pub admin_dir: PathBuf,
    /// Device and inode of the worktree's Git administrative directory.
    pub admin_device: u64,
    pub admin_inode: u64,
    /// Exact revision of `<admin_dir>/gitdir`.
    pub admin_gitdir: FileRevision,
}

/// Named capability request for bound device worktree removal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Inspect whether `name` under `root` can be removed without changing
    /// anything, returning its [`CheckoutIdentity`] when it can.
    Check { root: PathBuf, name: String },
    /// Remove `name` under `root` only if its checkout and Git registration
    /// still match `expected`.
    Remove {
        root: PathBuf,
        name: String,
        expected: CheckoutIdentity,
        close_sessions: bool,
    },
}

impl crate::terminal_ipc::named::Operation for Request {
    const CAPABILITY: Capability = Capability::DeviceWorktreeRemoval;
    type Reply = Reply;
}

/// Named capability reply for bound device worktree removal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Checked(CheckOutcome),
    Removed,
}

/// What a bound preflight found for the requested worktree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckOutcome {
    Removable(CheckoutIdentity),
    Refused(String),
}

/// Client-side preflight result across current and older device daemons.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckResult {
    /// Removable; `Some(identity)` when the device supports bound removal,
    /// `None` when an older device answered the legacy preflight.
    Removable(Option<CheckoutIdentity>),
    /// Refused with a reader-facing explanation.
    Refused(String),
}
