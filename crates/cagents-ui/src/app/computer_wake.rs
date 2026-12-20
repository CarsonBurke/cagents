//! Notices that this computer slept.
//!
//! Nothing a window waits on says so: its timers run on a clock that stops
//! while the computer sleeps, so an attempt due a minute after it went to
//! sleep is still a minute away once it wakes, and a connection the night
//! took reports only that it closed. The wall clock does not stop. A short
//! tick that finds far more wall time gone than its own was asleep, and the
//! window asks again at once for what it lost meanwhile.
//!
//! The tick only runs while something could be waiting on a wake: in a
//! window on another device, whose link a sleep cuts, or while a
//! conversation or a terminal waits to rejoin, the daemon can't be
//! reached, or a live pane is open.
use super::*;
use std::time::{Duration, SystemTime};

/// How often the clocks are compared. A wake is noticed within this.
const TICK: Duration = Duration::from_secs(10);
/// How much more wall time than the tick's own counts as a sleep. A clock
/// that a time server sets right moves by far less; one that moves by more
/// costs at worst one early round of attempts.
const SLEPT: Duration = Duration::from_secs(20);

/// How long the computer slept between two readings of the clocks, if it did.
fn slept(
    (monotonic_then, wall_then): (Instant, SystemTime),
    (monotonic_now, wall_now): (Instant, SystemTime),
) -> Option<Duration> {
    let wall = wall_now.duration_since(wall_then).ok()?;
    let own = monotonic_now.saturating_duration_since(monotonic_then);
    wall.checked_sub(own).filter(|gap| *gap >= SLEPT)
}

/// Each sleep this computer wakes from, as how long it slept.
fn wakes() -> impl cosmic::iced::futures::Stream<Item = Duration> {
    cosmic::iced::futures::stream::unfold(
        (Instant::now(), SystemTime::now()),
        |mut last| async move {
            loop {
                tokio::time::sleep(TICK).await;
                let now = (Instant::now(), SystemTime::now());
                let gap = slept(last, now);
                last = now;
                if let Some(gap) = gap {
                    return Some((gap, last));
                }
            }
        },
    )
}

impl Cagents {
    pub(super) fn computer_wake_subscription(&self) -> Subscription<Message> {
        if crate::device::is_remote()
            || self.daemon_health_ui.health.unavailable()
            || self.chat_reattach_follows_any()
            || !self.terminal_close_state.uncertain_proofs.is_empty()
            || self.terminal_releases_owed()
            || self.live_panes_active()
            || self
                .cards
                .values()
                .any(|runtime| matches!(runtime, CardRuntime::PullRequests(_)))
        {
            Subscription::run(wakes).map(Message::ComputerWoke)
        } else {
            Subscription::none()
        }
    }

    /// The computer woke after sleeping for `slept`.
    pub(super) fn computer_woke(&mut self, slept: Duration) -> Task<Message> {
        tracing::info!(?slept, "this computer woke from sleep");
        let now = Instant::now();
        // A device's projects are read again now rather than at the probe's
        // next turn, and the conversations that lost their connection are
        // asked for again with their attempts restored, and the terminals
        // that did rejoin what their daemon still hosts.
        if crate::device::is_remote() {
            self.device_ui.probe.returned(now);
        }
        // Sleep can silently sever an idle board-watch socket or pause a
        // backoff wait; replace the watch immediately if the board is visible.
        if self.work_board_watched() {
            self.work_ui.reconnect();
        }
        let chats = self.chat_computer_woke(now);
        Task::batch([
            chats,
            self.rejoin_lost_terminals_after_wake(),
            self.release_owed_terminals(),
            // Their timers stopped with the computer, so a read due a
            // minute after it slept would still be a minute away.
            self.live_panes_owed(),
            self.catch_up_pull_requests(None),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sleep_is_wall_time_the_monotonic_clock_did_not_see() {
        let monotonic = Instant::now();
        let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let then = (monotonic, wall);
        // A tick on time, and one a busy scheduler ran a few seconds late.
        assert_eq!(slept(then, (monotonic + TICK, wall + TICK)), None);
        assert_eq!(
            slept(
                then,
                (
                    monotonic + TICK * 2,
                    wall + TICK * 2 + Duration::from_secs(1)
                )
            ),
            None
        );
        // A night asleep between two ticks.
        let night = Duration::from_secs(8 * 3600);
        assert_eq!(
            slept(then, (monotonic + TICK, wall + TICK + night)),
            Some(night)
        );
        // A wall clock set back is not a sleep.
        assert_eq!(
            slept(then, (monotonic + TICK, wall - Duration::from_secs(3600))),
            None
        );
    }
}
