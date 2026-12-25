//! This version has gone on for its first minute in the place of another, so
//! from now on it is the one that starts.

use crate::{
    install::{Install, Result, Tree},
    supervisor::Line,
};
use std::{sync::Arc, thread, time::Duration};

/// How long after a try that didn't work, such as on a full disk.
const TRY_AGAIN: Duration = Duration::from_secs(30);

/// Selects the running version, at once or as soon as that works. Until then
/// the one from before is what starts, which can use all that this one saves.
/// A program outside an installation has nothing to select. `line` hears when
/// nothing is left to do.
pub(super) fn stays(line: &Arc<Line>) {
    let (install, tree) = match Install::of_running() {
        Ok(found) => found,
        Err(error) => {
            tracing::info!(%error, "this version stays, and nothing else is to start it");
            line.selected();
            return;
        }
    };
    let before = selected(&install);
    let Err(error) = keep(&install, &tree) else {
        tracing::info!(version = tree.version(), "this version stays");
        line.selected();
        return;
    };
    tracing::warn!(%error, "this version stays, but another is still what starts; trying again");
    let line = Arc::clone(line);
    let trying = thread::Builder::new()
        .name("cagents-kept".into())
        .spawn(move || {
            loop {
                thread::sleep(TRY_AGAIN);
                // Somebody may have chosen another one meanwhile.
                let now = selected(&install);
                if now != before && now.as_deref() != Some(tree.name()) {
                    line.selected();
                    return;
                }
                if keep(&install, &tree).is_ok() {
                    line.selected();
                    tracing::info!(version = tree.version(), "this version is what starts now");
                    return;
                }
            }
        });
    if let Err(error) = trying {
        tracing::warn!(%error, "another version stays what starts");
    }
}

fn keep(install: &Install, tree: &Tree) -> Result<()> {
    install.keep(&install.lock()?, tree)
}

fn selected(install: &Install) -> Option<String> {
    install.current().ok().map(|tree| tree.name().to_owned())
}
