//! What a terminal pane's notices say. The notice log is shared by every pane
//! and read away from them, so each notice names its pane, says in plain words
//! what happened and what the reader can do, and keeps the terminal's own
//! report as its details. Every one is filed under the pane's
//! [`NoticeKey::Terminal`], so a newer report replaces an older one, and the
//! pane closing, or its terminal starting or reconnecting, withdraws it.

use super::*;
use crate::terminal::TerminalSendError;

/// What the reader asked of a terminal that it refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalRequest {
    /// A key, click or other input the terminal widget sends itself.
    Input,
    Paste,
    /// Files or text dropped on the pane.
    Drop,
    CopySelection,
    Search,
}

impl TerminalRequest {
    fn failed(self, pane: &str) -> String {
        match self {
            Self::Input => format!("Couldn't send input to {pane}"),
            Self::Paste => format!("Couldn't paste into {pane}"),
            Self::Drop => format!("Couldn't drop into {pane}"),
            Self::CopySelection => format!("Couldn't copy from {pane}"),
            Self::Search => format!("Couldn't search {pane}"),
        }
    }
}

/// A command for `card`'s terminal that was refused before it took effect.
pub(super) fn request_notice(
    card: CardId,
    pane: &str,
    request: TerminalRequest,
    error: TerminalSendError,
) -> TransientNotice {
    let failed = request.failed(pane);
    let message = match error {
        TerminalSendError::Full => format!("{failed} because it's busy. Try again in a moment."),
        TerminalSendError::Closed => format!("{failed} because its terminal has stopped."),
        TerminalSendError::PasteTooLarge(_) => {
            format!("{failed}: the text is too long to paste at once. Paste it in smaller parts.")
        }
    };
    TransientNotice::warning(message)
        .with_details(error.to_string())
        .with_key(NoticeKey::Terminal(card))
}

/// The terminal refused input before it took effect.
pub(super) fn input_rejected_notice(card: CardId, pane: &str, message: String) -> TransientNotice {
    TransientNotice::warning(format!(
        "{pane} couldn't take that input yet. Wait a moment, then try again."
    ))
    .with_details(message)
    .with_key(NoticeKey::Terminal(card))
    .answering_gesture()
}

/// A condition the terminal reported about input it has taken, some of which
/// may already have reached the program.
pub(super) fn input_notice(
    card: CardId,
    pane: &str,
    operation: &str,
    message: String,
) -> TransientNotice {
    let headline = match operation {
        "cancel terminal input" => format!(
            "Ctrl+C discarded input {pane} hadn't received yet. What it had already received stays."
        ),
        "interrupt terminal" => {
            format!("Couldn't interrupt the program in {pane}. Press Ctrl+C again.")
        }
        _ => format!(
            "{pane} isn't reading input, so what you type is waiting. Ctrl+C discards what hasn't been sent."
        ),
    };
    TransientNotice::warning(headline)
        .with_details(message)
        .with_key(NoticeKey::Terminal(card))
        .answering_gesture()
}

/// Something a terminal still running failed to do for its pane, which leaves
/// the terminal itself working.
pub(super) fn operation_notice(
    card: CardId,
    pane: &str,
    operation: &str,
    message: &str,
) -> Option<TransientNotice> {
    let headline = match operation {
        "search terminal" => format!("Couldn't search {pane}. Try again."),
        "retain completed terminal history" | "retain completed terminal screen" => format!(
            "{pane} finished, but its final output couldn't be kept. What it shows may be incomplete."
        ),
        "review completed terminal" => {
            format!("Couldn't show the final output of {pane}.")
        }
        _ => return None,
    };
    Some(
        TransientNotice::error(headline)
            .with_details(details(operation, message))
            .with_key(NoticeKey::Terminal(card)),
    )
}

/// The terminal stopped working for its pane, which now shows the failure.
pub(super) fn failure_notice(
    card: CardId,
    pane: &str,
    operation: &str,
    message: &str,
) -> TransientNotice {
    let headline = match operation {
        "wait for child" => format!(
            "The program in {pane} ended without reporting how. Its pane says how to continue."
        ),
        "connect to cagents daemon" => {
            format!("{pane} lost its connection to its terminal. Its pane says how to continue.")
        }
        _ => format!("{pane} stopped working. Its pane says how to continue."),
    };
    TransientNotice::error(headline)
        .with_details(details(operation, message))
        .with_key(NoticeKey::Terminal(card))
}

/// The program in the pane ended by failing or being stopped, unasked. Its
/// output stays in the pane, which offers to run it again.
pub(super) fn exit_notice(
    card: CardId,
    pane: &str,
    exit_code: u32,
    signal: Option<&str>,
) -> TransientNotice {
    let notice = match signal {
        Some(signal) => TransientNotice::error(format!(
            "The program in {pane} was stopped by a signal. Its output stays in the pane."
        ))
        .with_details(format!("Signal: {signal}")),
        None => TransientNotice::error(format!(
            "The program in {pane} exited with an error (status {exit_code}). Its output stays in the pane."
        )),
    };
    notice.with_key(NoticeKey::Terminal(card))
}

fn details(operation: &str, message: &str) -> String {
    format!("Terminal couldn't {operation}: {message}")
}

impl Cagents {
    /// How a terminal notice names `card`: its tab's title, quoted.
    pub(super) fn terminal_notice_pane(&self, card: CardId) -> String {
        self.notice_pane_name(card)
            .unwrap_or_else(|| "“Terminal”".to_owned())
    }

