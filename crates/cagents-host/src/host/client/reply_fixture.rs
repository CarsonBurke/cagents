//! One-shot daemon replies for native evidence.

use std::{
    fs,
    path::{Path, PathBuf},
};

const DROP_RUN_NOW: &str = "drop-automation-run-now-reply";
#[cfg(feature = "development")]
const DELAY_OPEN_PANE: &str = "delay-automation-open-pane-reply";
#[cfg(feature = "development")]
const REFUSE_CLEAR_SCROLLBACK: &str = "refuse-clear-scrollback";

const CACHE_READ_REFUSALS: [(&str, &str); 2] = [
    (
        "refuse-chat-cache-read-hidden",
        crate::chat::failure::cache_read::HIDDEN,
    ),
    (
        "refuse-chat-cache-read-attachment-changed",
        crate::chat::failure::cache_read::ATTACHMENT_CHANGED,
    ),
];

fn regular_file(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.is_file())
}

fn armed_marker(fixture: &Path, home: &Path, runtime: &Path, name: &str) -> Option<PathBuf> {
    let task = fixture.parent()?;
    let marker = fixture.join(name);
    (regular_file(&marker)
        && fixture.file_name().is_some_and(|name| name == "fixture")
        && home == fixture.join("home")
        && runtime == task.join("rt")
        && fixture
            .canonicalize()
            .is_ok_and(|resolved| resolved == fixture)
        && home.canonicalize().is_ok_and(|resolved| resolved == home)
        && runtime
            .canonicalize()
            .is_ok_and(|resolved| resolved == runtime)
        && regular_file(&task.join(".native-evidence"))
        && regular_file(&task.join(".cagents-fixture-root")))
    .then_some(marker)
}

fn claim(marker: &Path) -> bool {
    // Unlink is the claim: concurrent requests can consume the marker once.
    fs::remove_file(marker).is_ok()
}

fn take_cache_read_refusal(marker: impl Fn(&str) -> Option<PathBuf>) -> Option<&'static str> {
    CACHE_READ_REFUSALS.into_iter().find_map(|(name, reason)| {
        marker(name)
            .is_some_and(|marker| claim(&marker))
            .then_some(reason)
    })
}

#[cfg(feature = "development")]
fn fixture_marker(name: &str) -> Option<PathBuf> {
    let fixture = std::env::var_os("CAGENTS_EVIDENCE_FIXTURE")?;
    let home = std::env::var_os("HOME")?;
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    armed_marker(
        Path::new(&fixture),
        Path::new(&home),
        Path::new(&runtime),
        name,
    )
}

#[cfg(feature = "development")]
pub(super) fn refuse_clear_scrollback() -> bool {
    fixture_marker(REFUSE_CLEAR_SCROLLBACK).is_some_and(|marker| claim(&marker))
}

#[cfg(feature = "development")]
pub(in crate::host) fn refuse_chat_cache_read() -> Option<&'static str> {
    take_cache_read_refusal(fixture_marker)
}

#[cfg(feature = "development")]
fn claim_ui_reply(name: &str, peer: impl FnOnce() -> Option<u32>) -> bool {
    let Some(marker) = fixture_marker(name) else {
        return false;
    };
    let ui_name = crate::companion::Product::Ui.file_name();
    peer().is_some_and(|pid| {
        crate::process::program_of(pid)
            .is_ok_and(|(exe, _)| exe.file_name() == Some(ui_name.as_os_str()))
    }) && claim(&marker)
}

#[cfg(feature = "development")]
pub(super) fn drop_run_now_reply(peer_pid: u32) -> bool {
    if !claim_ui_reply(DROP_RUN_NOW, || Some(peer_pid)) {
        return false;
    }
    tracing::info!("native-evidence dropped a RunNow reply");
    true
}

#[cfg(feature = "development")]
pub(super) fn delay_open_pane_reply(peer: impl FnOnce() -> Option<u32>) {
    if claim_ui_reply(DELAY_OPEN_PANE, peer) {
        tracing::info!("native-evidence delaying an automation pane open reply");
        std::thread::sleep(std::time::Duration::from_secs(4));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_marked_native_task_can_arm_one_drop() {
        let directory = tempfile::tempdir().unwrap();
        let task = directory.path().canonicalize().unwrap();
        let fixture = task.join("fixture");
        let home = fixture.join("home");
        let runtime = task.join("rt");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir(&runtime).unwrap();
        let marker = fixture.join(DROP_RUN_NOW);
        fs::write(&marker, []).unwrap();

        assert!(armed_marker(&fixture, &home, &runtime, DROP_RUN_NOW).is_none());
        fs::write(task.join(".native-evidence"), []).unwrap();
        fs::write(task.join(".cagents-fixture-root"), []).unwrap();
        assert!(armed_marker(&fixture, &task, &runtime, DROP_RUN_NOW).is_none());
        assert!(armed_marker(&fixture, &home, &task, DROP_RUN_NOW).is_none());
        assert_eq!(
            armed_marker(&fixture, &home, &runtime, DROP_RUN_NOW),
            Some(marker.clone())
        );
        assert!(claim(&marker));
        assert!(!claim(&marker));

        std::os::unix::fs::symlink(task.join(".native-evidence"), &marker).unwrap();
        assert!(armed_marker(&fixture, &home, &runtime, DROP_RUN_NOW).is_none());
    }

    #[test]
    fn cache_read_refusal_markers_each_refuse_one_read() {
        use crate::chat::failure::cache_read;

        let directory = tempfile::tempdir().unwrap();
        let task = directory.path().canonicalize().unwrap();
        let fixture = task.join("fixture");
        let home = fixture.join("home");
        let runtime = task.join("rt");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir(&runtime).unwrap();
        fs::write(task.join(".native-evidence"), []).unwrap();
        fs::write(task.join(".cagents-fixture-root"), []).unwrap();

        let refusal =
            || take_cache_read_refusal(|name| armed_marker(&fixture, &home, &runtime, name));
        assert_eq!(refusal(), None);
        for (name, expected) in [
            ("refuse-chat-cache-read-hidden", cache_read::HIDDEN),
            (
                "refuse-chat-cache-read-attachment-changed",
                cache_read::ATTACHMENT_CHANGED,
            ),
        ] {
            let marker = fixture.join(name);
            fs::write(&marker, []).unwrap();
            assert_eq!(refusal(), Some(expected));
            assert!(!marker.exists());
            assert_eq!(refusal(), None);
        }
    }
}
