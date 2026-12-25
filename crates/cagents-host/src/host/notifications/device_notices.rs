//! Notices of other computers that this computer's desktop shows; see
//! [`crate::terminal_ipc::named::ShowDeviceNotices`].
//!
//! A device can make a notice appear here, and nothing else: its text passes
//! the same bounds as this computer's own, it always carries the name this
//! computer gave the device, and a click goes only to the window that works
//! with the device, which looks the notice up in the device's own list. No
//! notice reaches this computer's attention journal, sessions or phone.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::mpsc::{Receiver, Sender, channel},
    time::Instant,
};

use uuid::Uuid;

use super::{super::state::ClientId, DesktopBackend, Toast, batching, remove, send};
use crate::notifications::{Event, Preferences, Snapshot, Target, presentation};

/// What one window asks this desktop to show.
pub(in crate::host) struct Claim {
    pub device: String,
    /// The slot of the window a click opens.
    pub window: String,
    pub notices: Vec<(Uuid, Event)>,
}

/// Whether a claim is on the desktop: the notices this computer's settings
/// leave out of it, or why the desktop shows none.
pub(in crate::host) type Outcome = Result<Vec<Uuid>, String>;

/// One notice on this desktop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Posted {
    pub notice: Uuid,
    pub window: String,
    /// Whether it quotes the conversation. `None` for one an earlier daemon
    /// posted, until this computer's settings say: its window doesn't claim
    /// one was left there that they no longer let quote.
    pub quotes: Option<bool>,
}

#[derive(Default)]
pub(super) struct DeviceNotices {
    claims: BTreeMap<ClientId, Claim>,
    /// By desktop identity, which a conversation keeps from notice to notice.
    posted: BTreeMap<Uuid, Posted>,
    /// What an earlier daemon may have left on the desktop, by the same
    /// identity, and when to take off what no window has claimed of it.
    left: BTreeSet<Uuid>,
    left_due: Option<Instant>,
    /// What of it was taken off. Its window may still be open, its device out
    /// of reach, and name it as shown once the device is back.
    taken_off: BTreeSet<Uuid>,
    /// Windows waiting to hear whether their claim is on the desktop.
    waiting: Vec<(ClientId, Sender<Outcome>)>,
}

/// The steps from what this desktop shows to what it should.
#[derive(Default)]
pub(super) struct Steps {
    remove: Vec<Uuid>,
    post: Vec<(Toast, Posted)>,
    declined: Vec<(ClientId, Uuid)>,
    pub waiting: Vec<(ClientId, Sender<Outcome>)>,
}

impl Steps {
    pub(super) fn answer(&mut self, outcome: &Result<(), String>) {
        for (client, waiting) in self.waiting.drain(..) {
            let declined = self
                .declined
                .iter()
                .filter(|(owner, _)| *owner == client)
                .map(|(_, notice)| *notice)
                .collect();
            // A window that gave up waiting has nothing left to hear.
            let _ = waiting.send(outcome.clone().map(|()| declined));
        }
    }

    /// The toasts these put on the desktop.
    pub(super) fn toasts(&self) -> impl Iterator<Item = Uuid> {
        self.post.iter().map(|(toast, _)| toast.id)
    }

    /// Whether a desktop is needed: also to answer a window that has nothing
    /// to show yet and asks whether it could.
    pub(super) fn need_desktop(&self) -> bool {
        !self.remove.is_empty() || !self.post.is_empty() || !self.waiting.is_empty()
    }
}

/// Apart from this computer's own conversations, whatever a device calls its.
fn desktop_id(device: &str, target: &Target) -> Uuid {
    batching::desktop_id_for_key(&format!("device:{device}:{}", target.storage_key()))
}

