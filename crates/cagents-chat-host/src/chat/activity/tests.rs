use super::{ActivityStamp, NamedTurnBoundary, ParentActivity, TurnStart};

#[test]
fn a_reserved_start_is_confirmed_once_until_the_turn_retires() {
    let mut start = TurnStart::default();
    assert!(!start.is_started());
    assert!(start.begin());
    assert!(start.is_started());
    assert!(!start.is_confirmed());
    assert!(!start.begin());
    assert!(start.confirm());
    assert!(!start.confirm());
    assert!(start.is_confirmed());

    start.reset();
    assert!(!start.is_started());
    assert!(start.begin());
    assert!(start.confirm());
}

#[test]
fn a_provider_idle_sample_does_not_release_local_input_custody() {
    let mut activity = ParentActivity::default();
    let requested = activity.stamp();
    activity.set_reserved(true);
    assert!(activity.is_busy());
    for stamp in [requested, activity.stamp()] {
        activity.observe_snapshot(stamp, Some(false), Some(false));
        assert!(activity.is_busy());
    }
    activity.set_reserved(false);
    assert!(!activity.is_busy());
}

#[test]
fn a_reserved_turn_can_confirm_without_releasing_a_successor_reservation() {
    let mut activity = ParentActivity::default();
    assert!(activity.reserve_turn());
    assert!(!activity.reserve_turn());
    assert!(!activity.turn_started());
    activity.observe_snapshot(activity.stamp(), Some(false), Some(false));
    assert!(activity.is_busy());
    assert!(activity.confirm_turn());
    assert!(!activity.confirm_turn());
    assert!(activity.turn_started());

    activity.set_reserved(true);
    assert!(activity.end_turn());
    assert!(!activity.turn_started());
    assert!(activity.is_busy());
    assert!(!activity.end_turn());
    assert!(activity.reserve_turn());
    activity.set_reserved(false);
    assert!(activity.is_busy());
    assert!(activity.start_turn());
    assert!(activity.end_turn());
    assert!(!activity.is_busy());
}

#[test]
fn retiring_an_adopted_turn_preserves_only_the_last_confirmed_start() {
    let mut boundary = NamedTurnBoundary::default();
    assert!(boundary.confirm_start("started"));
    boundary.retire();
    boundary.adopt("from-history".into());
    assert_eq!(boundary.current(), Some("from-history"));
    assert_eq!(boundary.last_started(), Some("started"));

    boundary.retire();
    assert_eq!(boundary.current(), None);
    assert_eq!(boundary.last_started(), Some("started"));
    assert!(!boundary.confirm_start("started"));
    assert_eq!(boundary.current(), Some("started"));
    assert!(boundary.confirm_start("from-history"));
    assert!(!boundary.confirm_start("from-history"));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Signal {
    Start,
    Continue,
    CurrentIdle,
    StaleIdle,
    MaintenanceStart,
    MaintenanceEnd,
}

impl Signal {
    const ALL: [Self; 6] = [
        Self::Start,
        Self::Continue,
        Self::CurrentIdle,
        Self::StaleIdle,
        Self::MaintenanceStart,
        Self::MaintenanceEnd,
    ];

    fn apply(self, activity: &mut ParentActivity, older_request: ActivityStamp) -> bool {
        match self {
            Self::Start => return activity.start_turn(),
            Self::Continue => activity.continue_turn(),
            Self::CurrentIdle => {
                activity.observe_snapshot(activity.stamp(), Some(false), Some(false))
            }
            Self::StaleIdle => {
                let compacting = activity.is_compacting();
                activity.observe_snapshot(older_request, Some(false), Some(false));
                assert_eq!(activity.is_compacting(), compacting, "stale idle sample");
            }
            Self::MaintenanceStart => activity.set_compacting(true),
            Self::MaintenanceEnd => activity.set_compacting(false),
        }
        false
    }
}

fn for_each_trace(mut check: impl FnMut(&[Signal])) {
    const MAX_SIGNALS: usize = 6;

    fn visit(trace: &mut Vec<Signal>, check: &mut impl FnMut(&[Signal])) {
        check(trace);
        if trace.len() == MAX_SIGNALS {
            return;
        }
        // Include every prefix and allow the same observation to recur.
        for signal in Signal::ALL {
            trace.push(signal);
            visit(trace, check);
            trace.pop();
        }
    }

    visit(&mut Vec::new(), &mut check);
}

#[test]
fn parent_turn_stays_busy_without_a_terminal_despite_idle_and_maintenance() {
    for_each_trace(|trace| {
        for start_observed in [false, true] {
            let mut activity = ParentActivity::default();
            let older_request = activity.stamp();
            if start_observed {
                assert!(activity.start_turn());
            } else {
                activity.continue_turn();
            }
            assert!(activity.is_busy());

            for (index, signal) in trace.iter().copied().enumerate() {
                signal.apply(&mut activity, older_request);
                assert!(
                    activity.is_busy(),
                    "start observed: {start_observed}, prefix: {:?}",
                    &trace[..=index]
                );
            }
            // If maintenance is still active, its busy flag must not hide an
            // accidentally retired parent. Missing terminal evidence leaves
            // the parent busy, even after maintenance has finished.
            activity.set_compacting(false);
            assert!(
                activity.is_busy(),
                "start observed: {start_observed}, trace: {trace:?}"
            );
        }
    });
}

#[test]
fn terminal_emits_one_boundary_if_and_only_if_the_start_was_observed() {
    for_each_trace(|trace| {
        let mut activity = ParentActivity::default();
        let older_request = activity.stamp();
        activity.set_compacting(false);

        let starts = trace
            .iter()
            .copied()
            .filter(|signal| signal.apply(&mut activity, older_request))
            .count();
        let observed = trace.contains(&Signal::Start);
        assert_eq!(starts, observed as usize, "trace: {trace:?}");

        // The adapter has established that this is the parent terminal.
        // ParentActivity does not match late wire events to turn identities.
        let compacting = activity.is_compacting();
        assert_eq!(activity.end_turn(), observed, "trace: {trace:?}");
        assert_eq!(activity.is_busy(), compacting, "trace: {trace:?}");
        assert!(!activity.end_turn(), "duplicate terminal after {trace:?}");
        activity.set_compacting(false);
        assert!(!activity.is_busy(), "trace: {trace:?}");
    });
}

#[test]
fn switched_conversation_waits_for_a_new_state_sample_even_if_maintenance_ends() {
    let mut activity = ParentActivity::default();
    let previous_request = activity.stamp();
    assert!(activity.start_turn());
    assert!(activity.switch_conversation(previous_request).is_none());

    activity.set_compacting(false);
    activity.observe_snapshot(previous_request, Some(false), Some(false));
    assert!(activity.awaits_snapshot());
    assert!(activity.is_busy());

    activity.observe_snapshot(activity.stamp(), Some(false), Some(false));
    assert!(!activity.awaits_snapshot());
    assert!(!activity.is_busy());
    assert!(!activity.end_turn());
}
