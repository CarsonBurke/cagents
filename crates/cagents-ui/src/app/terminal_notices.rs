//! What a terminal pane's notices say. The notice log is shared by every pane
//! and read away from them, so each notice names its pane, says in plain words
//! what happened and what the reader can do, and keeps the terminal's own
//! report as its details. Every one is filed under the pane's
//! [`NoticeKey::Terminal`] for its [`TerminalTopic`], so a newer report on the
//! same topic replaces the older one, and the pane closing, or its terminal
//! starting or reconnecting, withdraws it. Only typing that may be lost is
//! still to be checked then.

use super::*;
use crate::terminal::TerminalSendError;
use cagents_terminal_client::TerminalCommandRefusal;

/// What the reader asked of a terminal that it refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalRequest {
    /// Keys, clicks, or composed text the terminal widget sends.
    Input,
    Paste,
    /// Viewport scrolling or wheel input.
    Scroll,
    /// Resizing the terminal's PTY.
    Resize,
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
            Self::Scroll => format!("Couldn't scroll {pane}"),
            Self::Resize => format!("Couldn't resize {pane}"),
            Self::Drop => format!("Couldn't drop that into {pane}"),
            Self::CopySelection => format!("Couldn't copy from {pane}"),
            Self::Search => format!("Couldn't search {pane}"),
        }
    }
}

fn key(card: CardId, topic: TerminalTopic) -> NoticeKey {
    NoticeKey::Terminal(card, topic)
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
    TransientNotice::warning(Raised::Asked, message)
        .with_details(error.to_string())
        .with_key(key(card, TerminalTopic::Input))
}

/// Copying the selection, which the terminal failed to read out.
pub(super) fn copy_failed_notice(card: CardId, pane: &str, message: String) -> TransientNotice {
    TransientNotice::warning(
        Raised::Asked,
        format!(
            "{}. Try copying again.",
            TerminalRequest::CopySelection.failed(pane)
        ),
    )
    .with_details(message)
    .with_key(key(card, TerminalTopic::Input))
}

/// Clearing the scrollback, which the terminal refused.
pub(super) fn scrollback_clear_notice(
    card: CardId,
    pane: &str,
    refusal: TerminalCommandRefusal,
) -> TransientNotice {
    let reason = match refusal {
        TerminalCommandRefusal::Busy => "because it's busy. Try again in a moment.",
        TerminalCommandRefusal::Stopped => "because its terminal has stopped.",
    };
    TransientNotice::warning(
        Raised::Asked,
        format!("Couldn't clear the scrollback of {pane} {reason}"),
    )
    .with_key(key(card, TerminalTopic::Input))
}

/// The terminal refused input before it took effect.
pub(super) fn input_rejected_notice(card: CardId, pane: &str, message: String) -> TransientNotice {
    TransientNotice::warning(
        Raised::Asked,
        format!("{pane} couldn't take that input yet. Wait a moment, then try again."),
    )
    .with_details(message)
    .with_key(key(card, TerminalTopic::Input))
}

/// A condition the terminal reported about input it has taken, some of which
/// may already have reached the program.
pub(super) fn input_notice(
    card: CardId,
    pane: &str,
    operation: &str,
    message: String,
) -> TransientNotice {
    let notice = match operation {
        // The terminal's own words only repeat this.
        "cancel terminal input" => TransientNotice::warning(Raised::Asked, format!(
            "Interrupting {pane} discarded input that hadn't reached its program. What the program had already received was kept."
        )),
        "interrupt terminal" => TransientNotice::warning(Raised::Asked, format!(
            "Couldn't interrupt the program in {pane}. Try again."
        ))
        .with_details(message),
        // How much is waiting.
        _ => TransientNotice::warning(Raised::Asked, format!(
            "{pane} isn't reading input, so what was sent to it is waiting. Interrupting it discards what hasn't been sent."
        ))
        .with_details(message),
    };
    notice.with_key(key(card, TerminalTopic::Input))
}

/// Something typed may not have reached the terminal, because its connection
/// dropped. The pane coming back doesn't answer it: that is when the reader
/// can look at what arrived. Until they pause, what they type on is held back
/// as part of the same loss.
pub(super) fn typing_lost_notice(card: CardId, pane: &str) -> TransientNotice {
    TransientNotice::warning(
        Raised::Asked,
        format!(
            "The connection to {pane} dropped, and some of what you typed or pasted may not have arrived. Stop typing for a second, check its command line, then go on."
        ),
    )
    .with_key(key(card, TerminalTopic::Typing))
}

