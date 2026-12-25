//! Which version starts next, and which one if that cannot run.
//!
//! `current` names a version that has worked on this computer for a while. A
//! new one is started by its path and changes nothing here until it has been
//! healthy for a minute, so whatever starts after a crash or a power cut in
//! between is the version from before it, and going back needs no undoing.

use crate::{
    Install, Lock, Result, Tree,
    layout::{CURRENT, NEXT, PREVIOUS, has_programs},
};

impl Install {
    /// Selects the running version `tree`, which has proven itself. The one
    /// selected before it becomes [`Install::previous`], unless it is one
    /// that did not work here, or `tree` is the one from before it. Cut off
    /// anywhere, it can be done again.
    pub fn keep(&self, lock: &Lock, tree: &Tree) -> Result<()> {
        self.check(lock)?;
        self.owns(tree)?;
        has_programs(tree.root())?;
        let state = self.read_state()?;
        if !self.leads_to(CURRENT, tree) {
            // What waits was tried out together with the one before.
            self.remove(NEXT)?;
            // After going back, the version that was left is no way back, and
            // naming it first would leave no link to `tree` for a moment. The
            // one before may also have a damaged list, or be gone.
            if !self.leads_to(PREVIOUS, tree)
                && let Ok(Some(before)) = self.link(CURRENT)
                && let Ok(before) = self.tree(&before)
                && has_programs(before.root()).is_ok()
                && !state.has_failed(before.name())
            {
                self.point(PREVIOUS, &before)?;
                // The way back is on disk before the way forward.
                self.sync()?;
            }
            self.point(CURRENT, tree)?;
        }
        if self.leads_to(PREVIOUS, tree) {
            self.sync()?;
            self.remove(PREVIOUS)?;
        }
        self.sync()?;
        // It may have failed before, on a day the disk was full.
        self.update_state(lock, |state| state.worked(tree))?;
        Ok(())
    }

    /// Selects `tree` before it has run, with no way back: the first
    /// installation, a version somebody chose by hand, and the step away from
    /// versions that cannot use what this one leaves.
    pub fn select(&self, lock: &Lock, tree: &Tree) -> Result<()> {
        self.check(lock)?;
        self.owns(tree)?;
        tree.complete()?;
        if !self.leads_to(CURRENT, tree) {
            self.leave_current(lock)?;
            self.point(CURRENT, tree)?;
        }
        self.sync()?;
        self.update_state(lock, |state| state.worked(tree))?;
        Ok(())
    }

