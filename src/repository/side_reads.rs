//! Git reads a snapshot runs beside its own thread.
//!
//! What runs beside all the threads taking snapshots shares one small budget,
//! whichever worktree it reads: when many worktrees change at once, each
//! would otherwise start several processes.
use cagents_repository::github::CheckPermits;
use std::{
    sync::LazyLock,
    thread::{Builder, Scope, ScopedJoinHandle},
};

/// Enough for one snapshot to read all it starts from at once.
pub(super) const SIDE_READS: usize = 4;

pub(super) static PERMITS: LazyLock<CheckPermits> = LazyLock::new(|| CheckPermits::new(SIDE_READS));

/// A read that began on a thread of its own, or is left to the thread that
/// wants its answer.
pub(super) enum SideRead<'scope, 'env, T, F> {
    Begun(ScopedJoinHandle<'scope, T>),
    Left(&'env F),
}

impl<'scope, 'env, T, F> SideRead<'scope, 'env, T, F>
where
    T: Send + 'scope,
    F: Fn() -> T + Sync,
{
    /// Begins `read` if one of `permits` is free and the system allows one
    /// more thread. Never waits for either.
    pub(super) fn begin(
        scope: &'scope Scope<'scope, 'env>,
        permits: Option<&'static CheckPermits>,
        read: &'env F,
    ) -> Self {
        permits
            .and_then(CheckPermits::try_acquire)
            .and_then(|permit| {
                Builder::new()
                    .name("cagents-git-read".into())
                    .spawn_scoped(scope, move || {
                        let _permit = permit;
                        read()
                    })
                    .ok()
            })
            .map_or(Self::Left(read), Self::Begun)
    }

    pub(super) fn has_begun(&self) -> bool {
        matches!(self, Self::Begun(_))
    }

    pub(super) fn finish(self) -> T {
        match self {
            Self::Begun(thread) => thread
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            Self::Left(read) => read(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::{current, scope};

    #[test]
    fn a_read_without_a_permit_is_left_to_whoever_wants_it() {
        static ONE: LazyLock<CheckPermits> = LazyLock::new(|| CheckPermits::new(1));
        let here = current().id();
        let read = || current().id();
        for _ in 0..2 {
            scope(|scope| {
                let held = ONE.try_acquire().unwrap();
                let left = SideRead::begin(scope, Some(&*ONE), &read);
                assert!(!left.has_begun());
                assert_eq!(left.finish(), here);
                drop(held);
                assert!(!SideRead::begin(scope, None, &read).has_begun());

                // The read gives its permit back once it ends.
                let begun = SideRead::begin(scope, Some(&*ONE), &read);
                assert!(begun.has_begun());
                assert_ne!(begun.finish(), here);
            });
        }
    }
}
