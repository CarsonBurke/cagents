use std::time::{Duration, Instant};

use libghostty_vt::{
    Terminal,
    terminal::{CompressionActivity, CompressionMode, CompressionResult},
};

const IDLE_DELAY: Duration = Duration::from_secs(2);
const CONTINUATION_DELAY: Duration = Duration::from_millis(25);

/// One deadline on the terminal owner. A finished pass leaves the worker
/// with no compression timer until Ghostty reports a change in activity.
pub(super) struct IdleCompression {
    activity: CompressionActivity,
    deadline: Option<Instant>,
}

impl IdleCompression {
    pub(super) fn new(terminal: &Terminal<'_, '_>) -> Option<Self> {
        Some(Self {
            activity: terminal.compression_activity().ok()?,
            deadline: None,
        })
    }

    pub(super) fn delay(&mut self, terminal: &Terminal<'_, '_>, now: Instant) -> Option<Duration> {
        let activity = terminal.compression_activity().ok()?;
        if activity != self.activity {
            self.activity = activity;
            self.deadline = Some(now + IDLE_DELAY);
        }
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(now))
    }

    pub(super) fn run_if_due(
        &mut self,
        terminal: &mut Terminal<'_, '_>,
        now: impl Fn() -> Instant,
    ) -> Option<Result<CompressionResult, libghostty_vt::Error>> {
        if self.delay(terminal, now())? != Duration::ZERO {
            return None;
        }
        let result = terminal.compress(CompressionMode::Incremental);
        if let Ok(activity) = terminal.compression_activity() {
            self.activity = activity;
        }
        self.deadline =
            matches!(result, Ok(CompressionResult::Pending)).then(|| now() + CONTINUATION_DELAY);
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libghostty_vt::TerminalOptions;

    #[test]
    fn new_scrollback_rearms_a_single_idle_pass() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 80,
            rows: 24,
            max_scrollback: 2 * 1024 * 1024,
        })
        .unwrap();
        let mut compression = IdleCompression::new(&terminal).unwrap();
        let start = Instant::now();
        assert_eq!(compression.delay(&terminal, start), None);

        terminal.vt_write(&b"\x1b[32mstyled history line\x1b[0m\r\n".repeat(512));
        assert_eq!(compression.delay(&terminal, start), Some(IDLE_DELAY));
        let next = start + IDLE_DELAY / 2;
        terminal.vt_write(&b"\x1b[31mmore history\x1b[0m\r\n".repeat(512));
        assert_eq!(compression.delay(&terminal, next), Some(IDLE_DELAY));
        assert!(
            compression
                .run_if_due(&mut terminal, || start + IDLE_DELAY)
                .is_none()
        );

        let retained_rows = terminal.scrollbar().unwrap().total;
        let mut now = next + IDLE_DELAY;
        for _ in 0..64 {
            match compression
                .run_if_due(&mut terminal, || now)
                .unwrap()
                .unwrap()
            {
                CompressionResult::Pending => {
                    assert_eq!(compression.delay(&terminal, now), Some(CONTINUATION_DELAY));
                    now += CONTINUATION_DELAY;
                }
                CompressionResult::Complete | CompressionResult::Unsupported => {
                    assert_eq!(compression.delay(&terminal, now), None);
                    assert_eq!(terminal.scrollbar().unwrap().total, retained_rows);
                    return;
                }
            }
        }
        panic!("the small history did not finish compressing");
    }
}
