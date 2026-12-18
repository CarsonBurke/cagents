use super::*;

fn away() -> crate::device::DeviceUnavailable {
    crate::device::DeviceUnavailable(super::super::device_keys::away())
}

fn session() -> TerminalSession {
    super::super::fresh_terminal_session(LaunchRecipe::shell("/tmp".into()).unwrap())
}

/// Closing a pane whose device isn't connected says so and reaches no
/// daemon, and its terminal is never proved gone by another device.
#[test]
fn a_pane_whose_device_is_away_is_not_closed_elsewhere() {
    let failure = connect_for_terminal_close(Err(away())).err().unwrap();
    assert_eq!(failure.reason, away().to_string());
    assert!(!failure.update_needed);
    let kept = super::super::daemon_recovery::prove_not_hosted_for(
        Err(away()),
        &session(),
        &[],
        &super::super::shared_views::TerminalCleanupAuthority::Local,
    )
    .err()
    .unwrap();
    assert_eq!(kept.reason, away().to_string());
}

/// A closed pane's release keeps the device the pane was on, which the
/// pane no longer says once it is gone, and while that device isn't
/// connected it waits quietly rather than asking another device.
#[test]
fn a_release_goes_only_to_its_pane_s_device() {
    use super::super::device_keys::place_card_on;
    use super::super::terminal_release::{ReleaseOutcome, Shown};
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = CardId::new();
    place_card_on(&mut app, card, away().0);
    let crate::device::DeviceKey::Device(device) = away().0 else {
        unreachable!()
    };
    let proof = HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("host"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new("incarnation"),
    };
    for proof in [None, Some(proof)] {
        let mut release = app.owed_release(card, session(), proof, true, Vec::new());
        assert_eq!(release.device, Some(device));
        for probe_only in [false, true] {
            release.probe_only = probe_only;
            let outcome = release_owed_terminal(
                app.card_endpoint(card),
                &release,
                &super::super::shared_views::TerminalCleanupAuthority::Local,
                Shown::Nowhere,
            );
            assert!(
                matches!(
                    &outcome,
                    ReleaseOutcome::NotYet { reason, quiet: true } if *reason == away().to_string()
                ),
                "{outcome:?}"
            );
        }
    }
    // One on the window's own device names none.
    let own = CardId::new();
    assert_eq!(
        app.owed_release(own, session(), None, false, Vec::new())
            .device,
        None
    );
}