    /// Comes before pointing `current` at a version that has not run, also
    /// for whoever does that without [`Install::select`]. What waits was tried
    /// out together with the version that is left, and that one may be older
    /// than what runs, or unable to follow it.
    pub fn leave_current(&self, lock: &Lock) -> Result<()> {
        self.check(lock)?;
        self.remove(NEXT)?;
        self.remove(PREVIOUS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Wanted, Withdrawn, cut, layout::tests::Fixture};
    use std::fs;

    fn versions(install: &Install) -> (String, Option<String>) {
        let version = |tree: Tree| tree.version().to_owned();
        (
            version(install.current().unwrap()),
            install.previous().unwrap().map(version),
        )
    }

    fn are(current: &str, previous: Option<&str>) -> (String, Option<String>) {
        (current.into(), previous.map(Into::into))
    }

    #[test]
    fn a_version_that_was_healthy_is_kept_with_the_one_before_it() {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21", "0.2.22"]);
        let (install, lock) = (&fixture.install, fixture.lock());
        let before = |tree: usize| {
            let before = install.before(&trees[tree]).unwrap();
            before.map(|tree| tree.version().to_owned())
        };
        assert_eq!(before(0), None);
        for tree in [1, 2] {
            install.set_next(&lock, Some(&trees[tree])).unwrap();
            let older = Some(trees[tree - 1].version().to_owned());
            assert_eq!(before(tree), older);
            for _ in 0..2 {
                install.keep(&lock, &trees[tree]).unwrap();
                assert!(install.next().unwrap().is_none());
                assert_eq!(before(tree), older);
            }
        }
        assert_eq!(versions(install), are("0.2.22", Some("0.2.21")));
        // One that waits for the version that is selected goes on waiting.
        install.set_next(&lock, Some(&trees[0])).unwrap();
        install.keep(&lock, &trees[2]).unwrap();
        assert!(install.next().unwrap().is_some());
        // With another one it was not tried out. And whoever goes back to a
        // version does not come forward again when that one cannot run.
        install.keep(&lock, &trees[1]).unwrap();
        assert!(install.next().unwrap().is_none());
        assert_eq!(versions(install), are("0.2.21", None));
    }

    #[test]
    fn a_version_that_was_taken_back_is_still_a_way_back() {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21", "0.2.22"]);
        let (install, lock) = (&fixture.install, fixture.lock());
        install.keep(&lock, &trees[1]).unwrap();
        install
            .update_state(&lock, |state| {
                state.withdrawn = vec![Withdrawn {
                    version: "0.2.21".into(),
                    reason: "it is slow".into(),
                    go_back: false,
                }];
            })
            .unwrap();
        assert!(install.state().refuses(trees[1].name(), "0.2.21"));
        for _ in 0..2 {
            let before = install.before(&trees[2]).unwrap().unwrap();
            assert_eq!(before.version(), "0.2.21");
            install.keep(&lock, &trees[2]).unwrap();
        }
        assert_eq!(versions(install), are("0.2.22", Some("0.2.21")));
    }

    #[test]
    fn a_damaged_link_is_replaced() {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21"]);
        let (install, lock) = (&fixture.install, fixture.lock());
        let damage = |link: &str| {
            let path = install.prefix().join(link);
            let _ = fs::remove_file(&path);
            std::os::unix::fs::symlink("elsewhere", path).unwrap();
        };
        damage(CURRENT);
        assert!(install.current().is_err());
        install.keep(&lock, &trees[0]).unwrap();
        assert_eq!(versions(install), are("0.2.20", None));
        damage(PREVIOUS);
        install.keep(&lock, &trees[1]).unwrap();
        assert_eq!(versions(install), are("0.2.21", Some("0.2.20")));
        damage(CURRENT);
        install.select(&lock, &trees[0]).unwrap();
        assert_eq!(versions(install), are("0.2.20", None));
    }

    #[test]
    fn a_version_that_failed_is_no_way_back() {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21", "0.2.22"]);
        let (install, lock) = (&fixture.install, fixture.lock());
        install.keep(&lock, &trees[1]).unwrap();
        // Somebody goes back, or the new version could not start one day.
        install
            .refuse(&lock, &trees[1], "you went back to 0.2.20", None)
            .unwrap();
        install.keep(&lock, &trees[0]).unwrap();
        assert_eq!(versions(install), are("0.2.20", None));
        assert!(install.state().refuses(trees[1].name(), "0.2.21"));
        // Then somebody asks for it again, and now it works.
        install.keep(&lock, &trees[1]).unwrap();
        assert_eq!(versions(install), are("0.2.21", Some("0.2.20")));
        assert!(install.state().failed.is_empty());
        // The older one that works stays the way back.
        install.refuse(&lock, &trees[1], "it died", None).unwrap();
        // But the new one was not tried out together with it.
        assert!(install.before(&trees[2]).unwrap().is_none());
        install.keep(&lock, &trees[2]).unwrap();
        assert_eq!(versions(install), are("0.2.22", Some("0.2.20")));
        // One that is gone cannot be kept, nor be a way back.
        fs::remove_dir_all(trees[2].root()).unwrap();
        assert!(install.keep(&lock, &trees[2]).is_err());
        install.keep(&lock, &trees[1]).unwrap();
        assert_eq!(versions(install), are("0.2.21", Some("0.2.20")));
    }

    #[test]
    fn a_version_chosen_for_good_has_no_way_back() {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21", "0.2.22"]);
        let (install, lock) = (&fixture.install, fixture.lock());
        install.keep(&lock, &trees[1]).unwrap();
        install.set_next(&lock, Some(&trees[2])).unwrap();
        install.select(&lock, &trees[1]).unwrap();
        assert_eq!(versions(install), are("0.2.21", Some("0.2.20")));
        // Also one that somebody went back from.
        let refuse = install.refuse(&lock, &trees[2], "you went back", None);
        refuse.unwrap();
        install.set_next(&lock, Some(&trees[0])).unwrap();
        install
            .update_state(&lock, |state| {
                state.wanted = Some(Wanted {
                    version: "0.2.22".into(),
                    ..Wanted::default()
                });
            })
            .unwrap();
        install.select(&lock, &trees[2]).unwrap();
        assert_eq!(versions(install), are("0.2.22", None));
        assert!(install.state().failed.is_empty());
        assert_eq!(install.state().wanted, None);
        assert!(install.next().unwrap().is_none());
    }

    #[test]
    fn cut_off_anywhere_it_can_be_done_again() {
        // Forward, and back to a version that is still the way back, which
        // may also have started because the other could not.
        for (back, refused) in [(false, false), (true, true), (true, false)] {
            for changes in 0.. {
                let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21"]);
                let (install, lock) = (&fixture.install, fixture.lock());
                let to = if back {
                    install.keep(&lock, &trees[1]).unwrap();
                    if refused {
                        install.refuse(&lock, &trees[1], "it died", None).unwrap();
                    }
                    &trees[0]
                } else {
                    install.set_next(&lock, Some(&trees[1])).unwrap();
                    &trees[1]
                };
                cut::after(changes);
                let kept = install.keep(&lock, to);
                let stopped = cut::never();
                assert_eq!(kept.is_err(), stopped);
                // Both work here, whichever it is.
                let (current, previous) = versions(install);
                assert!(current == to.version() || kept.is_err());
                install.current().unwrap().complete().unwrap();
                // The older one can be started at any time.
                assert!(current == "0.2.20" || previous.as_deref() == Some("0.2.20"));
                install.keep(&lock, to).unwrap();
                let expected = if back {
                    are("0.2.20", None)
                } else {
                    are("0.2.21", Some("0.2.20"))
                };
                assert_eq!(versions(install), expected);
                assert!(install.next().unwrap().is_none());
                assert_eq!(install.state().failed.len(), usize::from(refused));
                if !stopped {
                    assert!(changes > 2, "nothing was cut off");
                    break;
                }
            }
        }
    }
}