/// A paste or dropped file right after [`typing_lost_notice`]'s loss wasn't sent. It takes
/// that notice's place, as it asks for the same check and more.
pub(super) fn paste_held_notice(card: CardId, pane: &str) -> TransientNotice {
    TransientNotice::warning(
        Raised::Asked,
        format!(
            "The connection to {pane} dropped, so your paste or dropped file wasn't sent, and some of what you typed may not have arrived. Stop typing for a second, check its command line, then try again."
        ),
    )
    .with_key(key(card, TerminalTopic::Typing))
}

/// Something a terminal still running failed to do for its pane, which leaves
/// the terminal itself working.
pub(super) fn operation_notice(
    card: CardId,
    pane: &str,
    operation: &str,
    message: &str,
) -> Option<TransientNotice> {
    let notice = match operation {
        "search terminal" => {
            TransientNotice::warning(Raised::Asked, format!("Couldn't search {pane}. Try again."))
                .with_key(key(card, TerminalTopic::Input))
        }
        // Also how the terminal says it kept only the newest rows of a long
        // output, which is the usual case.
        "retain completed terminal history" | "retain completed terminal screen" => {
            TransientNotice::warning(
                Raised::Background,
                format!("{pane} finished, but some of its earlier output couldn't be kept."),
            )
            .with_key(key(card, TerminalTopic::Output))
        }
        "review completed terminal" => TransientNotice::error(
            Raised::Background,
            format!("Couldn't show the final output of {pane}."),
        )
        .with_key(key(card, TerminalTopic::Output)),
        _ => return None,
    };
    Some(notice.with_details(details(operation, message)))
}

/// The terminal stopped working for its pane, which now shows the failure and
/// offers Retry.
pub(super) fn failure_notice(
    card: CardId,
    pane: &str,
    operation: &str,
    message: &str,
) -> TransientNotice {
    let headline = match operation {
        "wait for child" => {
            format!("The program in {pane} ended without reporting how. Retry it from its pane.")
        }
        "connect to cagents daemon" => {
            format!("{pane} lost its connection to its terminal. Retry it from its pane.")
        }
        _ => format!("{pane} stopped working. Retry it from its pane."),
    };
    TransientNotice::error(Raised::Background, headline)
        .with_details(details(operation, message))
        .with_key(key(card, TerminalTopic::Runtime))
}

/// The program in the pane ended by failing or being stopped, unasked. The
/// pane keeps its output and offers to restart it.
pub(super) fn exit_notice(
    card: CardId,
    pane: &str,
    exit_code: u32,
    signal: Option<&str>,
) -> TransientNotice {
    let notice = match signal {
        Some(signal) => TransientNotice::error(
            Raised::Background,
            format!("The program in {pane} was stopped by a signal. Restart it from its pane."),
        )
        .with_details(format!("Signal: {signal}")),
        None => TransientNotice::error(
            Raised::Background,
            format!(
                "The program in {pane} exited with an error (status {exit_code}). Restart it from its pane."
            ),
        ),
    };
    notice.with_key(key(card, TerminalTopic::Runtime))
}

/// Says that a sign-in out of view didn't finish.
pub(super) fn sign_in_notice(card: CardId, provider: crate::agent::Provider) -> TransientNotice {
    TransientNotice::error(
        Raised::Asked,
        format!(
            "Signing in to {} didn't finish. Try again from its tab.",
            super::account_ui::sign_in_name(provider)
        ),
    )
    .with_key(key(card, TerminalTopic::Runtime))
}

/// Says so of an install that brought no agent, while its tab is out of view.
pub(super) fn install_notice(card: CardId, provider: crate::agent::Provider) -> TransientNotice {
    TransientNotice::error(
        Raised::Asked,
        format!(
            "{} wasn't installed. Try again from its tab.",
            crate::account::install::name(provider)
        ),
    )
    .with_key(key(card, TerminalTopic::Runtime))
}

/// Says how a clone went while its tab is out of view.
pub(super) fn clone_notice(
    card: CardId,
    name: &str,
    end: super::start_ui::clone::CloneEnd,
) -> TransientNotice {
    use super::start_ui::clone::CloneEnd;
    let notice = match end {
        CloneEnd::Cloned => TransientNotice::success(
            Raised::Asked,
            format!("Cloned {name}. Open it from its tab."),
        ),
        CloneEnd::LookFirst => TransientNotice::warning(
            Raised::Asked,
            format!("{name} is in its folder. Look at its tab before you open it."),
        ),
        CloneEnd::Failed => TransientNotice::error(
            Raised::Asked,
            format!("{name} wasn't cloned. Try again from its tab."),
        ),
    };
    notice.with_key(key(card, TerminalTopic::Runtime))
}

