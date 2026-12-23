//! A development fixture that keeps the control gate held, so native evidence
//! can make a request meet a daemon that is really busy. A shutdown preflight
//! held in ordinary admission, as a slow ordinary request is, makes a must-win
//! request wait at the gate for its deadline and be refused there. Held
//! exclusively, as a long operation such as an update is, it makes even a new
//! connection's handshake wait.
//!
//! It is compiled only into debug builds, and acts only when `HOME` lies
//! inside a native-evidence task (an ancestor holds the task's `.native-evidence` marker) and holds the
//! [`MARKER`] file. A preflight that arrives while the marker exists holds
//! ordinary admission, or exclusive admission when the marker reads
//! `exclusive`, until the marker is removed, at most [`LIMIT`], then proceeds
//! as usual. Any other home, or a home without the marker, is unaffected.
//!
//! [`SWITCH_MARKER`] likewise has the gate held exclusively from the moment an
//! automatic account switch arrives, so evidence can show one that got through
//! to the daemon and is waiting there.
//!
//! [`PROJECT_OPEN_MARKER`] likewise holds a project open that the daemon has
//! already admitted, before the registry applies it, so evidence can withdraw
//! an open that is already on its way.
use super::control_gate::ControlGate;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// Created in the fixture's `HOME` to hold the next shutdown preflight.
pub(super) const MARKER: &str = ".cagents-fixture-hold-preflight";
/// The longest the gate stays held, so a forgotten marker cannot wedge the
/// fixture daemon.
const LIMIT: Duration = Duration::from_secs(120);
/// Created in the fixture's `HOME` to keep each automatic account switch
/// waiting at the gate.
pub(super) const SWITCH_MARKER: &str = ".cagents-fixture-hold-switch";
/// Created in the fixture's `HOME` to hold each admitted project open.
pub(super) const PROJECT_OPEN_MARKER: &str = ".cagents-fixture-hold-project-open";
const POLL: Duration = Duration::from_millis(100);

/// Holds admission at `gate` while the fixture in this daemon's `HOME` asks.
pub(super) fn hold_preflight(gate: &ControlGate) {
    if let Some(home) = std::env::var_os("HOME") {
        hold_preflight_in(gate, Path::new(&home));
    }
}

/// Holds `gate` on another thread, ahead of the automatic account switch that
/// calls this, while the fixture in this daemon's `HOME` asks.
pub(super) fn hold_from_switch(gate: &Arc<ControlGate>) {
    if let Some(home) = std::env::var_os("HOME") {
        hold_from_switch_in(gate, Path::new(&home));
    }
}

/// Holds an admitted project open, without holding the gate, while the
/// fixture in this daemon's `HOME` asks.
pub(super) fn hold_project_open() {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let Some(marker) = marker(Path::new(&home), PROJECT_OPEN_MARKER) else {
        return;
    };
    tracing::warn!(path = %marker.display(), "native-evidence fixture is holding an admitted project open");
    wait_while(&marker, Instant::now() + LIMIT);
}

fn hold_preflight_in(gate: &ControlGate, home: &Path) {
    let Some(marker) = marker(home, MARKER) else {
        return;
    };
    tracing::warn!(path = %marker.display(), "native-evidence fixture is holding a shutdown preflight in the control gate");
    hold(gate, &marker, Instant::now() + LIMIT);
}

fn hold_from_switch_in(gate: &Arc<ControlGate>, home: &Path) {
    let Some(marker) = marker(home, SWITCH_MARKER) else {
        return;
    };
    tracing::warn!(path = %marker.display(), "native-evidence fixture is holding the control gate from an account switch");
    let gate = Arc::clone(gate);
    let (held, holding) = mpsc::channel();
    std::thread::spawn(move || {
        let until = Instant::now() + LIMIT;
        let _exclusive = gate.exclusive_until(until);
        let _ = held.send(());
        wait_while(&marker, until);
    });
    // Queued behind another holder it keeps the switch waiting just as well.
    let _ = holding.recv_timeout(Duration::from_millis(500));
}

/// Holds admission at `gate` while `marker` exists, until `until`:
/// exclusive when the marker reads `exclusive`, otherwise ordinary.
fn hold(gate: &ControlGate, marker: &Path, until: Instant) {
    let wait = || wait_while(marker, until);
    if std::fs::read_to_string(marker).is_ok_and(|mode| mode.trim() == "exclusive") {
        let _exclusive = gate.exclusive_until(until);
        wait();
    } else {
        let _ordinary = gate.shared();
        wait();
    }
}

fn wait_while(marker: &Path, until: Instant) {
    while marker.is_file() && Instant::now() < until && !crate::daemon::termination_requested() {
        std::thread::sleep(POLL);
    }
}

