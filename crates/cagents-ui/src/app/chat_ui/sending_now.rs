//! How long the messages of a Send now have been on their way. The provider
//! may never say what became of them, so after [`PATIENCE`] the queue says
//! they haven't gone and what to try.
//!
//! Each window times what it is shown, from when it is first shown it: a
//! window opened later says so later, never wrongly.

use super::*;

/// How long a Send now has before the queue says its messages haven't gone.
const PATIENCE: Duration = Duration::from_secs(30);

impl Runtime {
    /// Notes when a Send now came to stand as it does in `snapshot`, while
    /// the queue says its messages are being sent. One at the turn's next
    /// step, behind a compaction or behind a stop reads as waiting for that,
    /// however long it takes.
    pub(super) fn time_send_now(&mut self, snapshot: &Snapshot) {
        let sending = snapshot.send_now.filter(|standing| {
            matches!(standing, chat::SendNow::Requested | chat::SendNow::Stopped)
                && !snapshot.compacting
                && !snapshot.stopping()
        });
        if sending != self.sending_now.map(|(standing, _)| standing) {
            self.sending_now = sending.map(|standing| (standing, Instant::now()));
        }
    }

    /// Whether the messages of the Send now under way have had their time to
    /// go. The request still stands, so they are not offered to go again.
    pub(super) fn send_now_overdue(&self) -> bool {
        self.sending_now.is_some_and(|(standing, since)| {
            self.snapshot.send_now == Some(standing) && since.elapsed() >= PATIENCE
        })
    }

    /// Draws the queue again once [`Self::send_now_overdue`] is so.
    pub(super) fn send_now_subscription(&self) -> Option<Subscription<Message>> {
        self.sending_now
            .map(|(_, since)| request_card::settles(self.target, since + PATIENCE))
    }

    /// What the queue says of overdue messages, in its few words: first that
    /// they haven't gone, as a narrow pane cuts the end. Without a connection
    /// nobody here can say even that, so it says only what is known. A provider that left
    /// the Send now unanswered may not answer a Stop either, so that is only
    /// something to try.
    pub(super) fn overdue_words(&self) -> String {
        if !self.connected() {
            return "not connected".into();
        }
        match self.overdue_try() {
            Some(stop) => format!("not gone yet · try {stop}"),
            None => "not gone yet".into(),
        }
    }

    /// [`Self::overdue_words`] in full, of one message or several.
    pub(super) fn overdue_reason(&self, one: bool) -> String {
        let provider = self.session.launch.provider.label();
        let it = if one { "it" } else { "them" };
        if !self.connected() {
            return format!(
                "This chat isn't connected, so nobody can say whether {} went.",
                if one { "it" } else { "they" }
            );
        }
        let mut says = format!(
            "{provider} hasn't taken {it} yet, so {} here.",
            if one {
                "it still waits"
            } else {
                "they still wait"
            }
        );
        if let Some(stop) = self.overdue_try() {
            says.push_str(&format!(" {stop} asks {provider} to end this turn"));
            if self.can_take_back_all() {
                says.push_str(&format!(" and give {it} back"));
            }
            says.push('.');
            if self.interrupt_casualties() > 0 {
                says.push_str(" It takes a second press, as it stops background subagents too.");
            }
        }
        says
    }