fn details(operation: &str, message: &str) -> String {
    format!("{operation}: {message}")
}

impl Cagents {
    /// Takes back [`sign_in_notice`], once there is nothing to try again.
    pub(super) fn withdraw_sign_in_notice(&mut self, card: CardId) {
        self.resolve_notice(key(card, TerminalTopic::Runtime));
    }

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

    /// `card`'s terminal took what the reader asked of it, so what it refused
    /// before no longer needs saying.
    pub(super) fn terminal_took_request(&mut self, card: CardId) {
        self.resolve_notice(key(card, TerminalTopic::Input));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PANE: &str = "“zsh 1”";

    #[test]
    fn refused_requests_name_the_pane_and_keep_the_error_as_details() {
        let card = CardId::new();
        let busy = request_notice(card, PANE, TerminalRequest::Paste, TerminalSendError::Full);
        assert_eq!(
            busy.message,
            "Couldn't paste into “zsh 1” because it's busy. Try again in a moment."
        );
        assert_eq!(
            busy.details.as_deref(),
            Some("terminal command queue is full")
        );
        assert_eq!(busy.key, Some(key(card, TerminalTopic::Input)));
        assert_eq!(busy.raised, Raised::Asked);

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
    fn a_failed_copy_names_the_pane_and_keeps_the_terminal_report() {
        let card = CardId::new();
        let notice = copy_failed_notice(card, PANE, "selection is gone".into());
        assert_eq!(
            notice.message,
            "Couldn't copy from “zsh 1”. Try copying again."
        );
        assert_eq!(notice.details.as_deref(), Some("selection is gone"));
        assert_eq!(notice.key, Some(key(card, TerminalTopic::Input)));
        assert_eq!(notice.raised, Raised::Asked);
    }

    #[test]
    fn worker_failures_lead_with_plain_words_not_the_operation() {
        let card = CardId::new();
        let ended = failure_notice(
            card,
            PANE,
            "wait for child",
            "the terminal's holder ended before it reported the exit status",
        );
        assert_eq!(
            ended.message,
            "The program in “zsh 1” ended without reporting how. Retry it from its pane."
        );
        assert_eq!(
            ended.details.as_deref(),
            Some("wait for child: the terminal's holder ended before it reported the exit status")
        );
        assert_eq!(ended.severity, NoticeSeverity::Error);
        assert_eq!(ended.key, Some(key(card, TerminalTopic::Runtime)));

        let other = failure_notice(card, PANE, "read PTY", "Input/output error (os error 5)");
        assert_eq!(
            other.message,
            "“zsh 1” stopped working. Retry it from its pane."
        );
    }

    #[test]
    fn nonfatal_operations_say_what_the_reader_lost() {
        let card = CardId::new();
        let search = operation_notice(card, PANE, "search terminal", "query too long").unwrap();
        assert_eq!(search.message, "Couldn't search “zsh 1”. Try again.");
        assert_eq!(search.key, Some(key(card, TerminalTopic::Input)));
        // Keeping only the newest rows of a long output is a warning, not a
        // failure.
        let trimmed = operation_notice(
            card,
            PANE,
            "retain completed terminal history",
            "The completed terminal retains its newest rows within 8 MiB; 12 older rows are unavailable.",
        )
        .unwrap();
        assert_eq!(trimmed.severity, NoticeSeverity::Warning);
        assert_eq!(trimmed.key, Some(key(card, TerminalTopic::Output)));
        assert!(operation_notice(card, PANE, "read PTY", "eof").is_none());
    }

    #[test]
    fn input_notices_answer_the_gesture_and_name_the_pane() {
        let card = CardId::new();
        let canceled = input_notice(
            card,
            PANE,
            "cancel terminal input",
            "Unsent input was canceled. Previously sent input was preserved.".into(),
        );
        assert_eq!(
            canceled.message,
            "Interrupting “zsh 1” discarded input that hadn't reached its program. What the program had already received was kept."
        );
        assert_eq!(canceled.details, None, "the worker's words only repeat it");
        assert_eq!(canceled.raised, Raised::Asked);
        assert_eq!(canceled.key, Some(key(card, TerminalTopic::Input)));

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
        let card = CardId::new();
        assert_eq!(
            exit_notice(card, PANE, 7, None).message,
            "The program in “zsh 1” exited with an error (status 7). Restart it from its pane."
        );
        let killed = exit_notice(card, PANE, 0, Some("Killed"));
        assert_eq!(
            killed.message,
            "The program in “zsh 1” was stopped by a signal. Restart it from its pane."
        );
        assert_eq!(killed.details.as_deref(), Some("Signal: Killed"));
        assert_eq!(killed.key, Some(key(card, TerminalTopic::Runtime)));
    }

    #[test]
    fn an_answer_to_input_leaves_the_report_that_the_program_ended() {
        let card = CardId::new();
        let mut log = NoticeLog::default();
        let now = Instant::now();
        log.record_at(exit_notice(card, PANE, 7, None), now);
        log.record_at(
            operation_notice(card, PANE, "retain completed terminal history", "trimmed").unwrap(),
            now,
        );
        log.record_at(
            request_notice(
                card,
                PANE,
                TerminalRequest::Search,
                TerminalSendError::Closed,
            ),
            now,
        );
        assert_eq!(log.len(), 3, "each topic keeps its own report");
        // None of them goes by itself.
        log.expire(now + NOTICE_SUCCESS_LIFETIME);
        for topic in [
            TerminalTopic::Runtime,
            TerminalTopic::Output,
            TerminalTopic::Input,
        ] {
            assert!(log.has(key(card, topic)));
        }
    }

    #[test]
    fn a_newer_report_on_a_topic_replaces_the_older_one() {
        let card = CardId::new();
        let mut log = NoticeLog::default();
        log.record(failure_notice(card, PANE, "read PTY", "eof"));
        log.record(failure_notice(card, PANE, "wait for child", "lost"));
        assert_eq!(log.len(), 1);
        assert_eq!(log.recent().next().unwrap().repeats, 1);
    }

    /// A terminal pane that failed to come back names itself, points at the
    /// control its pane offers, keeps the cause beneath, and is filed as its
    /// terminal's report, so recovering withdraws it.
    #[test]
    fn a_failed_reload_is_the_panes_terminal_report() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let state = super::super::tests::terminal_card_state();
        let card = state.id;
        std::sync::Arc::make_mut(&mut app.durable).cards.push(state);
        let pane = app.terminal_notice_pane(card);

        let notice = app.fail_runtime_notice(
            Raised::Background,
            card,
            "worker exited".into(),
            PaneFailure::Reload,
        );
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
        assert_eq!(
            notice.message,
            format!("Couldn't reload {pane}. Retry it from its pane.")
        );
        assert_eq!(notice.details.as_deref(), Some("worker exited"));
        assert_eq!(notice.key, Some(key(card, TerminalTopic::Runtime)));
        assert_eq!(app.failed_pane_lead(card), FailedPaneLead::Retry("Retry"));

        // A pane with nothing to press yet gets no advice to press it.
        assert_eq!(
            PaneFailure::Open.message(&pane, None),
            format!("Couldn't open {pane}.")
        );
    }

    /// A pane that couldn't unload keeps its own report, which neither
    /// replaces nor is replaced by its terminal's. Showing the pane again or
    /// closing it withdraws it.
    #[test]
    fn a_failed_unload_has_its_own_report() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let state = super::super::tests::terminal_card_state();
        let card = state.id;
        std::sync::Arc::make_mut(&mut app.durable).cards.push(state);
        let pane = app.terminal_notice_pane(card);

        app.notices.record(exit_notice(card, &pane, 7, None));
        let unload = app.unload_failed_notice(card, "busy".into());
        assert_eq!(unload.severity, NoticeSeverity::Warning);
        assert_eq!(
            unload.message,
            format!("Couldn't unload {pane} while it's out of view, so it keeps using memory.")
        );
        assert_eq!(unload.key, Some(NoticeKey::PaneUnload(card)));
        app.notices.record(unload);
        assert!(app.notices.has(key(card, TerminalTopic::Runtime)));
        assert!(app.notices.has(NoticeKey::PaneUnload(card)));

        app.resolve_notice(NoticeKey::PaneUnload(card));
        assert!(!app.notices.has(NoticeKey::PaneUnload(card)));
        assert!(app.notices.has(key(card, TerminalTopic::Runtime)));

        // Shown again, the pane is meant to stay loaded.
        let shown = app.unload_failed_notice(card, "busy".into());
        app.notices.record(shown);
        drop(app.apply_viewport(
            ViewportUpdate {
                offset_changed: false,
                transitions: vec![VisibilityTransition {
                    id: card,
                    from: VisibilityClass::Offscreen,
                    to: VisibilityClass::Visible,
                }],
            },
            false,
            DurableChange::None,
        ));
        assert!(!app.notices.has(NoticeKey::PaneUnload(card)));

        let again = app.unload_failed_notice(card, "busy".into());
        app.notices.record(again);
        std::sync::Arc::make_mut(&mut app.durable)
            .cards
            .retain(|state| state.id != card);
        app.resolve_card_notices();
        assert!(!app.notices.has(NoticeKey::PaneUnload(card)));
    }