impl DeviceNotices {
    /// Replaces what `client` shows. `posted` names the notices an earlier
    /// daemon already put on this desktop; those taken off since show again.
    pub(super) fn claim(
        &mut self,
        client: ClientId,
        claim: Claim,
        posted: &[Uuid],
    ) -> Receiver<Outcome> {
        for (notice, event) in &claim.notices {
            let id = desktop_id(&claim.device, &event.target);
            if posted.contains(notice) && !self.taken_off.contains(&id) {
                self.posted.entry(id).or_insert_with(|| Posted {
                    notice: *notice,
                    window: claim.window.clone(),
                    quotes: None,
                });
            }
        }
        self.claims.insert(client, claim);
        let (sender, receiver) = channel();
        self.waiting.push((client, sender));
        receiver
    }

    /// `client` closed: its notices leave the desktop. Whether it had any.
    pub(super) fn forget(&mut self, client: ClientId) -> bool {
        self.claims.remove(&client).is_some()
    }

    pub(super) fn posted(&self, id: Uuid) -> Option<Posted> {
        self.posted.get(&id).cloned()
    }

    /// An earlier daemon may have left the toasts `left` on the desktop. The
    /// windows that asked for them have until `due` to come back.
    pub(super) fn left_behind(&mut self, left: BTreeSet<Uuid>, due: Instant) {
        self.left = left;
        self.left_due = Some(due);
    }

    /// When what an earlier daemon left is next looked at.
    pub(super) fn left_due(&self) -> Option<Instant> {
        self.left_due
            .filter(|due| !self.left.is_empty() && *due > Instant::now())
    }

    /// What an earlier daemon left that no window named in time.
    fn abandoned(&self) -> impl Iterator<Item = &Uuid> {
        let due = self.left_due.is_some_and(|due| due <= Instant::now());
        self.left
            .iter()
            .filter(move |id| due && !self.posted.contains_key(id))
    }

    /// Whether a notice nobody claims is still on the desktop.
    pub(super) fn has_stale(&self) -> bool {
        let mut shown = self.posted.keys().chain(self.abandoned()).peekable();
        shown.peek().is_some() && {
            let claimed: Vec<Uuid> = self
                .claims
                .values()
                .flat_map(|claim| {
                    claim
                        .notices
                        .iter()
                        .map(|(_, event)| desktop_id(&claim.device, &event.target))
                })
                .collect();
            shown.any(|id| !claimed.contains(id))
        }
    }

    /// What to do to this desktop, by this computer's own preferences and
    /// notices.
    pub(super) fn steps(&mut self, policy: &Preferences, own: &Snapshot) -> Steps {
        let mut wanted = BTreeMap::new();
        let mut declined = Vec::new();
        for (client, claim) in &self.claims {
            for (notice, event) in &claim.notices {
                if !policy.allows(event.evidence.kind, false) {
                    declined.push((*client, *notice));
                    continue;
                }
                // Both computers may follow the same GitHub account. One
                // review request is one notice here.
                let duplicate = matches!(event.target, Target::PullRequest(_))
                    && own
                        .notices
                        .iter()
                        .any(|own| own.event.target.storage_key() == event.target.storage_key());
                if duplicate {
                    continue;
                }
                wanted
                    .entry(desktop_id(&claim.device, &event.target))
                    .or_insert((claim, *notice, event));
            }
        }
        let remove = self
            .posted
            .keys()
            .chain(self.abandoned())
            .filter(|id| !wanted.contains_key(id))
            .copied()
            .collect();
        let post = wanted
            .into_iter()
            .filter_map(|(id, (claim, notice, event))| {
                let quotes = policy.message_previews && event.content.is_some();
                if let Some(current) = self
                    .posted
                    .get_mut(&id)
                    .filter(|current| current.notice == notice)
                {
                    let quoted = *current.quotes.get_or_insert(quotes);
                    // Turning previews off, here or there, takes back what a
                    // notice quotes. Turning them on announces nothing again.
                    if quotes || !quoted {
                        // Two windows can work with one device.
                        current.window.clone_from(&claim.window);
                        return None;
                    }
                }
                Some((
                    Toast {
                        id,
                        opens: id,
                        message: presentation::device_message(
                            event,
                            policy.message_previews,
                            &claim.device,
                        ),
                    },
                    Posted {
                        notice,
                        window: claim.window.clone(),
                        quotes: Some(quotes),
                    },
                ))
            })
            .collect();
        Steps {
            remove,
            post,
            declined,
            waiting: std::mem::take(&mut self.waiting),
        }
    }
}

