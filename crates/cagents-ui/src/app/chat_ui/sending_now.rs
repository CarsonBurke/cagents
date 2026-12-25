//! How long the messages of a Send now have been on their way. The provider
//! may never say what became of them, so after [`PATIENCE`] the queue says
//! they haven't gone and how to have them back.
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

    /// What ends the turn that overdue messages wait behind, and has all
    /// that can come back do so: Stop, or its key where a draft has the
    /// button's place.
    pub(super) fn overdue_way_out(&self) -> &'static str {
        if self.composer_has_draft() {
            "Esc"
        } else {
            "Stop"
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
        assert_eq!(
            title(&app),
            "Queued · 2 · not gone yet · Stop brings them back"
        );
        let runtime = chat_runtime(&app, card);
        assert_eq!(
            runtime.send_now_waits().as_deref(),
            Some(
                "Claude Code hasn't taken them yet, so they still wait here. Press Stop to end \
                 this turn and have them back in the message box, or take them back one by one."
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
        assert_eq!(
            title(&app),
            "Queued · 2 · not gone yet · Stop brings them back"
        );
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
            "Queued · 1 · hasn't gone yet · Esc brings it back"
        );
    }
}
