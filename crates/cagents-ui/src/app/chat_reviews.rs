//! What an automation that answers permission prompts was asked in its own
//! chat, and what came of each request, by the daemon's record.
//!
//! A shown chat of an automation is read as it appears, and again as each
//! message arrives in it, then only while something in it is being decided or
//! waits for the person. After the first time only what changed is read.
//! Another automation's chat has no such runs and reads nothing more until
//! its next message.
use super::*;
use crate::automations::prompts::runs::{self, Held, Place, PromptRun};
use crate::control::{ControlClient, ControlError};
use cosmic::iced::futures::SinkExt;
use std::hash::{Hash, Hasher};
use std::time::Duration;

/// How often a chat that is deciding is read again.
const DECIDING: Duration = Duration::from_secs(1);
/// How often one is where a request only waits for the person.
const WAITING: Duration = Duration::from_secs(5);
/// When a chat is read again after a message with nothing deciding: its run's
/// record can come just after the message itself.
const SETTLING: [Duration; 3] = [
    Duration::from_millis(150),
    Duration::from_millis(350),
    Duration::from_secs(1),
];
/// How long a new message that may be a run's waits, undrawn, for its record.
const HOLD: Duration = Duration::from_secs(1);
/// How long the daemon may take to answer, which it does from what it keeps.
const DEADLINE: Duration = Duration::from_secs(5);
/// How many of the newest runs are always read again: one's record may come
/// after the next one's.
const RECENT: usize = 3;
/// The most runs asked about again.
const MOST_HELD: usize = 64;

/// The runs of the chat `card` shows.
#[derive(Debug, Clone)]
pub struct Read {
    card: CardId,
    /// Those that are new or changed.
    runs: Vec<PromptRun>,
    /// Those read before that the daemon no longer keeps.
    gone: Vec<uuid::Uuid>,
    /// Which are still to be read, where these were some of them.
    rest: Option<Rest>,
    /// The newest message the chat had, once none up to it is to wait for its
    /// run any longer.
    newest: Option<String>,
}

/// Which of a chat's older runs are still to be read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Rest {
    #[default]
    All,
    Before(Place),
    None,
}

/// What a reader has of a chat's runs, as far as it is to be read again.
#[derive(Debug, Clone, Default)]
pub struct Known {
    runs: Vec<KnownRun>,
    rest: Rest,
}

#[derive(Debug, Clone)]
struct KnownRun {
    place: Place,
    mark: String,
    deciding: bool,
    waits: bool,
}

impl Known {
    /// Of `runs`, which are in order, oldest first.
    pub(super) fn of<'a>(runs: impl DoubleEndedIterator<Item = &'a PromptRun>, rest: Rest) -> Self {
        let mut known = runs
            .rev()
            .enumerate()
            .filter(|(back, run)| *back < RECENT || run.deciding() || run.waits())
            .map(|(_, run)| KnownRun::of(run))
            .take(MOST_HELD)
            .collect::<Vec<_>>();
        known.reverse();
        Self { runs: known, rest }
    }

    /// Takes in `read`, forgetting runs that nothing more is due of, and
    /// those `gone`.
    fn learn(&mut self, read: &[PromptRun], gone: &[uuid::Uuid]) {
        self.runs.retain(|known| {
            !gone.contains(&known.place.firing)
                && read.iter().all(|run| run.firing != known.place.firing)
        });
        self.runs.extend(read.iter().map(KnownRun::of));
        self.runs.sort_by_key(|run| run.place);
        let recent = self.runs.len().saturating_sub(RECENT);
        let mut at = 0;
        self.runs.retain(|run| {
            at += 1;
            at > recent || run.deciding || run.waits
        });
        let over = self.runs.len().saturating_sub(MOST_HELD);
        self.runs.drain(..over);
    }

    /// Asks for what changed since, or `None` before anything was read.
    fn news(&self, agent: crate::model::AgentId) -> Option<runs::Request> {
        if self.runs.is_empty() && self.rest != Rest::None {
            return None;
        }
        let recent = self.runs.len().saturating_sub(RECENT);
        Some(runs::Request {
            since_ms: self.runs.get(recent).map(|run| run.place.at_ms),
            held: self
                .runs
                .iter()
                .map(|run| Held {
                    firing: run.place.firing,
                    mark: run.mark.clone(),
                })
                .collect(),
            ..runs::Request::all(agent)
        })
    }

    /// Asks for the next page of older runs, while there are any.
    fn older(&self, agent: crate::model::AgentId) -> Option<runs::Request> {
        let before = match self.rest {
            Rest::All => None,
            Rest::Before(place) => Some(place),
            Rest::None => return None,
        };
        Some(runs::Request {
            before,
            ..runs::Request::all(agent)
        })
    }

    /// How long until it is read again, the `read`th time since the last
    /// message; `None` for not before the next one.
    fn wait(&self, read: usize) -> Option<Duration> {
        if self.runs.iter().any(|run| run.deciding) {
            return Some(DECIDING);
        }
        SETTLING
            .get(read)
            .copied()
            .or_else(|| self.runs.iter().any(|run| run.waits).then_some(WAITING))
    }
}