/// Carries out `steps`, noting each on `notices` once the desktop took it.
/// Stops at the first the desktop refuses.
pub(super) async fn carry_out(
    steps: &Steps,
    backend: &DesktopBackend,
    receives_actions: bool,
    mut noted: impl FnMut(Uuid, Option<Posted>),
) -> Result<(), String> {
    for id in &steps.remove {
        remove(backend, *id).await?;
        noted(*id, None);
    }
    for (toast, posted) in &steps.post {
        send(backend, toast, receives_actions).await?;
        noted(toast.id, Some(posted.clone()));
    }
    Ok(())
}

impl DeviceNotices {
    pub(super) fn note(&mut self, id: Uuid, posted: Option<Posted>) {
        let left = self.left.remove(&id);
        if let Some(posted) = posted {
            self.taken_off.remove(&id);
            self.posted.insert(id, posted);
        } else {
            self.posted.remove(&id);
            if left {
                self.taken_off.insert(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::TerminalId,
        notifications::{Content, Evidence, Kind, Notice},
    };

    const WINDOW: ClientId = 1;
    const OTHER: ClientId = 2;

    fn event(target: Target, kind: Kind) -> Event {
        Event {
            target,
            source_session: None,
            provider: Some(crate::agent::Provider::Codex),
            directory: Some("/srv/project".into()),
            destination: None,
            evidence: Evidence {
                key: "turn".into(),
                kind,
            },
            content: Some(Content {
                conversation: "Fix the parser".into(),
                preview: "It is fixed".into(),
                request: None,
            }),
        }
    }

    fn claim(device: &str, notices: &[(Uuid, Event)]) -> Claim {
        Claim {
            device: device.into(),
            window: format!("device-{device}"),
            notices: notices.to_vec(),
        }
    }

    /// Shows everything the steps ask for, as a working desktop would.
    fn settle(notices: &mut DeviceNotices, policy: &Preferences, own: &Snapshot) -> Steps {
        let steps = notices.steps(policy, own);
        for id in &steps.remove {
            notices.note(*id, None);
        }
        for (toast, posted) in &steps.post {
            notices.note(toast.id, Some(posted.clone()));
        }
        steps
    }

    fn titles(steps: &Steps) -> Vec<&str> {
        steps
            .post
            .iter()
            .map(|(toast, _)| toast.message.title.as_str())
            .collect()
    }

    #[test]
    fn a_devices_notice_names_the_device_and_opens_its_window() {
        let policy = Preferences::default();
        let own = Snapshot::default();
        let mut notices = DeviceNotices::default();
        let session = Target::Session(TerminalId::new());
        let first = (Uuid::new_v4(), event(session.clone(), Kind::Waiting));
        drop(notices.claim(
            WINDOW,
            claim("build-host", std::slice::from_ref(&first)),
            &[],
        ));
        let steps = settle(&mut notices, &policy, &own);
        assert_eq!(titles(&steps), ["build-host · Codex · project"]);
        assert!(
            !steps.post[0].0.message.body.contains("It is fixed"),
            "previews are off here"
        );
        let shown = steps.post[0].0.id;
        assert_ne!(shown, batching::desktop_id(&session), "not a session here");
        assert_eq!(
            notices.posted(shown),
            Some(Posted {
                notice: first.0,
                window: "device-build-host".into(),
                quotes: Some(false),
            })
        );
        // The window heard about the first; nothing is left to do or say.
        assert!(!settle(&mut notices, &policy, &own).need_desktop());

        // The conversation's next notice takes the first one's place.
        let next = (Uuid::new_v4(), event(session, Kind::Succeeded));
        drop(notices.claim(
            WINDOW,
            claim("build-host", std::slice::from_ref(&next)),
            &[],
        ));
        let steps = settle(&mut notices, &policy, &own);
        assert!(steps.remove.is_empty());
        assert_eq!(steps.post[0].0.id, shown);
        assert_eq!(notices.posted(shown).unwrap().notice, next.0);

        // A closed window takes its notices with it.
        assert!(notices.forget(WINDOW));
        assert!(notices.has_stale());
        assert_eq!(settle(&mut notices, &policy, &own).remove, [shown]);
        assert!(!notices.has_stale());
        assert_eq!(notices.posted(shown), None);
    }

    #[test]
    fn this_computers_settings_decide_what_a_device_may_show() {
        let mut notices = DeviceNotices::default();
        let done = (
            Uuid::new_v4(),
            event(Target::Session(TerminalId::new()), Kind::Succeeded),
        );
        let asks = (
            Uuid::new_v4(),
            event(Target::Session(TerminalId::new()), Kind::Waiting),
        );
        let done_id = done.0;
        let answer = notices.claim(WINDOW, claim("build-host", &[done, asks]), &[]);
        let mut policy = Preferences {
            success: false,
            message_previews: true,
            ..Default::default()
        };
        let own = Snapshot::default();
        let mut steps = settle(&mut notices, &policy, &own);
        assert_eq!(titles(&steps), ["build-host · Fix the parser"]);
        steps.answer(&Ok(()));
        assert_eq!(
            answer.try_recv(),
            Ok(Ok(vec![done_id])),
            "the device hears which it has to show itself"
        );
        policy.message_previews = false;
        let steps = settle(&mut notices, &policy, &own);
        assert_eq!(
            titles(&steps),
            ["build-host · Codex · project"],
            "what it quoted is taken back"
        );
        policy.message_previews = true;
        assert!(!settle(&mut notices, &policy, &own).need_desktop());
        policy.enabled = false;
        let steps = settle(&mut notices, &policy, &own);
        assert_eq!((steps.remove.len(), steps.post.len()), (1, 0));
    }

    /// Its window may be closed for good, or come back and name it.
    #[test]
    fn what_the_last_daemon_left_goes_unless_its_window_comes_back() {
        let policy = Preferences::default();
        let own = Snapshot::default();
        let kept = (
            Uuid::new_v4(),
            event(Target::Session(TerminalId::new()), Kind::Waiting),
        );
        let shown = desktop_id("build-host", &kept.1.target);
        let abandoned = Uuid::new_v4();
        let mut notices = DeviceNotices::default();
        let later = Instant::now() + std::time::Duration::from_secs(60 * 60);
        notices.left_behind([shown, abandoned].into(), later);
        assert_eq!(notices.left_due(), Some(later));
        assert!(!notices.has_stale(), "its windows may still come back");
        assert!(!notices.steps(&policy, &own).need_desktop());

        drop(notices.claim(
            WINDOW,
            claim("build-host", std::slice::from_ref(&kept)),
            &[kept.0],
        ));
        notices.left_due = Some(Instant::now());
        assert!(notices.has_stale());
        let steps = settle(&mut notices, &policy, &own);
        assert_eq!(steps.remove, [abandoned]);
        assert!(steps.post.is_empty(), "it shows already");
        assert!(!notices.has_stale());
        assert_eq!(notices.left_due(), None);

        assert!(notices.forget(WINDOW));
        assert_eq!(settle(&mut notices, &policy, &own).remove, [shown]);
        assert!(!notices.has_stale());
    }

    /// A window can't claim for a device it doesn't reach, and names what the
    /// last daemon showed once it does.
    #[test]
    fn a_notice_taken_off_while_its_device_was_away_shows_again() {
        let policy = Preferences::default();
        let own = Snapshot::default();
        let kept = (
            Uuid::new_v4(),
            event(Target::Session(TerminalId::new()), Kind::Waiting),
        );
        let shown = desktop_id("build-host", &kept.1.target);
        let mut notices = DeviceNotices::default();
        notices.left_behind([shown].into(), Instant::now());
        assert_eq!(settle(&mut notices, &policy, &own).remove, [shown]);

        let mut back = || {
            drop(notices.claim(
                WINDOW,
                claim("build-host", std::slice::from_ref(&kept)),
                &[kept.0],
            ));
            settle(&mut notices, &policy, &own).post.len()
        };
        assert_eq!(back(), 1);
        assert_eq!(back(), 0, "it shows already");
    }

    #[test]
    fn a_new_daemon_does_not_announce_what_the_last_one_posted() {
        let own = Snapshot::default();
        let waiting = || {
            (
                Uuid::new_v4(),
                event(Target::Session(TerminalId::new()), Kind::Waiting),
            )
        };
        for message_previews in [false, true] {
            let mut policy = Preferences {
                message_previews,
                ..Default::default()
            };
            let mut notices = DeviceNotices::default();
            let (kept, new) = (waiting(), waiting());
            drop(notices.claim(
                WINDOW,
                claim("build-host", &[kept.clone(), new.clone()]),
                &[kept.0],
            ));
            let steps = settle(&mut notices, &policy, &own);
            assert_eq!(steps.post.len(), 1, "previews: {message_previews}");
            assert_eq!(steps.post[0].1.notice, new.0);
            assert_eq!(notices.posted.len(), 2);

            // What the last one quoted is taken back like this one's own.
            policy.message_previews = false;
            let steps = settle(&mut notices, &policy, &own);
            assert_eq!(steps.post.len(), if message_previews { 2 } else { 0 });
        }
    }

    #[test]
    fn two_windows_of_a_device_show_a_notice_once_and_two_devices_apart() {
        let mut notices = DeviceNotices::default();
        let one = (
            Uuid::new_v4(),
            event(Target::Session(TerminalId::new()), Kind::Waiting),
        );
        drop(notices.claim(WINDOW, claim("build-host", std::slice::from_ref(&one)), &[]));
        drop(notices.claim(OTHER, claim("build-host", std::slice::from_ref(&one)), &[]));
        let policy = Preferences::default();
        let own = Snapshot::default();
        assert_eq!(settle(&mut notices, &policy, &own).post.len(), 1);
        drop(notices.claim(OTHER, claim("laptop", &[one]), &[]));
        let steps = settle(&mut notices, &policy, &own);
        assert_eq!(titles(&steps), ["laptop · Codex · project"]);
        assert!(steps.remove.is_empty());
    }

    #[test]
    fn a_review_request_this_computer_already_announces_is_not_shown_again() {
        let request = crate::notifications::review::ReviewRequest {
            host: "github.com".into(),
            port: None,
            viewer: "viewer".into(),
            owner: "acme".into(),
            repository: "parser".into(),
            number: 7,
            request: "request".into(),
        };
        let target = Target::PullRequest(request);
        let mut asked = event(target, Kind::ReviewRequested);
        asked.content = None;
        let mut notices = DeviceNotices::default();
        drop(notices.claim(
            WINDOW,
            claim("build-host", &[(Uuid::new_v4(), asked.clone())]),
            &[],
        ));
        let own = Snapshot {
            notices: vec![Notice {
                id: Uuid::new_v4(),
                event: asked,
                delivered: true,
                acknowledged: false,
                window: None,
            }],
            ..Default::default()
        };
        let policy = Preferences::default();
        assert!(settle(&mut notices, &policy, &own).post.is_empty());
        assert_eq!(
            settle(&mut notices, &policy, &Snapshot::default())
                .post
                .len(),
            1
        );
    }
}
