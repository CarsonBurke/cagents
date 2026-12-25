//! This version has gone on for its first minute in the place of another, so
//! from now on it is the one that starts.

use super::state::SharedHost;
use crate::{
    daemon::supervision::TRIAL_ENV,
    install::{Install, Result, Tree},
    supervisor::Line,
    terminal_ipc::StartupState,
};
use std::{
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

/// How long after a try that didn't work, such as on a full disk.
const TRY_AGAIN: Duration = Duration::from_secs(30);
/// How long a fallback service runs healthy before replacing a broken `current`.
const FALLBACK_TRIAL: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(250);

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

/// Started in place of `broken_name`, which could not run at all: once this
/// version (`previous`) has served healthily for a minute, refuses `broken_name`
/// and selects this version as `current` so the computer can update again.
pub(super) fn recover_from_broken_current(host: &SharedHost, broken_name: String) {
    let Ok((install, running)) = Install::of_running() else {
        return;
    };
    let matches_fallback = install
        .previous()
        .ok()
        .flatten()
        .is_some_and(|previous| previous.name() == running.name())
        && current_link_name(&install).as_deref() == Some(broken_name.as_str())
        && running.name() != broken_name;
    if !matches_fallback {
        return;
    }
    let host = Arc::clone(host);
    let spawned = thread::Builder::new()
        .name("cagents-kept-fallback".into())
        .spawn(move || {
            if !wait_until_healthy_for(fallback_trial(), POLL, || {
                (!host.is_shutting_down()).then(|| host.startup_state())
            }) {
                return;
            }
            let mut warned = false;
            loop {
                match replace_broken_current(&install, &running, &broken_name) {
                    Ok(true) => {
                        tracing::info!(
                            version = running.version(),
                            broken = broken_name,
                            "the selected version could not run, so this version is what starts now"
                        );
                        if let Some(next) = host.services().next_version() {
                            next.changed().notify();
                        }
                        return;
                    }
                    Ok(false) => return,
                    Err(error) => {
                        if !std::mem::replace(&mut warned, true) {
                            tracing::warn!(
                                %error,
                                broken = broken_name,
                                "could not replace the version that could not run; trying again"
                            );
                        }
                    }
                }
                let paused = Instant::now();
                while paused.elapsed() < TRY_AGAIN {
                    if host.is_shutting_down() {
                        return;
                    }
                    thread::sleep(POLL.min(TRY_AGAIN.saturating_sub(paused.elapsed())));
                }
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not watch fallback start to replace broken current");
    }
}

fn fallback_trial() -> Duration {
    std::env::var(TRIAL_ENV)
        .ok()
        .and_then(|seconds| seconds.parse().ok())
        .map_or(FALLBACK_TRIAL, Duration::from_secs)
}

/// Waits until `state()` reaches `StartupState::Ready` (returning `false` if
/// shutting down or `StartupState::Retained`), then requires `trial` of
/// continuous `Ready` service before returning `true`.
fn wait_until_healthy_for(
    trial: Duration,
    poll: Duration,
    mut state: impl FnMut() -> Option<StartupState>,
) -> bool {
    loop {
        match state() {
            Some(StartupState::Ready) => break,
            Some(StartupState::Restoring { .. }) => thread::sleep(poll),
            Some(StartupState::Retained { .. }) | None => return false,
        }
    }
    let ready_since = Instant::now();
    while ready_since.elapsed() < trial {
        match state() {
            Some(StartupState::Ready) => {
                thread::sleep(poll.min(trial.saturating_sub(ready_since.elapsed())));
            }
            _ => return false,
        }
    }
    matches!(state(), Some(StartupState::Ready))
}

fn replace_broken_current(install: &Install, running: &Tree, broken_name: &str) -> Result<bool> {
    let lock = install.lock()?;
    let Some(current_name) = current_link_name(install) else {
        return Ok(false);
    };
    let is_previous = install
        .previous()?
        .is_some_and(|previous| previous.name() == running.name());
    if current_name != broken_name || !is_previous || running.name() == broken_name {
        return Ok(false);
    }
    let broken_version = install
        .current()
        .ok()
        .map(|tree| tree.version().to_owned())
        .unwrap_or_else(|| crate::install::version_in(broken_name).to_owned());
    install.refuse_named(
        &lock,
        broken_name,
        &broken_version,
        "it could not start on this computer",
        None,
    )?;
    install.keep(&lock, running)?;
    Ok(true)
}

fn current_link_name(install: &Install) -> Option<String> {
    if let Ok(tree) = install.current() {
        return Some(tree.name().to_owned());
    }
    let target = std::fs::read_link(install.prefix().join("current")).ok()?;
    let name = target.strip_prefix("versions").ok()?.to_str()?;
    (!name.is_empty() && !name.contains('/')).then(|| name.to_owned())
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

    #[test]
    fn replaces_broken_current_with_previous_and_refuses_broken_version() {
        let (_dir, install, trees) = fixture(&["0.2.20", "0.2.21"]);
        install.keep(&install.lock().unwrap(), &trees[1]).unwrap();
        assert_eq!(install.current().unwrap().name(), "0.2.21");
        assert_eq!(install.previous().unwrap().unwrap().name(), "0.2.20");

        assert!(replace_broken_current(&install, &trees[0], "0.2.21").unwrap());
        assert_eq!(install.current().unwrap().name(), "0.2.20");
        assert!(install.previous().unwrap().is_none());
        assert!(install.state().refuses("0.2.21", "0.2.21"));
    }

    #[test]
    fn does_not_replace_current_when_running_is_not_previous_or_current_changed() {
        let (_dir, install, trees) = fixture(&["0.2.20", "0.2.21", "0.2.22"]);
        install.keep(&install.lock().unwrap(), &trees[1]).unwrap();
        // Hand-started tree that is not `previous` changes nothing.
        assert!(!replace_broken_current(&install, &trees[2], "0.2.21").unwrap());
        assert_eq!(install.current().unwrap().name(), "0.2.21");
        // Another version already became `current` meanwhile.
        assert!(!replace_broken_current(&install, &trees[0], "0.2.19").unwrap());
        assert_eq!(install.current().unwrap().name(), "0.2.21");
        assert!(install.state().failed.is_empty());
    }

    #[test]
    fn fallback_waits_for_ready_before_starting_healthy_timer() {
        let trial = Duration::from_millis(40);
        let poll = Duration::from_millis(10);
        let mut restoring_polls = 5;
        let mut ready_at = None;
        let ok = wait_until_healthy_for(trial, poll, || {
            if restoring_polls > 0 {
                restoring_polls -= 1;
                Some(StartupState::Restoring { awaiting: 1 })
            } else {
                ready_at.get_or_insert_with(Instant::now);
                Some(StartupState::Ready)
            }
        });
        assert!(ok);
        assert!(ready_at.unwrap().elapsed() >= trial);

        assert!(!wait_until_healthy_for(trial, poll, || {
            Some(StartupState::Retained {
                detail: "failed".into(),
            })
        }));

        let mut ready_polls = 2;
        assert!(!wait_until_healthy_for(trial, poll, || {
            if ready_polls > 0 {
                ready_polls -= 1;
                Some(StartupState::Ready)
            } else {
                None
            }
        }));
    }
}