impl KnownRun {
    fn of(run: &PromptRun) -> Self {
        Self {
            place: run.place(),
            mark: run.mark.clone(),
            deciding: run.deciding(),
            waits: run.waits(),
        }
    }
}

/// A shown chat to read, which its newest message starts anew.
#[derive(Clone)]
struct Watched {
    card: CardId,
    newest: Option<String>,
    known: Known,
}

impl Watched {
    fn read(&self, runs: Vec<PromptRun>, rest: Option<Rest>) -> Read {
        Read {
            card: self.card,
            runs,
            gone: Vec::new(),
            rest,
            newest: None,
        }
    }

    /// Lets every message there was show, whatever the reading comes to.
    fn released(&self) -> Read {
        Read {
            newest: self.newest.clone(),
            ..self.read(Vec::new(), None)
        }
    }
}

impl Hash for Watched {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self.card, &self.newest).hash(state);
    }
}

impl Cagents {
    pub(super) fn chat_reviews_subscription(&self) -> Subscription<Message> {
        if self.refresh_ui.is_occluded() {
            return Subscription::none();
        }
        let watched = self.cards.iter().filter_map(|(card, runtime)| {
            let CardRuntime::Chat(runtime) = runtime else {
                return None;
            };
            (runtime.is_visible() && self.automation_for_card(*card).is_some()).then(|| Watched {
                card: *card,
                newest: runtime.newest_sent().map(str::to_owned),
                known: runtime.runs_known(),
            })
        });
        Subscription::batch(
            watched
                .map(|watched| Subscription::run_with(watched, |watched| stream(watched.clone()))),
        )
        .map(Message::ChatReviews)
    }

    pub(super) fn chat_reviews_read(&mut self, mut read: Read) -> Task<Message> {
        self.name_chats(&mut read.runs);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&read.card) {
            runtime.forget_runs(&read.gone);
            runtime.show_runs(read.runs, read.rest, read.newest);
        }
        Task::none()
    }

    /// Whether `card` shows the chat of an automation that answers prompts, or
    /// of one not listed yet, which may.
    pub(super) fn may_answer_prompts(&self, card: CardId) -> bool {
        self.automation_for_card(card).is_some_and(|automation| {
            self.automation_ui
                .summaries()
                .iter()
                .find(|row| row.id == automation)
                .is_none_or(|row| {
                    row.event
                        .as_ref()
                        .is_some_and(crate::automations::When::answers_prompts)
                })
        })
    }

    /// Gives the chats here that asked in `runs` their titles, where a record
    /// is from before those were kept in it.
    fn name_chats(&self, runs: &mut [PromptRun]) {
        // A device names its sessions itself, so one of them may be called as
        // one here is.
        for asked in runs
            .iter_mut()
            .flat_map(|run| &mut run.prompts)
            .map(|prompt| &mut prompt.asked)
            .filter(|asked| asked.chat.is_none() && asked.device.is_none())
        {
            asked.chat = self
                .durable
                .cards
                .iter()
                .find(|card| {
                    card.existence.is_open()
                        && notification_ui::card_session(card) == Some(asked.session)
                })
                .map(|card| self.card_display_title(card).to_owned());
        }
    }
}

