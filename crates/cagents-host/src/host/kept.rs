//! This version has gone on for its first minute in the place of another, so
//! from now on it is the one that starts.

use crate::{
    install::{Install, Result, Tree},
    supervisor::Line,
};
use std::{sync::Arc, thread, time::Duration};

/// How long after a try that didn't work, such as on a full disk.
const TRY_AGAIN: Duration = Duration::from_secs(30);

/// The version selected when this daemon began serving, so an independent
/// installation (`install.sh`) during the trial minute is not overwritten when
/// the trial ends.
pub(super) fn expected_before() -> Option<String> {
    let (install, _) = Install::of_running().ok()?;
    selected(&install)
}

/// Selects the running version, at once or as soon as that works, unless
/// something else already moved `current` away from `expected_before` while
/// this version was on trial. Until then the one from before is what starts,
/// which can use all that this one saves. A program outside an installation
/// has nothing to select. `line` hears when nothing is left to do.
pub(super) fn stays(line: &Arc<Line>, expected_before: Option<String>) {
    let (install, tree) = match Install::of_running() {
        Ok(found) => found,
        Err(error) => {
            tracing::info!(%error, "this version stays, and nothing else is to start it");
            line.selected();
            return;
        }
    };
    match keep_if_unchanged(&install, &tree, expected_before.as_deref()) {
        Ok(Kept::Selected) => {
            tracing::info!(version = tree.version(), "this version stays");
            line.selected();
            return;
        }
        Ok(Kept::ReplacedElsewhere) => {
            tracing::info!(
                version = tree.version(),
                "another version was selected meanwhile; leaving it selected"
            );
            line.selected();
            return;
        }
        Err(error) => {
            tracing::warn!(%error, "this version stays, but another is still what starts; trying again");
        }
    }
    let line = Arc::clone(line);
    let trying = thread::Builder::new()
        .name("cagents-kept".into())
        .spawn(move || {
            loop {
                thread::sleep(TRY_AGAIN);
                match keep_if_unchanged(&install, &tree, expected_before.as_deref()) {
                    Ok(Kept::Selected) => {
                        line.selected();
                        tracing::info!(version = tree.version(), "this version is what starts now");
                        return;
                    }
                    Ok(Kept::ReplacedElsewhere) => {
                        line.selected();
                        tracing::info!(
                            version = tree.version(),
                            "another version was selected meanwhile; leaving it selected"
                        );
                        return;
                    }
                    Err(_) => {}
                }
            }
        });
    if let Err(error) = trying {
        tracing::warn!(%error, "another version stays what starts");
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Kept {
    Selected,
    ReplacedElsewhere,
}

fn keep_if_unchanged(
    install: &Install,
    tree: &Tree,
    expected_before: Option<&str>,
) -> Result<Kept> {
    let lock = install.lock()?;
    let now = selected(install);
    if now
        .as_deref()
        .is_some_and(|current| current != tree.name() && Some(current) != expected_before)
    {
        return Ok(Kept::ReplacedElsewhere);
    }
    install.keep(&lock, tree)?;
    Ok(Kept::Selected)
}

fn selected(install: &Install) -> Option<String> {
    install.current().ok().map(|tree| tree.name().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    fn fixture(versions: &[&str]) -> (tempfile::TempDir, Install, Vec<Tree>) {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().join("install");
        fs::create_dir_all(prefix.join("versions")).unwrap();
        for private in [&prefix, &prefix.join("versions")] {
            fs::set_permissions(private, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(
            prefix.join(".cagents-install-root"),
            "cagents install root\n",
        )
        .unwrap();
        let install = Install::at(&prefix).unwrap();
        let trees: Vec<_> = versions
            .iter()
            .map(|version| {
                let bin = prefix.join("versions").join(version).join("bin");
                fs::create_dir_all(&bin).unwrap();
                for program in ["cagents", "cagentsd"] {
                    let path = bin.join(program);
                    fs::write(&path, "#!/bin/sh\n").unwrap();
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
                }
                install.tree(version).unwrap()
            })
            .collect();
        install.select(&install.lock().unwrap(), &trees[0]).unwrap();
        (dir, install, trees)
    }

    #[test]
    fn keeps_running_version_when_current_still_names_its_predecessor() {
        let (_dir, install, trees) = fixture(&["0.2.20", "0.2.21"]);
        let before = selected(&install);
        assert_eq!(
            keep_if_unchanged(&install, &trees[1], before.as_deref()).unwrap(),
            Kept::Selected
        );
        assert_eq!(install.current().unwrap().name(), "0.2.21");
        assert_eq!(install.previous().unwrap().unwrap().name(), "0.2.20");
    }

    #[test]
    fn does_not_overwrite_current_if_an_installer_moved_it_during_trial() {
        let (_dir, install, trees) = fixture(&["0.2.20", "0.2.21", "0.2.22"]);
        // Captured when 0.2.21 started its trial minute.
        let before = selected(&install);
        // An independent install.sh selected 0.2.22 during the trial minute.
        install.select(&install.lock().unwrap(), &trees[2]).unwrap();
        assert_eq!(
            keep_if_unchanged(&install, &trees[1], before.as_deref()).unwrap(),
            Kept::ReplacedElsewhere
        );
        assert_eq!(install.current().unwrap().name(), "0.2.22");
    }

    #[test]
    fn repairs_damaged_current_link_when_keeping() {
        let (_dir, install, trees) = fixture(&["0.2.20", "0.2.21"]);
        let before = selected(&install);
        let link = install.prefix().join("current");
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("elsewhere", &link).unwrap();
        assert_eq!(
            keep_if_unchanged(&install, &trees[1], before.as_deref()).unwrap(),
            Kept::Selected
        );
        assert_eq!(install.current().unwrap().name(), "0.2.21");
    }
}
