//! What a conversation set going through cagents, as its inspector lists it
//! beside the provider's own subagents and schedule: the agents it started,
//! and the automations it asked for, that run in it, or that start in its
//! channel.
//!
//! The daemon answers each read on request, so a mounted inspector's
//! conversation is read again every [`INTERVAL`] from a thread of its own,
//! and only a reading that differs from the last reaches the window. An
//! inspector that is closed or scrolled away, or whose window is hidden, reads
//! nothing.
use super::*;
use crate::agent_execution::children::{Child, Children, MAX_LISTED};
use crate::automations::{RelatedAutomation, RelatedAutomations};
use cosmic::iced::futures::SinkExt;
use std::time::Duration;

/// How often a mounted inspector's conversation is read again.
const INTERVAL: Duration = Duration::from_secs(2);
/// How often a daemon that cannot answer these reads is asked again: it
/// gains them only by being replaced, which drops the connection anyway.
const UNSUPPORTED_INTERVAL: Duration = Duration::from_secs(60);

/// One conversation's agents and automations, as the daemon last listed
/// them. Empty until the first reading, and from a daemon that predates
/// these reads.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Listing {
    /// Newest first.
    pub children: Vec<Child>,
    /// The conversation started more agents than were listed.
    pub children_truncated: bool,
    /// Already ordered: those it requested, those that run in it, then
    /// those of its channel, each soonest first.
    pub automations: Vec<RelatedAutomation>,
    pub automations_truncated: bool,
}

/// How much of what a started agent said last its row's hover shows.
const SAID_CHARS: usize = 240;

/// The start of `text`, trimmed, ending in an ellipsis when it goes on.
fn preview(text: &mut String, more: bool) {
    let trimmed = text.trim();
    let mut chars = trimmed.char_indices();
    let cut = chars.nth(SAID_CHARS).map(|(at, _)| at);
    let mut short = trimmed[..cut.unwrap_or(trimmed.len())]
        .trim_end()
        .to_owned();
    if cut.is_some() || (more && !short.is_empty()) {
        short.push('…');
    }
    *text = short;
}

impl Listing {
    /// The listing of these reads, with each agent's report and diagnostic
    /// cut here, off the window's thread, to what its row's hover shows.
    fn of(children: Option<Children>, automations: Option<RelatedAutomations>) -> Self {
        let (mut children, children_truncated) =
            children.map_or_else(Default::default, |read| (read.children, read.truncated));
        for child in &mut children {
            preview(&mut child.run.report, child.run.report_truncated);
            if let Some(diagnostic) = &mut child.run.diagnostic {
                preview(diagnostic, false);
            }
        }
        let (automations, automations_truncated) =
            automations.map_or_else(Default::default, |read| (read.automations, read.truncated));
        Self {
            children,
            children_truncated,
            automations,
            automations_truncated,
        }
    }
}

/// A new reading of `conversation`.
#[derive(Debug, Clone)]
pub struct Read {
    pub conversation: TerminalId,
    pub listing: Arc<Listing>,
}

impl Cagents {
    /// The mounted inspectors' conversations, each read on its own thread.
    /// Two panes showing one conversation share its reads. A hidden window
    /// reads nothing: only the inspector shows this, and coming back into
    /// view starts the reader, which reads at once.
    pub(super) fn chat_activity_subscription(&self) -> Subscription<Message> {
        if self.refresh_ui.is_occluded() {
            return Subscription::none();
        }
        let mut conversations: Vec<TerminalId> = self.watched_conversations().collect();
        conversations.sort_unstable();
        conversations.dedup();
        Subscription::batch(conversations.into_iter().map(subscription)).map(Message::ChatActivity)
    }

    /// Gives every chat pane showing the read conversation its listing.
    pub(super) fn chat_activity_read(&mut self, read: Read) -> Task<Message> {
        for runtime in self.cards.values_mut() {
            if let CardRuntime::Chat(runtime) = runtime
                && runtime.session.id == read.conversation
            {
                runtime.set_activity(read.listing.clone());
            }
        }
        let owner_bot = read
            .listing
            .automations
            .iter()
            .find(|row| row.relation == crate::automations::Relation::RunsHere)
            .map(|row| row.id);
        if let Some(bot_id) = owner_bot {
            self.sync_sidebar_bots();
            if !self.bot_inspector.cache.contains_key(&bot_id) {
                return self.ensure_bot_loaded(bot_id);
            }
        }
        Task::none()
    }
}

fn subscription(conversation: TerminalId) -> Subscription<Read> {
    Subscription::run_with(conversation, |conversation| stream(*conversation))
}