fn stream(watched: Watched) -> impl cosmic::iced::futures::Stream<Item = Read> {
    cosmic::iced::stream::channel(1, async move |mut output| {
        // Dropped with this stream, before `receiver` as `chat_activity` has
        // it, so a waiting reader ends at once and doesn't read for nobody.
        let (_listening, stopped) = std::sync::mpsc::channel::<()>();
        let (sender, receiver) = async_channel::bounded(1);
        let release = tokio::time::Instant::now() + HOLD;
        let reading = watched.clone();
        // One that couldn't start drops `sender`, which reads as its end.
        let _ = std::thread::Builder::new()
            .name("cagents-chat-reviews".into())
            .spawn(move || {
                let mut known = reading.known.clone();
                while !sender.is_closed() {
                    match poll(&reading, &mut known, &sender, &stopped) {
                        Ok(()) => return,
                        // One too old to say, or that won't, is asked again
                        // at the chat's next message.
                        Err(error) if super::pull_request_ui::refusal_delay(&error).is_some() => {
                            return;
                        }
                        Err(_) => crate::daemon_health::wait_to_retry(|| sender.is_closed()),
                    }
                }
            });
        let mut holding = true;
        loop {
            let read = if holding {
                tokio::time::timeout_at(release, receiver.recv())
                    .await
                    .ok()
                    .and_then(Result::ok)
            } else {
                receiver.recv().await.ok()
            };
            let read = match read {
                Some(read) => read,
                None if holding => {
                    holding = false;
                    watched.released()
                }
                None => break,
            };
            if output.send(read).await.is_err() {
                return;
            }
        }
        // Nothing more is due until the chat's next message.
        std::future::pending::<()>().await;
    })
}