/// The marker `name` that asks `home`'s daemon to hold, when `home` is inside
/// a native-evidence task and the marker is present.
fn marker(home: &Path, name: &str) -> Option<PathBuf> {
    let home = home.canonicalize().ok()?;
    let marker = home.join(name);
    (marker.is_file()
        && home
            .ancestors()
            .skip(1)
            .any(|path| path.join(".native-evidence").is_file()))
    .then_some(marker)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_preflight_makes_a_must_win_request_wait_out_its_deadline() {
        let home = tempfile::tempdir().unwrap();
        let marker = home.path().join(MARKER);
        std::fs::write(&marker, "").unwrap();
        let gate = ControlGate::default();
        std::thread::scope(|scope| {
            let held = scope.spawn(|| hold(&gate, &marker, Instant::now() + LIMIT));
            // Give the hold its admission before a must-win request queues.
            while gate.try_exclusive().is_some() {
                std::thread::yield_now();
            }
            let waited = Instant::now();
            assert!(
                gate.exclusive_until(Instant::now() + Duration::from_millis(300))
                    .is_none(),
                "refused at its deadline while the preflight is held"
            );
            assert!(waited.elapsed() >= Duration::from_millis(300));
            std::fs::remove_file(&marker).unwrap();
            held.join().unwrap();
        });
        assert!(
            gate.try_exclusive().is_some(),
            "removing the marker frees the gate"
        );
    }

    #[test]
    fn an_exclusive_hold_keeps_out_even_ordinary_requests() {
        let home = tempfile::tempdir().unwrap();
        let marker = home.path().join(MARKER);
        std::fs::write(&marker, "exclusive\n").unwrap();
        let gate = ControlGate::default();
        std::thread::scope(|scope| {
            let held = scope.spawn(|| hold(&gate, &marker, Instant::now() + LIMIT));
            while gate.try_shared().is_some() {
                std::thread::yield_now();
            }
            assert!(gate.try_shared().is_none(), "held exclusively");
            std::fs::remove_file(&marker).unwrap();
            held.join().unwrap();
        });
        assert!(
            gate.try_shared().is_some(),
            "removing the marker frees the gate"
        );
    }

    #[test]
    fn a_switch_finds_the_gate_held_until_the_marker_goes() {
        let task = tempfile::tempdir().unwrap();
        let home = task.path().join("fixture/home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(task.path().join(".native-evidence"), "").unwrap();
        let gate = Arc::new(ControlGate::default());
        // A home that has not asked leaves the switch alone.
        hold_from_switch_in(&gate, &home);
        assert!(gate.try_shared().is_some());
        std::fs::write(home.join(SWITCH_MARKER), "").unwrap();
        hold_from_switch_in(&gate, &home);
        assert!(gate.try_shared().is_none(), "held before the switch enters");
        // A second switch meets the same hold without being kept from its own
        // wait.
        hold_from_switch_in(&gate, &home);
        assert!(gate.try_shared().is_none());
        std::fs::remove_file(home.join(SWITCH_MARKER)).unwrap();
        // Admission waits for both holds to see that the marker has gone.
        drop(gate.shared());
        assert!(gate.try_exclusive().is_some());
    }

    #[test]
    fn a_preflight_holds_only_in_a_task_home_that_asks() {
        let task = tempfile::tempdir().unwrap();
        let home = task.path().join("fixture/home");
        std::fs::create_dir_all(&home).unwrap();
        let gate = ControlGate::default();
        // Outside a native-evidence task, the marker is ignored and the
        // preflight passes straight through.
        std::fs::write(home.join(MARKER), "exclusive").unwrap();
        hold_preflight_in(&gate, &home);
        assert!(gate.try_shared().is_some());
        std::fs::write(task.path().join(".native-evidence"), "").unwrap();
        std::thread::scope(|scope| {
            let held = scope.spawn(|| hold_preflight_in(&gate, &home));
            while gate.try_shared().is_some() {
                std::thread::yield_now();
            }
            std::fs::remove_file(home.join(MARKER)).unwrap();
            held.join().unwrap();
        });
        assert!(gate.try_shared().is_some(), "released with the marker");
        // With the marker gone, it passes straight through again.
        hold_preflight_in(&gate, &home);
    }

    #[test]
    fn only_a_native_evidence_home_with_the_marker_holds() {
        let task = tempfile::tempdir().unwrap();
        let home = task.path().join("fixture/home");
        std::fs::create_dir_all(&home).unwrap();
        // Neither the task marker nor the hold marker.
        assert_eq!(marker(&home, MARKER), None);
        // A home that asks to hold, outside any native-evidence task.
        std::fs::write(home.join(MARKER), "").unwrap();
        assert_eq!(marker(&home, MARKER), None);
        // A native-evidence task whose home has not asked.
        std::fs::write(task.path().join(".native-evidence"), "").unwrap();
        std::fs::remove_file(home.join(MARKER)).unwrap();
        assert_eq!(marker(&home, MARKER), None);
        // Both.
        std::fs::write(home.join(MARKER), "").unwrap();
        assert_eq!(
            marker(&home, MARKER),
            Some(home.canonicalize().unwrap().join(MARKER))
        );
    }
}