    pub(super) fn report_terminal_request_failure(
        &mut self,
        card: CardId,
        request: TerminalRequest,
        error: TerminalSendError,
    ) {
        let pane = self.terminal_notice_pane(card);
        self.status = Some(request_notice(card, &pane, request, error));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PANE: &str = "“zsh 1”";

    fn card() -> CardId {
        CardId::new()
    }

    #[test]
    fn refused_requests_name_the_pane_and_keep_the_error_as_details() {
        let card = card();
        let busy = request_notice(card, PANE, TerminalRequest::Paste, TerminalSendError::Full);
        assert_eq!(
            busy.message,
            "Couldn't paste into “zsh 1” because it's busy. Try again in a moment."
        );
        assert_eq!(
            busy.details.as_deref(),
            Some("terminal command queue is full")
        );
        assert_eq!(busy.key, Some(NoticeKey::Terminal(card)));

        let stopped = request_notice(
            card,
            PANE,
            TerminalRequest::Search,
            TerminalSendError::Closed,
        );
        assert_eq!(
            stopped.message,
            "Couldn't search “zsh 1” because its terminal has stopped."
        );
        assert!(!stopped.message.contains("worker"));

        let large = request_notice(
            card,
            PANE,
            TerminalRequest::Paste,
            TerminalSendError::PasteTooLarge(1 << 30),
        );
        assert!(large.message.ends_with("Paste it in smaller parts."));
        assert!(large.details.as_deref().unwrap().contains("bytes"));
    }

    #[test]
    fn worker_failures_lead_with_plain_words_not_the_operation() {
        let card = card();
        let ended = failure_notice(
            card,
            PANE,
            "wait for child",
            "the terminal's holder ended before it reported the exit status",
        );
        assert_eq!(
            ended.message,
            "The program in “zsh 1” ended without reporting how. Its pane says how to continue."
        );
        assert!(!ended.message.contains("holder"));
        assert_eq!(
            ended.details.as_deref(),
            Some(
                "Terminal couldn't wait for child: the terminal's holder ended before it reported the exit status"
            )
        );
        assert_eq!(ended.severity, NoticeSeverity::Error);
        assert_eq!(ended.key, Some(NoticeKey::Terminal(card)));

        let other = failure_notice(card, PANE, "read PTY", "Input/output error (os error 5)");
        assert_eq!(
            other.message,
            "“zsh 1” stopped working. Its pane says how to continue."
        );
    }

    #[test]
    fn nonfatal_operations_say_what_the_reader_lost() {
        let card = card();
        let search = operation_notice(card, PANE, "search terminal", "query too long").unwrap();
        assert_eq!(search.message, "Couldn't search “zsh 1”. Try again.");
        assert!(operation_notice(card, PANE, "read PTY", "eof").is_none());
    }

    #[test]
    fn input_notices_answer_the_gesture_and_name_the_pane() {
        let card = card();
        let canceled = input_notice(
            card,
            PANE,
            "cancel terminal input",
            "Unsent input was canceled. Previously sent input was preserved.".into(),
        );
        assert_eq!(
            canceled.message,
            "Ctrl+C discarded input “zsh 1” hadn't received yet. What it had already received stays."
        );
        assert!(canceled.answers_gesture);
        assert_eq!(canceled.key, Some(NoticeKey::Terminal(card)));

        let waiting = input_notice(
            card,
            PANE,
            "write terminal input",
            "Terminal is not reading input; 64 KiB pending.".into(),
        );
        assert!(waiting.message.starts_with("“zsh 1” isn't reading input"));
        assert_eq!(
            waiting.details.as_deref(),
            Some("Terminal is not reading input; 64 KiB pending.")
        );
    }

    #[test]
    fn an_unasked_exit_names_the_pane_and_how_it_ended() {
        let card = card();
        assert_eq!(
            exit_notice(card, PANE, 7, None).message,
            "The program in “zsh 1” exited with an error (status 7). Its output stays in the pane."
        );
        let killed = exit_notice(card, PANE, 0, Some("Killed"));
        assert_eq!(
            killed.message,
            "The program in “zsh 1” was stopped by a signal. Its output stays in the pane."
        );
        assert_eq!(killed.details.as_deref(), Some("Signal: Killed"));
        assert_eq!(killed.key, Some(NoticeKey::Terminal(card)));
    }

    #[test]
    fn a_terminal_report_goes_when_its_pane_closes_or_its_terminal_recovers() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let state = super::super::tests::terminal_card_state();
        let card = state.id;
        std::sync::Arc::make_mut(&mut app.durable).cards.push(state);
        let pane = app.terminal_notice_pane(card);

        app.notices
            .record(failure_notice(card, &pane, "read PTY", "eof"));
        app.resolve_card_notices();
        assert!(
            app.notices.has(NoticeKey::Terminal(card)),
            "the pane is open"
        );
        app.resolve_terminal_notices(card);
        assert!(!app.notices.has(NoticeKey::Terminal(card)), "it recovered");

        app.notices
            .record(failure_notice(card, &pane, "read PTY", "eof"));
        std::sync::Arc::make_mut(&mut app.durable)
            .cards
            .retain(|state| state.id != card);
        app.resolve_card_notices();
        assert!(!app.notices.has(NoticeKey::Terminal(card)), "it closed");
    }

    #[test]
    fn a_pane_keeps_one_terminal_report_and_its_close_withdraws_it() {
        let card = card();
        let mut log = NoticeLog::default();
        log.record(failure_notice(card, PANE, "read PTY", "eof"));
        log.record(failure_notice(card, PANE, "wait for child", "lost"));
        assert_eq!(log.len(), 1, "a newer report replaces the older one");
        assert_eq!(log.recent().next().unwrap().repeats, 1);
        log.resolve(NoticeKey::Terminal(card));
        assert!(log.is_empty());
    }
}