/// Reads `watched` until nothing in it is being decided or waits, sending what
/// is new or changed since `known`.
fn poll(
    watched: &Watched,
    known: &mut Known,
    sender: &async_channel::Sender<Read>,
    stopped: &std::sync::mpsc::Receiver<()>,
) -> Result<(), ControlError> {
    // Never start a daemon merely to read it.
    let socket = crate::terminal::ipc::daemon_socket_path().map_err(ControlError::Connect)?;
    let mut client = ControlClient::connect(&socket)?;
    let mut page = |request| {
        client.prompt_runs(
            crate::agent_execution::Authority::default(),
            request,
            DEADLINE,
        )
    };
    let agent = crate::model::AgentId::from_uuid(watched.card.as_uuid());
    for read in 0.. {
        // Sent whole, or a reader starting over would take the newest of it
        // for all of it.
        let mut news = Vec::new();
        let mut gone = Vec::new();
        let mut next = known.news(agent);
        while let Some(request) = next {
            let Some(page) = page(request.clone())? else {
                return Ok(());
            };
            news.splice(0..0, page.runs);
            // Each page names all of them.
            gone = page.gone;
            next = page.older.map(|older| runs::Request {
                before: Some(older),
                ..request
            });
        }
        if !news.is_empty() || !gone.is_empty() {
            known.learn(&news, &gone);
            let read = Read {
                gone,
                ..watched.read(news, None)
            };
            if sender.send_blocking(read).is_err() {
                return Ok(());
            }
        }
        while let Some(request) = known.older(agent) {
            let Some(page) = page(request)? else {
                return Ok(());
            };
            known.learn(&page.runs, &[]);
            known.rest = page.older.map_or(Rest::None, Rest::Before);
            let read = watched.read(page.runs, Some(known.rest));
            if sender.send_blocking(read).is_err() {
                return Ok(());
            }
        }
        let Some(wait) = known.wait(read) else {
            return Ok(());
        };
        let _ = stopped.recv_timeout(wait);
        if sender.is_closed() {
            return Ok(());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automations::prompts::{
        Decision,
        runs::{Asked, Prompt, Stand, Waits},
    };

    fn run(at_ms: u64, stand: Stand) -> PromptRun {
        let decision: Decision = serde_json::from_value(serde_json::json!({
            "id": uuid::Uuid::new_v4(),
            "session": crate::model::TerminalId::new(),
            "request_id": "request",
            "prompt": "Run a command",
            "outcome": "Deferred",
            "action": null,
            "reason": "",
            "at_ms": at_ms,
            "reviewer": null,
        }))
        .unwrap();
        PromptRun {
            firing: uuid::Uuid::new_v4(),
            at_ms,
            sent: None,
            mark: format!("{at_ms} {stand:?}"),
            prompts: vec![Prompt {
                asked: Asked::recorded_in(&decision),
                stand,
                waits: Waits::No,
                again: false,
            }],
        }
    }

    fn asks_about(known: &Known) -> (Option<u64>, usize) {
        let request = known.news(crate::model::AgentId::new()).unwrap();
        (request.since_ms, request.held.len())
    }

    /// However many runs a chat has, only the newest and those that may still
    /// change are asked about again.
    #[test]
    fn only_what_may_change_is_read_again() {
        let mut runs: Vec<_> = (0..200).map(|at| run(at, Stand::Unknown)).collect();
        runs[7].prompts[0].stand = Stand::Deciding;
        runs[50].prompts[0].waits = Waits::NotKnownYet;
        let mut known = Known::of(runs.iter(), Rest::None);
        assert_eq!(asks_about(&known), (Some(197), 5));
        assert_eq!(known.wait(100), Some(DECIDING));

        runs[7].prompts[0].stand = Stand::Failed("Lost".into());
        known.learn(&runs[7..8], &[]);
        assert_eq!(asks_about(&known), (Some(197), 4));
        assert_eq!(known.wait(0), Some(SETTLING[0]));
        assert_eq!(known.wait(100), Some(WAITING), "it may wait for the person");
        runs[50].prompts[0].waits = Waits::Yes;
        known.learn(&runs[50..51], &[]);
        assert_eq!(known.wait(100), Some(WAITING), "it waits for the person");
        let mut pruned = known.clone();
        pruned.learn(&[], &[runs[50].firing]);
        assert_eq!(pruned.wait(100), None);
        runs[50].prompts[0].waits = Waits::No;
        known.learn(&runs[50..51], &[]);
        assert_eq!(known.wait(100), None);
    }

    /// A chat is read whole, a page after another, before only its news are;
    /// one without runs is still asked for its first.
    #[test]
    fn a_chat_is_read_whole_once() {
        let agent = crate::model::AgentId::new();
        let mut known = Known::default();
        assert_eq!(known.news(agent), None);
        assert_eq!(known.older(agent), Some(runs::Request::all(agent)));
        let newest = run(100, Stand::Unknown);
        known.learn(std::slice::from_ref(&newest), &[]);
        known.rest = Rest::Before(newest.place());
        assert_eq!(known.older(agent).unwrap().before, Some(newest.place()));
        known.rest = Rest::None;
        assert_eq!(known.older(agent), None);

        let empty = Known {
            rest: Rest::None,
            ..Known::default()
        };
        assert_eq!(empty.news(agent), Some(runs::Request::all(agent)));
    }

    /// A device's session may be called as one here is.
    #[test]
    fn a_device_never_takes_the_title_of_a_chat_here() {
        let app = crate::app::tests::context_inspector_test_app(true);
        let session = notification_ui::card_session(&app.durable.cards[0]).unwrap();
        let mut here = run(1, Stand::Unknown);
        here.prompts[0].asked.session = session;
        let mut there = here.clone();
        there.prompts[0].asked.device = Some("laptop".into());
        let mut runs = [here, there];
        app.name_chats(&mut runs);
        let named = runs.map(|run| run.prompts[0].asked.chat.is_some());
        assert_eq!(named, [true, false]);
    }
}
