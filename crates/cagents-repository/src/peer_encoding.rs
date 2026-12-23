//! The encoding scope shared by Work and its application's IPC serializer.

use std::cell::Cell;

/// The first protocol whose pull requests say when and as whom GitHub was
/// read. A client before it is sent them without.
pub const PULL_REQUEST_READS: u16 = 263;

/// Omit the trailing read from older wire layouts.
pub fn before_pull_request_reads<T>(_: &T) -> bool {
    encoding_before(PULL_REQUEST_READS)
}

/// The first protocol whose conversation worktrees and board cards say how
/// their commit compares with their pull request's head, each side of it
/// unknown until Git has answered. A client before it is sent them without,
/// and marks nothing.
pub const WORKTREE_HEAD_COMPARISON: u16 = 288;

/// Omit the trailing head comparison from older wire layouts.
pub fn before_worktree_head_comparison<T>(_: &T) -> bool {
    encoding_before(WORKTREE_HEAD_COMPARISON)
}

/// The first protocol whose conversation lists carry the issues the
/// conversation named, which chats link as they link pull requests. A client
/// before it is sent the list without them, and links no issue.
pub const CONVERSATION_ISSUES: u16 = 289;

/// Omit the trailing issues from older wire layouts.
pub fn before_conversation_issues<T>(_: &T) -> bool {
    encoding_before(CONVERSATION_ISSUES)
}

/// The first protocol that marks a conversation's empty reference list as
/// authoritative once the transcript has been read.
pub const EMPTY_CONVERSATION_REFERENCES: u16 = 298;

/// The first protocol whose conversation pull request rows carry their
/// changed-file count from GitHub. A client before it is sent them without,
/// and falls back to open projects' pull request lists.
pub const CONVERSATION_PULL_REQUEST_FILES: u16 = 314;

/// Omit the trailing changed-file count from older wire layouts.
pub fn before_conversation_pull_request_files<T>(_: &T) -> bool {
    encoding_before(CONVERSATION_PULL_REQUEST_FILES)
}

/// The first protocol whose board cards say what their work is and how large:
/// a first commit's subject, a sentence about it and what it changes, and
/// whose pull requests say their size, when they were opened and whether they
/// merge without conflicts. A client before it is sent cards without, and
/// names work by its pull request or branch.
pub const WORK_DESCRIPTIONS: u16 = 322;

/// Omit the trailing descriptions from older wire layouts.
pub fn before_work_descriptions<T>(_: &T) -> bool {
    encoding_before(WORK_DESCRIPTIONS)
}

/// The first protocol whose reads of GitHub say when the checks were read. A
/// client before it is sent them without, and one that reads an older daemon
/// takes no pull request's checks for current.
pub const CHECK_READS: u16 = 327;

/// Omit the trailing time of the checks from older wire layouts.
pub fn before_check_reads<T>(_: &T) -> bool {
    encoding_before(CHECK_READS)
}

thread_local! {
    /// The older protocol this thread is encoding a message for.
    static ENCODING_FOR: Cell<Option<u16>> = const { Cell::new(None) };
}

/// Encodes for an older peer, or in the current format when `older` is absent.
pub fn encoding_for<R>(older: Option<u16>, encode: impl FnOnce() -> R) -> R {
    struct Restore(Option<u16>);
    impl Drop for Restore {
        fn drop(&mut self) {
            ENCODING_FOR.set(self.0);
        }
    }
    let _restore = Restore(ENCODING_FOR.replace(older));
    encode()
}

/// Whether the value being encoded goes to a client from before `protocol`.
#[inline]
pub fn encoding_before(protocol: u16) -> bool {
    ENCODING_FOR.get().is_some_and(|older| older < protocol)
}