    /// What there is to try with overdue messages: Stop, or its key where a
    /// draft has the button's place. Once it was pressed for this turn, the
    /// chat's status says how that stands and what is left to try.
    fn overdue_try(&self) -> Option<&'static str> {
        if self.provider_stopped() || self.stopping_turn() {
            None
        } else if self.composer_has_draft() {
            Some("Esc")
        } else {
            Some("Stop")
        }
    }

    /// Has the Send now under way be `by` older than it is.
    #[cfg(test)]
    pub(super) fn age_send_now(&mut self, by: Duration) {
        let (_, since) = self.sending_now.as_mut().expect("a Send now is timed");
        *since = since.checked_sub(by).expect("the clock goes back that far");
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{chat_runtime, live_app_for, publish};
    use super::*;

    /// A chat with `texts` queued behind a running turn, asked to send them
    /// now.
    fn sending(texts: &[&str]) -> (Cagents, CardId, Target, Arc<ClientHandle>) {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some("sending-now"));
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        app.chat_runtime_mut(target)
            .unwrap()
            .set_visible(true)
            .unwrap();
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.ready = true;
            snapshot.busy = true;
            snapshot.capabilities.send_queued_now = true;
            snapshot.capabilities.queue_remove = true;
            snapshot.queued_messages = texts
                .iter()
                .map(|text| chat::QueuedMessage::new((*text).into(), (*text).into()))
                .collect();
            snapshot.send_now = Some(chat::SendNow::Requested);
        });
        (app, card, target, handle)
    }

    #[test]
    fn a_send_now_that_never_goes_says_so_and_how_to_have_it_back() {
        let (mut app, card, target, handle) = sending(&["First", "Second"]);
        let title = |app: &Cagents| chat_runtime(app, card).queue_title(2);
        assert_eq!(title(&app), "Queued · 2 · sending now…");
        app.chat_runtime_mut(target).unwrap().age_send_now(PATIENCE);
        assert_eq!(title(&app), "Queued · 2 · not gone yet · try Stop");
        let runtime = chat_runtime(&app, card);
        assert_eq!(
            runtime.send_now_waits().as_deref(),
            Some(
                "Claude Code hasn't taken them yet, so they still wait here. Stop asks Claude \
                 Code to end this turn and give them back."
            )
        );
        // The request still stands: asked again, they could go twice.
        assert!(!runtime.can_send_now());
        assert!(runtime.send_now_subscription().is_some());

        // Other news of the chat doesn't start the wait over.
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.detail = "Reading files".into();
        });
        assert!(chat_runtime(&app, card).send_now_overdue());
        // An answer does: the provider is getting on with it.
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.send_now = Some(chat::SendNow::Stopped);
        });
        assert_eq!(title(&app), "Queued · 2 · reply cut short, sending now…");
        app.chat_runtime_mut(target).unwrap().age_send_now(PATIENCE);
        assert_eq!(title(&app), "Queued · 2 · not gone yet · try Stop");
        // Gone, nothing is left to say or to time.
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.queued_messages.clear();
            snapshot.send_now = None;
        });
        let runtime = chat_runtime(&app, card);
        assert!(!runtime.send_now_overdue());
        assert!(runtime.send_now_subscription().is_none());
    }

    #[test]
    fn a_send_now_waiting_for_something_it_names_has_no_time_limit() {
        let (mut app, card, target, handle) = sending(&["First"]);
        app.chat_runtime_mut(target).unwrap().age_send_now(PATIENCE);
        let waits: [fn(&mut Snapshot); 3] = [
            |snapshot| snapshot.compacting = true,
            |snapshot| snapshot.detail = chat::TURN_STOPPING.into(),
            |snapshot| snapshot.send_now = Some(chat::SendNow::Delivering),
        ];
        for change in waits {
            publish(&mut app, target, &handle, |snapshot| {
                snapshot.compacting = false;
                snapshot.detail = "Working".into();
                snapshot.send_now = Some(chat::SendNow::Requested);
                change(snapshot);
            });
            let runtime = chat_runtime(&app, card);
            assert!(!runtime.send_now_overdue());
            assert!(runtime.send_now_subscription().is_none());
        }
    }

    /// A draft takes the button's place, leaving its key.
    #[test]
    fn an_overdue_send_now_names_the_control_that_is_there() {
        let (mut app, card, target, _handle) = sending(&["First"]);
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.age_send_now(PATIENCE);
        runtime.replace_draft(text_editor::Content::with_text("Something else"));
        assert_eq!(
            chat_runtime(&app, card).queue_title(1),
            "Queued · 1 · not gone yet · try Esc"
        );
    }

    /// Stop is offered to try only where a press would ask for something: the
    /// chat's status speaks for one already pressed, and without a connection
    /// nobody here knows whether the message went.
    #[test]
    fn an_overdue_send_now_offers_no_stop_that_can_do_nothing() {
        let (mut app, card, target, _handle) = sending(&["First"]);
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.age_send_now(PATIENCE);
        drop(runtime.stop_pressed(runtime.snapshot.turn_generation));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.queue_title(1), "Queued · 1 · not gone yet");
        assert_eq!(
            runtime.send_now_waits().as_deref(),
            Some("Claude Code hasn't taken it yet, so it still waits here.")
        );

        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.stopped_turn = None;
        runtime.disconnected = true;
        assert_eq!(runtime.queue_title(1), "Queued · 1 · not connected");
        assert_eq!(
            runtime.send_now_waits().as_deref(),
            Some("This chat isn't connected, so nobody can say whether it went.")
        );
    }

    #[test]
    fn an_overdue_send_now_says_when_stop_takes_a_second_press() {
        let (mut app, card, target, handle) = sending(&["First"]);
        app.chat_runtime_mut(target).unwrap().age_send_now(PATIENCE);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.capabilities.interrupt_stops_background = true;
            snapshot.subagents = vec![chat::Subagent {
                id: "child".into(),
                kind: "general-purpose".into(),
                description: "Review".into(),
                status: chat::ToolStatus::Running,
                model: None,
                waiting: false,
                detail: String::new(),
                background: true,
                items: Vec::new(),
            }];
        });
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.interrupt_casualties(), 1);
        assert!(
            runtime
                .send_now_waits()
                .unwrap()
                .ends_with("It takes a second press, as it stops background subagents too.")
        );
    }
}
