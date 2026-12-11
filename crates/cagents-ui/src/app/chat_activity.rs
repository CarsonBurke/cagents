//! What a conversation set going through cagents, as its inspector lists it
//! beside the provider's own subagents and schedule: the agents it started,
//! and the automations it asked for, that run in it, or that start in its
//! channel.
//!
//! The daemon answers each read on request, so a mounted inspector's
//! conversation is read again every [`INTERVAL`] from a thread of its own,
//! and only a reading that differs from the last reaches the window. An
//! inspector that is closed or scrolled away reads nothing.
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
pub(in crate::app) struct Listing {
    /// Newest first.
    pub children: Vec<Child>,
    /// The conversation started more agents than were listed.
    pub children_truncated: bool,
    /// Already ordered: those it requested, those that run in it, then
    /// those of its channel, each soonest first.
    pub automations: Vec<RelatedAutomation>,
    pub automations_truncated: bool,
}

impl Listing {
    fn of(children: Option<Children>, automations: Option<RelatedAutomations>) -> Self {
        let (children, children_truncated) =
            children.map_or_else(Default::default, |read| (read.children, read.truncated));
        let (automations, automations_truncated) =
            automations.map_or_else(Default::default, |read| (read.automations, read.truncated));
        Self {
            children,
            children_truncated,
            automations,
            automations_truncated,
        }
    }

    pub(in crate::app) fn is_empty(&self) -> bool {
        self.children.is_empty() && self.automations.is_empty()
    }
}

/// A new reading of `conversation`.
#[derive(Debug, Clone)]
pub(in crate::app) struct Read {
    pub conversation: TerminalId,
    pub listing: Arc<Listing>,
}

impl Cagents {
    /// The mounted inspectors' conversations, each read on its own thread.
    /// Two panes showing one conversation share its reads.
    pub(super) fn chat_activity_subscription(&self) -> Subscription<Message> {
        let mut conversations: Vec<TerminalId> = self.watched_conversations().collect();
        conversations.sort_unstable();
        conversations.dedup();
        Subscription::batch(conversations.into_iter().map(subscription)).map(Message::ChatActivity)
    }

    /// Opens the Automations pane on automation `id`. An automation being
    /// written there is left as it is, rather than replaced unsaved.
    pub(super) fn open_automation(&mut self, id: uuid::Uuid) -> Task<Message> {
        let open = self.open_automations();
        if self.automation_ui.has_draft() {
            self.status = Some(TransientNotice::warning(
                "Finish or discard the automation you are editing to open another.",
            ));
            return open;
        }
        Task::batch([
            open,
            self.update_automation_ui(crate::automation_ui::Action::Select(id)),
        ])
    }

    /// Gives every chat pane showing the read conversation its listing.
    pub(super) fn chat_activity_read(&mut self, read: Read) {
        for runtime in self.cards.values_mut() {
            if let CardRuntime::Chat(runtime) = runtime
                && runtime.session.id == read.conversation
            {
                runtime.set_activity(read.listing.clone());
            }
        }
    }
}

fn subscription(conversation: TerminalId) -> Subscription<Read> {
    Subscription::run_with(conversation, |conversation| stream(*conversation))
}

fn stream(conversation: TerminalId) -> impl cosmic::iced::futures::Stream<Item = Read> {
    cosmic::iced::stream::channel(1, async move |mut output| {
        let (sender, receiver) = async_channel::bounded(1);
        let spawned = std::thread::Builder::new()
            .name("cagents-chat-activity".into())
            .spawn(move || {
                let mut last = None;
                while !sender.is_closed() {
                    let delay = match poll(conversation, &sender, &mut last) {
                        Ok(delay) => delay,
                        // What was listed stays listed while the daemon is
                        // away; it is read again once it answers.
                        Err(_) => crate::daemon_health::retry_delay(),
                    };
                    pause(&sender, delay);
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

/// Sleeps for `delay`, waking early once nobody listens.
fn pause(sender: &async_channel::Sender<Read>, delay: Duration) {
    const STEP: Duration = Duration::from_millis(250);
    let mut left = delay;
    while !left.is_zero() && !sender.is_closed() {
        let step = left.min(STEP);
        std::thread::sleep(step);
        left -= step;
    }
}

/// Reads `conversation` on one connection until it fails, sending each
/// listing that differs from `last`. Returns how long to wait before
/// connecting again.
fn poll(
    conversation: TerminalId,
    sender: &async_channel::Sender<Read>,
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
        pause(sender, INTERVAL);
    }
}