fn stream(conversation: TerminalId) -> impl cosmic::iced::futures::Stream<Item = Read> {
    cosmic::iced::stream::channel(1, async move |mut output| {
        // Dropped with this stream, which ends the reader's wait at once.
        // Declared first so that it drops last: the reader it wakes then finds
        // `receiver` already gone, and doesn't read once more for nobody.
        let (_listening, stopped) = std::sync::mpsc::channel::<()>();
        let (sender, receiver) = async_channel::bounded(1);
        let spawned = std::thread::Builder::new()
            .name("cagents-chat-activity".into())
            .spawn(move || {
                let mut last = None;
                while !sender.is_closed() {
                    let delay = match poll(conversation, &sender, &stopped, &mut last) {
                        Ok(delay) => Some(delay),
                        Err(error) => super::pull_request_ui::refusal_delay(&error),
                    };
                    match delay {
                        Some(delay) => pause(&stopped, delay),
                        // What was listed stays listed while the daemon is
                        // away; it is read again once it answers.
                        None => crate::daemon_health::wait_to_retry(|| sender.is_closed()),
                    }
                }
            });
        if spawned.is_err() {
            return;
        }
        while let Ok(read) = receiver.recv().await {
            if output.send(read).await.is_err() {
                break;
            }
        }
    })
}

/// Waits for `delay`, or until nobody listens.
fn pause(stopped: &std::sync::mpsc::Receiver<()>, delay: Duration) {
    // Nothing is ever sent: only the listener going away ends the wait.
    let _ = stopped.recv_timeout(delay);
}

/// Reads `conversation` on one connection until it fails, sending each
/// listing that differs from `last`. Returns how long to wait before
/// connecting again.
fn poll(
    conversation: TerminalId,
    sender: &async_channel::Sender<Read>,
    stopped: &std::sync::mpsc::Receiver<()>,
    last: &mut Option<Arc<Listing>>,
) -> Result<Duration, crate::control::ControlError> {
    // Never start a daemon merely to read it.
    let socket = crate::terminal::ipc::daemon_socket_path()
        .map_err(crate::control::ControlError::Connect)?;
    let mut client = crate::control::ControlClient::connect(&socket)?;
    loop {
        if sender.is_closed() {
            return Ok(Duration::ZERO);
        }
        let children = client.chat_children(
            crate::agent_execution::Authority::default(),
            conversation,
            MAX_LISTED,
        )?;
        let automations =
            client.chat_automations(crate::agent_execution::Authority::default(), conversation)?;
        let supported = children.is_some() || automations.is_some();
        let listing = Listing::of(children, automations);
        if last.as_deref() != Some(&listing) {
            let listing = Arc::new(listing);
            *last = Some(listing.clone());
            if sender
                .send_blocking(Read {
                    conversation,
                    listing,
                })
                .is_err()
            {
                return Ok(Duration::ZERO);
            }
        }
        if !supported {
            return Ok(UNSUPPORTED_INTERVAL);
        }
        pause(stopped, INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daemon that predates these reads answers neither, which lists
    /// nothing rather than failing.
    #[test]
    fn a_daemon_without_these_reads_lists_nothing() {
        assert_eq!(Listing::of(None, None), Listing::default());
    }

    /// Closing an inspector ends its reader's wait, however long it is.
    #[test]
    fn a_reader_stops_waiting_once_nobody_listens() {
        let (listening, stopped) = std::sync::mpsc::channel();
        let waiting = std::thread::spawn(move || pause(&stopped, UNSUPPORTED_INTERVAL));
        let dropped = std::time::Instant::now();
        drop(listening);
        waiting.join().unwrap();
        assert!(dropped.elapsed() < UNSUPPORTED_INTERVAL / 2);
    }

    /// What an agent said reaches the window cut to what its row's hover
    /// shows, and marked when it went on.
    #[test]
    fn a_report_is_cut_to_what_its_hover_shows() {
        let mut long = format!("  {}  ", "é".repeat(SAID_CHARS + 10));
        preview(&mut long, false);
        assert_eq!(long.chars().count(), SAID_CHARS + 1);
        assert!(long.ends_with('…') && long.starts_with('é'));

        let mut short = " Done. ".to_owned();
        preview(&mut short, false);
        assert_eq!(short, "Done.");
        preview(&mut short, true);
        assert_eq!(short, "Done.…");

        let mut empty = "   ".to_owned();
        preview(&mut empty, true);
        assert_eq!(empty, "");
    }

    /// Opening a related automation shows it, though Automations was never
    /// opened; replaces an untouched draft there; and leaves unsaved work
    /// to the pane's own dialog.
    #[test]
    fn opening_an_automation_leaves_unsaved_work_to_the_pane() {
        use crate::automation_ui::{Action, Field};
        let mut app = crate::app::tests::context_inspector_test_app(false);
        // The list a restored pane reads first is still on its way.
        drop(app.automation_ui.update(Action::Refresh));
        drop(app.open_automation(uuid::Uuid::new_v4()));
        assert!(
            app.automation_ui.showing_for_test(),
            "the automation is read, not held back behind the list"
        );
        app.automation_ui.show_automation_for_test();
        drop(app.automation_ui.update(Action::New));
        assert!(app.automation_ui.has_draft());
        drop(app.open_automation(uuid::Uuid::new_v4()));
        assert!(
            !app.automation_ui.has_draft(),
            "an untouched draft gives way"
        );
        app.automation_ui.show_automation_for_test();
        drop(app.automation_ui.update(Action::New));
        drop(
            app.automation_ui
                .update(Action::Field(Field::Name, "Unsaved".into())),
        );
        drop(app.open_automation(uuid::Uuid::new_v4()));
        assert!(app.automation_ui.has_draft());
        assert!(app.automation_ui.draft_dialog_open());
    }
}