    #[test]
    fn a_terminal_report_goes_when_its_pane_closes_or_its_terminal_recovers() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let state = super::super::tests::terminal_card_state();
        let card = state.id;
        std::sync::Arc::make_mut(&mut app.durable).cards.push(state);
        let pane = app.terminal_notice_pane(card);
        let reports = |app: &Cagents| {
            TerminalTopic::RECOVERABLE
                .iter()
                .filter(|topic| app.notices.has(key(card, **topic)))
                .count()
        };
        let raise = |app: &mut Cagents| {
            app.notices
                .record(failure_notice(card, &pane, "read PTY", "eof"));
            app.notices.record(
                operation_notice(card, &pane, "review completed terminal", "gone").unwrap(),
            );
            app.notices
                .record(input_rejected_notice(card, &pane, "busy".into()));
            app.notices.record(typing_lost_notice(card, &pane));
        };
        let typing = key(card, TerminalTopic::Typing);

        raise(&mut app);
        app.resolve_card_notices();
        assert_eq!(reports(&app), 3, "the pane is open");
        app.resolve_terminal_notices(card);
        assert_eq!(reports(&app), 0, "it recovered");
        assert!(
            app.notices.has(typing.clone()),
            "what was typed is still to be checked"
        );

        raise(&mut app);
        std::sync::Arc::make_mut(&mut app.durable)
            .cards
            .retain(|state| state.id != card);
        app.resolve_card_notices();
        assert_eq!(reports(&app), 0, "it closed");
        assert!(!app.notices.has(typing));
    }

    /// Typing resumes only after a pause, which nobody can guess.
    #[test]
    fn lost_typing_says_how_to_go_on_and_a_held_paste_takes_its_place() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let card = CardId::new();
        let typing = key(card, TerminalTopic::Typing);
        let shown = |app: &Cagents| {
            app.notices
                .recent()
                .filter(|entry| entry.notice.key.as_ref() == Some(&typing))
                .map(|entry| entry.notice.message.clone())
                .collect::<Vec<_>>()
        };
        app.notices.record(typing_lost_notice(card, PANE));
        let lost = shown(&app);
        assert_eq!(lost.len(), 1, "{lost:?}");
        assert!(lost[0].contains("Stop typing for a second"), "{lost:?}");
        app.notices.record(paste_held_notice(card, PANE));
        let held = shown(&app);
        assert_eq!(held.len(), 1, "{held:?}");
        assert!(
            held[0].contains("your paste or dropped file wasn't sent"),
            "{held:?}"
        );
        assert!(held[0].contains("Stop typing for a second"), "{held:?}");
    }

    #[test]
    fn scroll_and_resize_refusals_name_their_gesture() {
        let card = CardId::new();
        let scroll = request_notice(card, PANE, TerminalRequest::Scroll, TerminalSendError::Full);
        assert!(
            scroll
                .message
                .starts_with(&format!("Couldn't scroll {PANE}")),
            "{}",
            scroll.message
        );
        let resize = request_notice(
            card,
            PANE,
            TerminalRequest::Resize,
            TerminalSendError::Closed,
        );
        assert!(
            resize
                .message
                .starts_with(&format!("Couldn't resize {PANE}")),
            "{}",
            resize.message
        );
    }

    fn browser_card_state() -> CardState {
        let url = Url::parse("https://example.com").unwrap();
        CardState {
            id: CardId::new(),
            generation: 0,
            title: "Example".into(),
            width_fraction: 0.7,
            existence: Existence::Open,
            kind: CardKind::Browser(crate::model::BrowserSession {
                id: crate::model::BrowserId::new(),
                current_url: url.clone(),
                history: vec![url],
                history_index: 0,
                scroll_x: 0.0,
                scroll_y: 0.0,
                fidelity: crate::model::BrowserRestoreFidelity::ExactLive,
            }),
        }
    }

    #[test]
    fn browser_pane_failure_is_keyed_and_withdraws_on_recovery_or_close() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let state = browser_card_state();
        let card = state.id;
        std::sync::Arc::make_mut(&mut app.durable).cards.push(state);

        let first = app.fail_runtime_notice(
            Raised::Background,
            card,
            "host unavailable".into(),
            PaneFailure::Open,
        );
        assert_eq!(first.key, Some(NoticeKey::PaneFailure(card)));
        app.notices.record(first);

        // A second failure replaces the first instead of stacking.
        let second = app.fail_runtime_notice(
            Raised::Background,
            card,
            "still unavailable".into(),
            PaneFailure::Reload,
        );
        assert_eq!(second.key, Some(NoticeKey::PaneFailure(card)));
        app.notices.record(second);
        assert_eq!(app.notices.len(), 1);

        // Staying open keeps the report.
        app.resolve_card_notices();
        assert!(app.notices.has(NoticeKey::PaneFailure(card)));

        // Starting the browser withdraws the failure report.
        #[cfg(target_os = "linux")]
        {
            app.browser_started(card);
            assert!(!app.notices.has(NoticeKey::PaneFailure(card)));

            // A crash notice shares the same pane-failure key and withdraws
            // once the browser reports ready.
            drop(app.handle_browser_event(
                card,
                crate::browser::BrowserEvent::Crashed {
                    reason: "renderer crashed".into(),
                    backtrace: None,
                },
            ));
            assert_eq!(
                app.status.as_ref().and_then(|notice| notice.key.as_ref()),
                Some(&NoticeKey::PaneFailure(card))
            );
            app.report_status_notice();
            app.notices
                .record(app.unload_failed_notice(card, "busy".into()));
            assert!(app.notices.has(NoticeKey::PaneFailure(card)));
            assert!(app.notices.has(NoticeKey::PaneUnload(card)));

            drop(app.handle_browser_event(
                card,
                crate::browser::BrowserEvent::Ready {
                    backend: crate::browser::BackendSelection {
                        selected: crate::browser::BrowserBackend::CefHost,
                    },
                },
            ));
            assert!(!app.notices.has(NoticeKey::PaneFailure(card)));
            assert!(!app.notices.has(NoticeKey::PaneUnload(card)));

            // Settling a failed browser as unavailable replaces its per-pane
            // failure instead of leaving a contradictory "Retry" notice up.
            let notice = app.fail_runtime_notice(
                Raised::Background,
                card,
                "crashed".into(),
                PaneFailure::Open,
            );
            app.notices.record(notice);
            app.settle_unavailable_browser(card, crate::capability::BrowserUnavailable::NotWayland);
            assert!(!app.notices.has(NoticeKey::PaneFailure(card)));

            // Handing a deferred Loading browser back to the lifecycle on
            // factory recovery withdraws any earlier failure notice, even when
            // the pane is offscreen and stays hibernated.
            let notice = app.fail_runtime_notice(
                Raised::Background,
                card,
                "crashed".into(),
                PaneFailure::Open,
            );
            app.notices.record(notice);
            app.cards.insert(card, CardRuntime::Loading);
            app.register_deferred_browsers();
            assert!(!app.notices.has(NoticeKey::PaneFailure(card)));
        }

        // Closing the browser pane withdraws its failure report.
        let notice =
            app.fail_runtime_notice(Raised::Background, card, "gone".into(), PaneFailure::Open);
        app.notices.record(notice);
        assert!(app.notices.has(NoticeKey::PaneFailure(card)));
        std::sync::Arc::make_mut(&mut app.durable)
            .cards
            .retain(|state| state.id != card);
        app.resolve_card_notices();
        assert!(!app.notices.has(NoticeKey::PaneFailure(card)));
    }

    #[test]
    fn offscreen_pane_failure_withdraws_stale_unload_notice() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let state = super::super::tests::terminal_card_state();
        let card = state.id;
        std::sync::Arc::make_mut(&mut app.durable).cards.push(state);

        // Logged unload failure is withdrawn when the runtime fails.
        let unload = app.unload_failed_notice(card, "busy".into());
        app.notices.record(unload);
        assert!(app.notices.has(NoticeKey::PaneUnload(card)));
        app.fail_runtime(card, "daemon dropped".into());
        assert!(!app.notices.has(NoticeKey::PaneUnload(card)));

        // An unlogged unload failure still sitting in `status` is withdrawn too.
        app.status = Some(app.unload_failed_notice(card, "busy".into()));
        app.fail_runtime(card, "daemon dropped again".into());
        assert!(app.status.is_none());
    }
}
