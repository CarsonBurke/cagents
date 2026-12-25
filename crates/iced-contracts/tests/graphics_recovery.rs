use iced_winit::recovery::Recovery;
use std::time::{Duration, Instant};

const SECOND: Duration = Duration::from_secs(1);

#[test]
fn a_lost_device_is_replaced_at_once() {
    let now = Instant::now();
    let mut recovery = Recovery::default();
    assert!(!recovery.is_waiting());
    assert!(!recovery.is_due(now));

    recovery.lost(now);
    assert!(recovery.is_waiting());
    assert!(recovery.is_due(now));

    recovery.restored(now);
    assert!(!recovery.is_waiting());
    assert_eq!(recovery.sooner(None), None);
}

#[test]
fn failed_attempts_wait_longer_up_to_half_a_minute() {
    let mut now = Instant::now();
    let mut recovery = Recovery::default();
    recovery.lost(now);

    for wait in [1, 2, 4, 8, 16, 30, 30] {
        recovery.failed(now);
        // Every window reports the same loss.
        recovery.lost(now);
        now += SECOND * wait;
        assert!(!recovery.is_due(now - SECOND / 2));
        assert!(recovery.is_due(now));
    }
}

#[test]
fn a_replacement_lost_soon_is_not_replaced_at_once() {
    let now = Instant::now();
    let mut recovery = Recovery::default();
    recovery.lost(now);
    recovery.restored(now);

    recovery.lost(now + SECOND);
    assert!(!recovery.is_due(now + SECOND));
    assert!(recovery.is_due(now + SECOND * 2));

    recovery.restored(now + SECOND * 2);
    recovery.lost(now + SECOND * 90);
    assert!(recovery.is_due(now + SECOND * 90));
}

#[test]
fn the_application_wakes_for_an_attempt_and_for_redraws() {
    let now = Instant::now();
    let mut recovery = Recovery::default();
    let redraw = Some(now + SECOND * 3);
    assert_eq!(recovery.sooner(redraw), redraw);

    recovery.lost(now);
    recovery.failed(now);
    assert_eq!(recovery.sooner(redraw), Some(now + SECOND));
    assert_eq!(recovery.sooner(None), Some(now + SECOND));
    assert_eq!(recovery.sooner(Some(now)), Some(now));
}
