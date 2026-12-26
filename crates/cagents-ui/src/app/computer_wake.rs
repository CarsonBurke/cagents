//! Notices that this computer slept.
//!
//! Nothing a window waits on says so: its timers run on a clock that stops
//! while the computer sleeps, so an attempt due a minute after it went to
//! sleep is still a minute away once it wakes, and a connection the night
//! took reports only that it closed. The clock that counts from boot does not
//! stop. A short tick that finds far more of its time gone than its own was
//! asleep, and the window asks again at once for what it lost meanwhile. The
//! link to a device notices for itself, sooner (`device/multiplex.rs`).
//!
//! The tick only runs while something could be waiting on a wake: in a
//! window on another device, whose link a sleep cuts, or while a
//! conversation or a terminal waits to rejoin, the daemon can't be
//! reached, a live pane is open, or this window checks for releases by itself.
use super::*;
use crate::process::clock::SleepWatch;
use std::time::Duration;

/// How often the clocks are compared. A wake is noticed within this.
const TICK: Duration = Duration::from_secs(10);
/// How long the computer has to have slept. A shorter sleep costs what waits
/// here about as long as an ordinary pause.
const SLEPT: Duration = Duration::from_secs(20);

/// Each sleep this computer wakes from, as how long it slept.
fn wakes() -> impl cosmic::iced::futures::Stream<Item = Duration> {
    cosmic::iced::futures::stream::unfold(SleepWatch::new(SLEPT), |mut watch| async move {
        loop {
            tokio::time::sleep(TICK).await;
            if let Some(slept) = watch.slept() {
                return Some((slept, watch));
            }
        }
    })
}

impl Cagents {
    pub(super) fn computer_wake_subscription(&self) -> Subscription<Message> {
        self.computer_wake_subscription_for(
            crate::instance::NAME != "development" && cfg!(not(test)),
        )
    }

    pub(super) fn computer_wake_subscription_for(&self, installed: bool) -> Subscription<Message> {
        if crate::device::is_remote()
            || self.daemon_health_ui.health.unavailable()
            || self.chat_reattach_follows_any()
            || !self.terminal_close_state.uncertain_proofs.is_empty()
            || self.terminal_releases_owed()
            || self.live_panes_active()
            || self.watches_release_checks(installed)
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
            self.device_load_computer_woke(),
            self.rejoin_lost_terminals_after_wake(),
            self.release_owed_terminals(),
            // Their timers stopped with the computer, so a read due a
            // minute after it slept would still be a minute away.
            self.live_panes_owed(),
            self.catch_up_pull_requests(None),
            self.update_check_computer_woke(slept),
        ])
    }
}
