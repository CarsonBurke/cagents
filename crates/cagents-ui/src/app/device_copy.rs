//! Device files opened in this computer's app whose saves go back to the
//! device: the window watches each writable copy, sends what settles there
//! through the device editor's fenced save, and asks the person which
//! version to keep when the device file changed meanwhile. See
//! `device_service::copy_edits` for the copy's record and its lifetime.
use super::*;
use crate::device_service::copy_edits::{self, Base, Outcome, Record};
use notify::Watcher as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// How long a copy must go without a change before what it holds counts as
/// saved: an editor saves in several steps, by writing in place, by
/// truncating and writing, or by renaming a finished file into place.
const QUIET: Duration = Duration::from_millis(400);
/// How long a copy whose watch couldn't be armed waits to try again.
const WATCH_RETRY: Duration = Duration::from_secs(10);
/// A lock release produces no file notification, even with a directory watch.
const LEFT_COPY_INTERVAL: Duration = Duration::from_secs(15);
/// How many times in a row a save is sent again from a device file whose
/// change lost nothing, before it counts as failed.
const MAX_RESENDS: u8 = 3;

/// The events that may change a copy. Notify passes its `Any` and `Other`
/// events, such as a rescan after its queue overflowed, whatever the mask.
const WATCHED: notify::EventKindMask = notify::EventKindMask::CREATE
    .union(notify::EventKindMask::MODIFY_DATA)
    .union(notify::EventKindMask::MODIFY_NAME);

/// A copy whose saves go back to the device.
pub(super) struct EditedCopy {
    pub(super) copy: PathBuf,
    record: Record,
    name: String,
    /// Opened from the device dialog's Files, whose notices it reports to
    /// while the dialog is open.
    in_dialog: bool,
    /// What the copy held when it last settled.
    local: Change,
    state: State,
    /// The copy settled while a save or a replacement was under way: read
    /// it again once that ends, since only then is what it holds next.
    dirty: bool,
    resends: u8,
    /// The watch is down, and the window's notices say so.
    unwatched: bool,
    /// Keeps other windows off the copy while this one watches it.
    /// Mutating workers keep their own reference if the window closes.
    hold: Arc<std::fs::File>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    /// In step with the device, or waiting for the next save.
    Idle,
    Sending,
    /// Putting the device's version, this, in place of the copy's.
    Replacing(Base),
    /// The device file changed to this; the person chooses which to keep.
    Conflict(Base),
    /// The last save didn't happen, for this reason.
    Failed(String),
}

/// What a copy's watch saw settle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Text(String),
    /// Content the device's editor can't save: why, and the content's
    /// digest.
    NotText {
        reason: String,
        digest: blake3::Hash,
    },
    /// The copy couldn't be watched, and why.
    Unwatched(String),
}

impl Change {
    /// What the copy held, as its digest.
    fn digest(&self) -> Option<blake3::Hash> {
        match self {
            Self::Text(text) => Some(blake3::hash(text.as_bytes())),
            Self::NotText { digest, .. } => Some(*digest),
            Self::Unwatched(_) => None,
        }
    }
}

/// What a save came to, judged on the device.
#[derive(Clone, Debug)]
pub enum Sent {
    Saved {
        base: Base,
        durability: Option<String>,
    },
    Resend(Base),
    Failed(String),
    Conflict(Base),
}

/// What putting the device's version in place of the copy's came to.
#[derive(Clone, Debug)]
pub enum Replaced {
    Done,
    /// The copy changed since the choice was offered, to this, and keeps it.
    Changed(Change),
    Failed(String),
}

#[derive(Clone, Debug)]
pub enum Event {
    Changed(uuid::Uuid, Change),
    /// The copy, read again, was missing or changing; `asked` when the
    /// person's choice asked for the read.
    Unread {
        id: uuid::Uuid,
        asked: bool,
    },
    Sent {
        id: uuid::Uuid,
        content: String,
        sent: Sent,
    },
    KeepDevice(uuid::Uuid),
    KeepLocal(uuid::Uuid),
    Retry(uuid::Uuid),
    Replaced(uuid::Uuid, Replaced),
    /// Copies earlier windows on this device left with unsent edits.
    Left(Vec<LeftCopy>),
}

/// A copy an earlier window on this device left with an unsent edit.
#[derive(Clone, Debug)]
pub struct LeftCopy {
    copy: PathBuf,
    writable: Writable,
}

/// A writable copy the window starts watching.
#[derive(Clone, Debug)]
pub struct Writable {
    pub(crate) record: Record,
    pub(crate) hold: Arc<std::fs::File>,
}

fn folder(copy: &Path) -> &Path {
    copy.parent().unwrap_or(copy)
}

/// What an event from a copy's watch asks of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Signal {
    /// Nothing: the event isn't about the copy.
    None,
    /// The copy may have changed: read it once it settles.
    Look,
    /// The watch may have stopped seeing the copy: read it, and watch it
    /// anew.
    Rearm,
}

/// What `event` asks of the watch on `copy`. An editor writing the copy in
/// place, or renaming a finished file onto it, changes it; its swap and
/// temporary files don't.
pub(super) fn signal(event: &notify::Result<notify::Event>, copy: &Path) -> Signal {
    match event {
        Err(_) => Signal::Rearm,
        Ok(event)
            if event.need_rescan()
                || (WATCHED.matches(&event.kind)
                    && event.paths.iter().any(|path| path == copy)) =>
        {
            Signal::Look
        }
        Ok(_) => Signal::None,
    }
}

/// What `bytes`, read from a copy, hold.
fn change_of(bytes: Vec<u8>) -> Change {
    let digest = blake3::hash(&bytes);
    match crate::device_service::decode_editor_text(bytes) {
        Ok(text) => Change::Text(text),
        Err(reason) => Change::NotText { reason, digest },
    }
}

/// What `copy` holds once it has stopped changing, or `None` while it is
/// missing or changes under the read: the next event says when to look again.
fn read_settled(copy: &Path) -> Option<Change> {
    use std::os::unix::fs::MetadataExt;
    let stamp = |metadata: &std::fs::Metadata| {
        (
            metadata.ino(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
        )
    };
    let before = std::fs::metadata(copy).ok()?;
    let change = if before.len() > crate::device_service::MAX_TEXT_BYTES {
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(std::fs::File::open(copy).ok()?).ok()?;
        Change::NotText {
            reason: format!(
                "it's larger than {} KiB",
                crate::device_service::MAX_TEXT_BYTES / 1024
            ),
            digest: hasher.finalize(),
        }
    } else {
        change_of(std::fs::read(copy).ok()?)
    };
    let after = std::fs::metadata(copy).ok()?;
    (stamp(&before) == stamp(&after)).then_some(change)
}

/// What settles in `copy` after each change, `quiet` after the last event
/// that may have changed it, starting with what it holds once watched. A
/// watch that can't be armed says so once, and tries again `retry` later.
pub(super) fn changes(
    copy: PathBuf,
    quiet: Duration,
    retry: Duration,
) -> impl cosmic::iced::futures::Stream<Item = Change> {
    use cosmic::iced::futures::SinkExt;
    cosmic::iced::stream::channel(1, async move |mut output| {
        let mut unwatched = false;
        loop {
            let (look, receiver) = async_channel::bounded(1);
            let rearm = Arc::new(AtomicBool::new(false));
            let watcher = {
                let look = look.clone();
                let rearm = rearm.clone();
                let target = copy.clone();
                cagents::path_watch::PathWatcher::new(
                    move |event: notify::Result<notify::Event>| match signal(&event, &target) {
                        Signal::None => {}
                        Signal::Look => {
                            let _ = look.try_send(());
                        }
                        Signal::Rearm => {
                            rearm.store(true, Ordering::Relaxed);
                            let _ = look.try_send(());
                        }
                    },
                    notify::Config::default().with_event_kinds(WATCHED),
                )
            }
            .and_then(|mut watcher| {
                watcher
                    .watch(folder(&copy), notify::RecursiveMode::NonRecursive)
                    .map(|()| watcher)
            });
            let _watcher = match watcher {
                Ok(watcher) => watcher,
                Err(error) => {
                    if !std::mem::replace(&mut unwatched, true)
                        && output
                            .send(Change::Unwatched(error.to_string()))
                            .await
                            .is_err()
                    {
                        return;
                    }
                    tokio::time::sleep(retry).await;
                    continue;
                }
            };
            unwatched = false;
            // Saves made before the watch armed.
            let _ = look.try_send(());
            drop(look);
            loop {
                if receiver.recv().await.is_err() {
                    return;
                }
                // Until the copy has gone `quiet` without a change.
                loop {
                    match tokio::time::timeout(quiet, receiver.recv()).await {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => return,
                        Err(_) => break,
                    }
                }
                let path = copy.clone();
                let settled = tokio::task::spawn_blocking(move || read_settled(&path))
                    .await
                    .ok()
                    .flatten();
                if let Some(change) = settled
                    && output.send(change).await.is_err()
                {
                    return;
                }
                if rearm.swap(false, Ordering::Relaxed) {
                    break;
                }
            }
        }
    })
}

fn watch(
    source: &(uuid::Uuid, PathBuf),
) -> cosmic::iced::futures::stream::BoxStream<'static, Event> {
    use cosmic::iced::futures::StreamExt;
    let (id, copy) = source.clone();
    changes(copy, QUIET, WATCH_RETRY)
        .map(move |change| Event::Changed(id, change))
        .boxed()
}

/// Looks at startup and again while the window is running. A scan never
/// overlaps the previous one, and empty scans need no application update.
fn left_copies(
    mut scan: impl FnMut() -> Vec<copy_edits::Left> + Send + 'static,
    interval: Duration,
) -> impl cosmic::iced::futures::Stream<Item = Event> {
    use cosmic::iced::futures::SinkExt;
    cosmic::iced::stream::channel(1, async move |mut output| {
        loop {
            let Ok((next, left)) = tokio::task::spawn_blocking(move || {
                let left = scan();
                (scan, left)
            })
            .await
            else {
                return;
            };
            scan = next;
            if !left.is_empty() {
                let left = left
                    .into_iter()
                    .map(|left| LeftCopy {
                        copy: left.copy,
                        writable: Writable {
                            record: left.record,
                            hold: Arc::new(left.hold),
                        },
                    })
                    .collect();
                if output.send(Event::Left(left)).await.is_err() {
                    return;
                }
            }
            tokio::time::sleep(interval).await;
        }
    })
}

fn watch_left(&device: &&'static str) -> cosmic::iced::futures::stream::BoxStream<'static, Event> {
    use cosmic::iced::futures::StreamExt;
    let mut recovery = copy_edits::Recovery::new(device);
    left_copies(move || recovery.scan_local(), LEFT_COPY_INTERVAL).boxed()
}

/// Sends `content` from `record`'s base, and, when the device refuses it or
/// doesn't answer, judges what happened by what the device file now holds.
/// `record` counts `content` among its submissions, kept in the copy's
/// folder before it goes, since its answer may never come; the record keeps
/// a new base once the device has one.
fn send(copy: &Path, record: &Record, content: &str) -> Sent {
    let keep = |record: &Record| {
        if let Err(error) = copy_edits::save_record(folder(copy), record) {
            tracing::warn!(%error, "could not record a device file copy's saves");
        }
    };
    keep(record);
    let saved = crate::device_service::request_versioned_editor_save(
        crate::device_service::Operation::Write {
            root: record.root.clone(),
            path: record.path.clone(),
            expected: record.base.text.clone(),
            content: content.to_owned(),
        },
        Some(record.base.revision),
    );
    let rebase = |base: &Base| {
        keep(&Record {
            base: base.clone(),
            submitted: Vec::new(),
            ..record.clone()
        });
    };
    let failure = match saved {
        Ok(saved) => {
            let base = Base {
                text: content.to_owned(),
                revision: saved
                    .revision
                    .expect("a versioned save answers its revision"),
            };
            rebase(&base);
            return Sent::Saved {
                base,
                durability: saved.durability_error,
            };
        }
        Err(failure) => failure.message,
    };
    let observed = match crate::device_service::request_editor_read(
        record.root.clone(),
        record.path.clone(),
    ) {
        Ok(crate::device_service::editor::Loaded {
            text,
            revision: Some(revision),
        }) => Base { text, revision },
        _ => return Sent::Failed(failure),
    };
    match copy_edits::reconcile(
        &record.base,
        content,
        |text| record.submitted.contains(&copy_edits::digest(text)),
        observed,
    ) {
        Outcome::Saved(base) => {
            rebase(&base);
            Sent::Saved {
                base,
                durability: None,
            }
        }
        Outcome::Resend(base) => {
            rebase(&base);
            Sent::Resend(base)
        }
        Outcome::Unsaved => Sent::Failed(failure),
        Outcome::Conflict(base) => Sent::Conflict(base),
    }
}

/// Puts `device`'s text in place of the copy while the copy still holds
/// what had the digest `chosen_against`, then records it as the copy's
/// base. The copy is replaced first: a record ahead of its copy would send
/// the edit it still holds over the version the person chose to keep.
fn keep_device(copy: &Path, record: Record, chosen_against: Option<blake3::Hash>) -> Replaced {
    match copy_edits::replace_holding(copy, record.base.text.as_bytes(), |held| {
        Some(blake3::hash(held)) == chosen_against
    }) {
        Ok(Ok(())) => {
            if let Err(error) = copy_edits::save_record(folder(copy), &record) {
                // The copy holds the device's text, which a later window
                // sends from the earlier base and finds saved.
                tracing::warn!(%error, "could not record a device file copy's new base");
            }
            Replaced::Done
        }
        Ok(Err(held)) => Replaced::Changed(change_of(held)),
        Err(error) => Replaced::Failed(error.to_string()),
    }
}

impl Cagents {
    /// Watches the writable copy `copy` of a device file from now on.
    pub(super) fn watch_device_copy(
        &mut self,
        copy: PathBuf,
        writable: Writable,
        in_dialog: bool,
    ) -> uuid::Uuid {
        let id = uuid::Uuid::new_v4();
        let name = super::file_ui::file_name(&writable.record.path);
        self.device_copies.insert(
            id,
            EditedCopy {
                copy,
                name,
                in_dialog,
                local: Change::Text(writable.record.base.text.clone()),
                record: writable.record,
                state: State::Idle,
                dirty: false,
                resends: 0,
                unwatched: false,
                hold: writable.hold,
            },
        );
        id
    }

    pub(super) fn device_copy_subscription(&self) -> Subscription<Message> {
        let copies = self.device_copies.iter().map(|(&id, copy)| {
            Subscription::run_with((id, copy.copy.clone()), watch).map(Message::DeviceCopy)
        });
        let left = crate::device::selected().map(|device| {
            Subscription::run_with(device.name.as_str(), watch_left).map(Message::DeviceCopy)
        });
        Subscription::batch(copies.chain(left))
    }

    /// Reports on the copy `id`'s saves where its open was reported: in the
    /// device dialog while it is open, if the dialog opened it, and in the
    /// window's notices otherwise. A notice with a choice is always in the
    /// window's notices too, where its buttons are.
    fn report_device_copy(&mut self, id: uuid::Uuid, notice: TransientNotice, choice: bool) {
        let Some(copy) = self.device_copies.get(&id) else {
            return;
        };
        let notice = notice.with_key(NoticeKey::DeviceCopy(id));
        if copy.in_dialog && self.device_ui.open {
            self.device_ui.notice = Some(if choice {
                format!(
                    "{} Choose in the window's notices once Device closes.",
                    notice.message
                )
            } else {
                notice.message.clone()
            });
            if !choice {
                return;
            }
        }
        self.status = Some(notice);
    }

    /// Reports what the copy `id` waits on the person for: which version to
    /// keep, or whether to try a failed save again. Reported again as the
    /// copy settles, so a dismissed or expired notice never strands it.
    fn report_device_copy_state(&mut self, id: uuid::Uuid) {
        let Some(copy) = self.device_copies.get(&id) else {
            return;
        };
        let (name, device) = (&copy.name, &copy.record.device);
        let location = copy_location(&copy.copy);
        let notice = match (&copy.state, &copy.local) {
            (State::Conflict(_), _) => TransientNotice::warning(format!(
                "{name} changed on {device} since this computer's copy was opened or last \
                 saved, so your edits weren't saved there. They're kept in this computer's copy."
            ))
            .with_details(location),
            (State::Failed(reason), Change::NotText { .. }) => TransientNotice::error(format!(
                "Couldn't save {name} to {device}: only UTF-8 text up to {} KiB saves back to \
                 {device}. Your edits are kept in this computer's copy.",
                crate::device_service::MAX_TEXT_BYTES / 1024
            ))
            .with_details(format!("{reason}\n{location}")),
            (State::Failed(reason), _) => TransientNotice::error(format!(
                "Couldn't save {name} to {device}. Your edits are kept in this computer's copy."
            ))
            .with_details(format!("{reason}\n{location}")),
            _ => return,
        };
        self.report_device_copy(id, notice, true);
    }

    pub(super) fn update_device_copy(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Changed(id, change) => self.device_copy_changed(id, change),
            Event::Unread { id, asked } => self.device_copy_unread(id, asked),
            Event::Sent { id, content, sent } => self.device_copy_sent(id, content, sent),
            Event::KeepDevice(id) => self.keep_device_version(id),
            Event::Replaced(id, replaced) => self.device_version_kept(id, replaced),
            Event::KeepLocal(id) => {
                let Some(copy) = self.device_copies.get_mut(&id) else {
                    return Task::none();
                };
                let State::Conflict(device) = copy.state.clone() else {
                    return Task::none();
                };
                // Written over the device's version the person saw, and
                // refused again if it changed since, from what the copy
                // holds now.
                copy.record.base = device;
                copy.record.submitted.clear();
                copy.resends = 0;
                copy.state = State::Idle;
                self.resolve_notice(NoticeKey::DeviceCopy(id));
                self.read_device_copy(id, true)
            }
            Event::Retry(id) => {
                let Some(copy) = self.device_copies.get_mut(&id) else {
                    return Task::none();
                };
                if !matches!(copy.state, State::Failed(_)) {
                    return Task::none();
                }
                copy.resends = 0;
                // What the copy holds now, which may not be what last
                // failed, answers it; a failure again says so again.
                self.resolve_notice(NoticeKey::DeviceCopy(id));
                self.read_device_copy(id, true)
            }
            Event::Left(left) => {
                for left in left {
                    self.watch_device_copy(left.copy, left.writable, false);
                }
                Task::none()
            }
        }
    }

    /// Reads the copy `id` now, off the UI thread, `asked` by the person's
    /// choice.
    fn read_device_copy(&self, id: uuid::Uuid, asked: bool) -> Task<Message> {
        let Some(copy) = self.device_copies.get(&id) else {
            return Task::none();
        };
        let path = copy.copy.clone();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || read_settled(&path))
                    .await
                    .ok()
                    .flatten()
            },
            move |change| {
                cosmic::Action::App(Message::DeviceCopy(match change {
                    Some(change) => Event::Changed(id, change),
                    None => Event::Unread { id, asked },
                }))
            },
        )
    }

    /// Reads the copy `id` again if it settled while a save or a replacement
    /// was under way, now that it ended.
    fn settle_device_copy(&mut self, id: uuid::Uuid) -> Task<Message> {
        let dirty = self
            .device_copies
            .get_mut(&id)
            .is_some_and(|copy| std::mem::take(&mut copy.dirty));
        if dirty {
            self.read_device_copy(id, false)
        } else {
            Task::none()
        }
    }

    /// A copy still changing as it was read settles again, and its watch
    /// reads it then; only a read the person asked for answers now.
    fn device_copy_unread(&mut self, id: uuid::Uuid, asked: bool) -> Task<Message> {
        let Some(copy) = self.device_copies.get_mut(&id) else {
            return Task::none();
        };
        match copy.state {
            State::Sending | State::Replacing(_) => {
                copy.dirty = true;
                Task::none()
            }
            State::Conflict(_) => {
                if !self.notice_stands(NoticeKey::DeviceCopy(id)) {
                    self.report_device_copy_state(id);
                }
                Task::none()
            }
            State::Idle | State::Failed(_) if asked => self.device_copy_failed(
                id,
                "this computer's copy is missing, or was changing as it was read".into(),
            ),
            State::Idle | State::Failed(_) => Task::none(),
        }
    }

    fn device_copy_changed(&mut self, id: uuid::Uuid, change: Change) -> Task<Message> {
        let Some(copy) = self.device_copies.get_mut(&id) else {
            return Task::none();
        };
        if let Change::Unwatched(error) = change {
            if std::mem::replace(&mut copy.unwatched, true) {
                return Task::none();
            }
            let message = format!(
                "Saves to {} in this computer's app can't go back to {} for now: this \
                 computer couldn't watch the copy.",
                copy.name, copy.record.device
            );
            self.report_device_copy(
                id,
                TransientNotice::error(message).with_details(error),
                false,
            );
            return Task::none();
        }
        let rewatched = std::mem::take(&mut copy.unwatched);
        let other = copy.local.digest() != change.digest();
        copy.local = change.clone();
        if rewatched {
            // What the notice said no longer holds; whatever else does is
            // reported again below.
            self.resolve_notice(NoticeKey::DeviceCopy(id));
        }
        let Some(copy) = self.device_copies.get_mut(&id) else {
            return Task::none();
        };
        match (copy.state.clone(), change) {
            (State::Sending | State::Replacing(_), _) => {
                copy.dirty = true;
                Task::none()
            }
            // Settled on the device's version: nothing is left to choose.
            (State::Conflict(device), Change::Text(text)) if text == device.text => {
                copy.record.base = device;
                copy.record.submitted.clear();
                copy.state = State::Idle;
                self.resolve_notice(NoticeKey::DeviceCopy(id));
                self.record_device_copy(id)
            }
            // Asked again with what the copy now holds, or when its notice
            // was dismissed or expired.
            (State::Conflict(_), _) => {
                if other || !self.notice_stands(NoticeKey::DeviceCopy(id)) {
                    self.report_device_copy_state(id);
                }
                Task::none()
            }
            (state @ (State::Idle | State::Failed(_)), Change::Text(text))
                if text == copy.record.base.text =>
            {
                copy.state = State::Idle;
                if matches!(state, State::Failed(_)) {
                    self.resolve_notice(NoticeKey::DeviceCopy(id));
                }
                Task::none()
            }
            (State::Idle | State::Failed(_), Change::Text(text)) => {
                copy.resends = 0;
                self.send_device_copy(id, text)
            }
            (State::Idle | State::Failed(_), Change::NotText { reason, .. }) => {
                copy.state = State::Failed(reason);
                self.report_device_copy_state(id);
                Task::none()
            }
            (State::Idle | State::Failed(_), Change::Unwatched(_)) => Task::none(),
        }
    }

    fn send_device_copy(&mut self, id: uuid::Uuid, content: String) -> Task<Message> {
        let Some(copy) = self.device_copies.get_mut(&id) else {
            return Task::none();
        };
        copy.state = State::Sending;
        let digest = copy_edits::digest(&content);
        if !copy.record.submitted.contains(&digest) {
            copy.record.submitted.push(digest);
        }
        let path = copy.copy.clone();
        let record = copy.record.clone();
        let hold = Arc::clone(&copy.hold);
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let _hold = hold;
                    let sent = send(&path, &record, &content);
                    (content, sent)
                })
                .await
                .map_err(|error| error.to_string())
            },
            move |result| {
                let event = match result {
                    Ok((content, sent)) => Event::Sent { id, content, sent },
                    Err(error) => Event::Sent {
                        id,
                        content: String::new(),
                        sent: Sent::Failed(error),
                    },
                };
                cosmic::Action::App(Message::DeviceCopy(event))
            },
        )
    }

    fn device_copy_sent(&mut self, id: uuid::Uuid, content: String, sent: Sent) -> Task<Message> {
        let Some(copy) = self.device_copies.get_mut(&id) else {
            return Task::none();
        };
        if copy.state != State::Sending {
            return Task::none();
        }
        let device = copy.record.device.clone();
        let name = copy.name.clone();
        match sent {
            Sent::Saved { base, durability } => {
                copy.record.base = base;
                copy.record.submitted.clear();
                copy.resends = 0;
                copy.state = State::Idle;
                let root = copy.record.root.clone();
                let path = copy.record.path.clone();
                let notice = match durability {
                    None => TransientNotice::success(format!("Saved {name} to {device}")),
                    Some(error) => TransientNotice::warning(format!(
                        "Saved {name} to {device}, but {device} couldn't confirm it's on disk."
                    ))
                    .with_details(error),
                };
                // Files shows the saved file, then says it was saved.
                let reload = self.reload_device_file_saved_elsewhere(&root, &path);
                self.report_device_copy(id, notice, false);
                Task::batch([reload, self.settle_device_copy(id)])
            }
            Sent::Resend(base) if copy.resends < MAX_RESENDS => {
                copy.record.base = base;
                copy.record.submitted.clear();
                copy.resends += 1;
                if copy.dirty {
                    copy.state = State::Idle;
                    self.settle_device_copy(id)
                } else {
                    self.send_device_copy(id, content)
                }
            }
            Sent::Resend(_) => {
                let reason = format!("{device} kept changing the file while it was saved");
                let failed = self.device_copy_failed(id, reason);
                Task::batch([failed, self.settle_device_copy(id)])
            }
            Sent::Failed(reason) => {
                let failed = self.device_copy_failed(id, reason);
                Task::batch([failed, self.settle_device_copy(id)])
            }
            Sent::Conflict(base) => {
                copy.record.submitted.clear();
                copy.state = State::Conflict(base);
                let root = copy.record.root.clone();
                let path = copy.record.path.clone();
                // Files shows the device's version the person chooses
                // against.
                let reload = self.reload_device_file_saved_elsewhere(&root, &path);
                self.report_device_copy_state(id);
                Task::batch([reload, self.settle_device_copy(id)])
            }
        }
    }

    fn device_copy_failed(&mut self, id: uuid::Uuid, reason: String) -> Task<Message> {
        let Some(copy) = self.device_copies.get_mut(&id) else {
            return Task::none();
        };
        copy.state = State::Failed(reason);
        self.report_device_copy_state(id);
        Task::none()
    }

    fn keep_device_version(&mut self, id: uuid::Uuid) -> Task<Message> {
        let Some(copy) = self.device_copies.get_mut(&id) else {
            return Task::none();
        };
        let State::Conflict(device) = &copy.state else {
            return Task::none();
        };
        let record = Record {
            base: device.clone(),
            submitted: Vec::new(),
            ..copy.record.clone()
        };
        copy.state = State::Replacing(device.clone());
        // The copy as the person chose against it: a save since stays.
        let chosen_against = copy.local.digest();
        let path = copy.copy.clone();
        let hold = Arc::clone(&copy.hold);
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let _hold = hold;
                    keep_device(&path, record, chosen_against)
                })
                .await
                .unwrap_or_else(|error| Replaced::Failed(error.to_string()))
            },
            move |replaced| cosmic::Action::App(Message::DeviceCopy(Event::Replaced(id, replaced))),
        )
    }

    fn device_version_kept(&mut self, id: uuid::Uuid, replaced: Replaced) -> Task<Message> {
        let Some(copy) = self.device_copies.get_mut(&id) else {
            return Task::none();
        };
        let State::Replacing(device) = copy.state.clone() else {
            return Task::none();
        };
        let name = copy.name.clone();
        let device_name = copy.record.device.clone();
        match replaced {
            Replaced::Done => {
                copy.local = Change::Text(device.text.clone());
                copy.record.base = device;
                copy.record.submitted.clear();
                copy.state = State::Idle;
                // An editor holding the edit in memory saves it again over
                // the version kept unless it reloads; the system's opener
                // doesn't say which app that is. A warning stays until read.
                self.report_device_copy(
                    id,
                    TransientNotice::warning(format!(
                        "Kept {device_name}'s version of {name} in this computer's copy. If \
                         this computer's app still shows your edits, reload it there; saving \
                         them again sends them to {device_name}."
                    )),
                    false,
                );
                self.settle_device_copy(id)
            }
            // Asked again, with what the copy holds now.
            Replaced::Changed(change) => {
                copy.state = State::Conflict(device);
                copy.dirty = false;
                self.device_copy_changed(id, change)
            }
            Replaced::Failed(error) => {
                copy.state = State::Conflict(device);
                let location = copy_location(&copy.copy);
                self.report_device_copy(
                    id,
                    TransientNotice::warning(format!(
                        "Couldn't put {device_name}'s version of {name} in this computer's copy. \
                         Choose again which version to keep."
                    ))
                    .with_details(format!("{error}\n{location}")),
                    true,
                );
                self.settle_device_copy(id)
            }
        }
    }

    /// Writes the copy `id`'s record as its base now is, off the UI thread.
    fn record_device_copy(&self, id: uuid::Uuid) -> Task<Message> {
        let Some(copy) = self.device_copies.get(&id) else {
            return Task::none();
        };
        let path = copy.copy.clone();
        let record = copy.record.clone();
        let hold = Arc::clone(&copy.hold);
        Task::perform(
            async move {
                let _ = tokio::task::spawn_blocking(move || {
                    let _hold = hold;
                    copy_edits::save_record(folder(&path), &record)
                })
                .await;
            },
            |()| cosmic::Action::None,
        )
    }

    /// The choices a notice about the copy `id` offers: each button's label,
    /// what it does, and its focus identity's suffix.
    pub(super) fn device_copy_choices(
        &self,
        id: uuid::Uuid,
    ) -> Vec<(String, String, Message, &'static str)> {
        let Some(copy) = self.device_copies.get(&id) else {
            return Vec::new();
        };
        let device = &copy.record.device;
        match copy.state {
            State::Conflict(_) => vec![
                (
                    format!("Keep {device}'s version"),
                    format!(
                        "Replace this computer's copy of {} with {device}'s version",
                        copy.name
                    ),
                    Message::DeviceCopy(Event::KeepDevice(id)),
                    "keep-device",
                ),
                (
                    "Save this computer's version".to_owned(),
                    format!(
                        "Replace {} on {device} with this computer's copy",
                        copy.name
                    ),
                    Message::DeviceCopy(Event::KeepLocal(id)),
                    "keep-local",
                ),
            ],
            State::Failed(_) => vec![(
                "Try again".to_owned(),
                format!("Save {} to {device} again", copy.name),
                Message::DeviceCopy(Event::Retry(id)),
                "retry",
            )],
            _ => Vec::new(),
        }
    }
}

/// Where this computer keeps the copy, for a person looking for it.
fn copy_location(copy: &Path) -> String {
    format!("This computer's copy: {}", copy.display())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use cosmic::iced::futures::StreamExt;

    /// A writable copy of the device file `root`/`path` holding `text`, in a
    /// folder of its own that goes with the answer's first part.
    pub(in crate::app) struct TestCopy {
        _directory: tempfile::TempDir,
        pub(in crate::app) copy: PathBuf,
        pub(in crate::app) writable: Writable,
    }

    pub(in crate::app) fn writable(root: &str, path: &str, text: &str) -> TestCopy {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let folder = directory
            .path()
            .join(uuid::Uuid::new_v4().simple().to_string());
        std::fs::create_dir(&folder).unwrap();
        let copy = folder.join(path);
        std::fs::write(&copy, text).unwrap();
        let revision =
            crate::fs_safety::FileRevision::of(&std::fs::File::open(&copy).unwrap()).unwrap();
        let writable = Writable {
            record: Record {
                device: "the device".into(),
                root: root.into(),
                path: path.into(),
                base: Base {
                    text: text.into(),
                    revision,
                },
                submitted: Vec::new(),
            },
            hold: Arc::new(copy_edits::hold(&folder).unwrap()),
        };
        TestCopy {
            _directory: directory,
            copy,
            writable,
        }
    }

    #[tokio::test]
    async fn a_running_window_takes_over_a_copy_when_its_owner_closes() {
        let test = writable("/remote/project", "notes.md", "original");
        let folder = folder(&test.copy);
        copy_edits::save_record(folder, &test.writable.record).unwrap();
        let mut recovery = copy_edits::Recovery::new(&test.writable.record.device);
        let cache = folder.parent().unwrap().to_owned();
        let (checked, checks) = async_channel::bounded(1);
        let recovery = left_copies(
            move || {
                let left = recovery.scan(&cache);
                let _ = checked.try_send(left.len());
                left
            },
            Duration::from_millis(10),
        );
        cosmic::iced::futures::pin_mut!(recovery);
        let mut next = recovery.next();
        tokio::select! {
            result = checks.recv() => assert_eq!(result.unwrap(), 0),
            event = &mut next => panic!("a held copy must not be recovered: {event:?}"),
        }

        drop(test.writable);
        std::fs::write(&test.copy, "saved after closing").unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .expect("the running window finds the edit")
            .unwrap();
        let mut app = app();
        drop(app.update(Message::DeviceCopy(event)));
        let recovered = app.device_copies.values().next().unwrap();
        assert_eq!(recovered.copy, test.copy);
        assert_eq!(recovered.record.base.text, "original");
        assert!(copy_edits::hold(folder).is_err(), "the new window owns it");
    }

    /// A revision other than any test copy's.
    fn other_revision() -> crate::fs_safety::FileRevision {
        let file = tempfile::tempfile_in("/var/tmp").unwrap();
        crate::fs_safety::FileRevision::of(&file).unwrap()
    }

    fn app() -> Cagents {
        super::super::tests::context_inspector_test_app(false)
    }

    fn in_window(app: &Cagents, id: uuid::Uuid) -> Option<TransientNotice> {
        app.status
            .iter()
            .chain(app.notices.recent().map(|entry| &entry.notice))
            .find(|notice| notice.key == Some(NoticeKey::DeviceCopy(id)))
            .cloned()
    }

    fn changed(app: &mut Cagents, id: uuid::Uuid, text: &str) {
        drop(app.update(Message::DeviceCopy(Event::Changed(
            id,
            Change::Text(text.into()),
        ))));
    }

    fn not_text(content: &[u8]) -> Change {
        Change::NotText {
            reason: "it isn't UTF-8 text".into(),
            digest: blake3::hash(content),
        }
    }

    fn sent(app: &mut Cagents, id: uuid::Uuid, content: &str, sent: Sent) {
        drop(app.update(Message::DeviceCopy(Event::Sent {
            id,
            content: content.into(),
            sent,
        })));
    }

    /// The device-copy events `task` answers with.
    async fn answers(task: Task<Message>) -> Vec<Event> {
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            return Vec::new();
        };
        let mut events = Vec::new();
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(cosmic::Action::App(Message::DeviceCopy(event))) =
                action
            {
                events.push(event);
            }
        }
        events
    }

    /// Runs `message`, then what its tasks answer, without awaiting the
    /// tasks those start: a save's would reach for a device.
    async fn round(app: &mut Cagents, message: Message) {
        let task = app.update(message);
        for event in answers(task).await {
            drop(app.update(Message::DeviceCopy(event)));
        }
    }

    fn state(app: &Cagents, id: uuid::Uuid) -> State {
        app.device_copies[&id].state.clone()
    }

    fn event(kind: notify::EventKind, paths: &[&Path]) -> notify::Result<notify::Event> {
        let mut event = notify::Event::new(kind);
        for path in paths {
            event = event.add_path(path.to_path_buf());
        }
        Ok(event)
    }

    #[test]
    fn only_changes_to_the_copy_itself_count() {
        use notify::event::{
            AccessKind, CreateKind, DataChange, EventKind, Flag, ModifyKind, RenameMode,
        };
        let copy = Path::new("/cache/device-files/abc/notes.md");
        let swap = Path::new("/cache/device-files/abc/.notes.md.swp");
        let staged = Path::new("/cache/device-files/abc/.goutputstream-X1");
        let probe = Path::new("/cache/device-files/abc/4913");
        let write = EventKind::Modify(ModifyKind::Data(DataChange::Any));
        let rename = EventKind::Modify(ModifyKind::Name(RenameMode::Both));
        let create = EventKind::Create(CreateKind::File);
        let look = |event| signal(&event, copy);
        assert_eq!(
            look(event(write, &[copy])),
            Signal::Look,
            "written in place"
        );
        assert_eq!(
            look(event(rename, &[staged, copy])),
            Signal::Look,
            "renamed into place"
        );
        assert_eq!(look(event(create, &[copy])), Signal::Look, "made anew");
        for other in [swap, staged, probe] {
            assert_eq!(look(event(write, &[other])), Signal::None);
            assert_eq!(look(event(create, &[other])), Signal::None);
        }
        assert_eq!(
            look(event(EventKind::Access(AccessKind::Any), &[copy])),
            Signal::None
        );
        // A watch that lost events or its folder looks again, and is armed
        // anew when it reports an error.
        let rescan = notify::Event::new(EventKind::Other).set_flag(Flag::Rescan);
        assert_eq!(look(Ok(rescan)), Signal::Look);
        assert_eq!(
            look(Err(notify::Error::generic("lost the watch"))),
            Signal::Rearm
        );
    }

    async fn next<S: cosmic::iced::futures::Stream<Item = Change> + Unpin>(
        settled: &mut S,
    ) -> Option<Change> {
        tokio::time::timeout(Duration::from_secs(10), settled.next())
            .await
            .ok()
            .flatten()
    }

    /// A save written in place in several steps, or renamed into place
    /// from a temporary file, settles once as what was saved; an editor's
    /// swap file never does. What the copy held before the watch armed
    /// settles first.
    #[tokio::test]
    async fn saves_settle_once_whole_however_the_editor_writes_them() {
        use std::io::Write;
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = directory.path().join("notes.md");
        std::fs::write(&copy, "saved before the watch").unwrap();
        let quiet = Duration::from_millis(300);
        let mut settled = Box::pin(changes(copy.clone(), quiet, WATCH_RETRY));
        assert_eq!(
            next(&mut settled).await,
            Some(Change::Text("saved before the watch".into()))
        );

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&copy)
            .unwrap();
        file.write_all(b"in place, ").unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        file.write_all(b"in two steps").unwrap();
        drop(file);
        assert_eq!(
            next(&mut settled).await,
            Some(Change::Text("in place, in two steps".into()))
        );

        let swap = directory.path().join(".notes.md.swp");
        std::fs::write(&swap, "swap").unwrap();
        let staged = directory.path().join(".notes.md.tmp");
        std::fs::write(&staged, "renamed into place").unwrap();
        std::fs::rename(&staged, &copy).unwrap();
        assert_eq!(
            next(&mut settled).await,
            Some(Change::Text("renamed into place".into()))
        );

        std::fs::write(&swap, "swap again").unwrap();
        assert!(
            tokio::time::timeout(quiet * 3, settled.next())
                .await
                .is_err(),
            "a swap file isn't the copy"
        );

        std::fs::write(&copy, b"\0binary").unwrap();
        assert_eq!(
            next(&mut settled).await.unwrap().digest(),
            Some(blake3::hash(b"\0binary"))
        );
    }

    /// A copy that can't be watched says so once however often its watch
    /// fails, and what it holds settles as soon as the watch arms.
    #[tokio::test]
    async fn a_watch_that_fails_says_so_once_and_catches_up_when_it_arms() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let folder = directory.path().join("copy");
        let copy = folder.join("notes.md");
        let retry = Duration::from_millis(100);
        let mut settled = Box::pin(changes(copy.clone(), Duration::from_millis(100), retry));
        assert!(matches!(
            next(&mut settled).await,
            Some(Change::Unwatched(_))
        ));
        tokio::time::sleep(retry * 4).await;
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(&copy, "saved while unwatched").unwrap();
        assert_eq!(
            next(&mut settled).await,
            Some(Change::Text("saved while unwatched".into())),
            "the failures in between said nothing more"
        );
    }

    /// A save goes from the base the copy was taken from, and the one after
    /// it from what that save left on the device. It says where it went in
    /// the dialog that opened it while that is open, and in the window's
    /// notices otherwise.
    #[test]
    fn a_save_goes_from_its_base_and_reports_where_the_copy_was_opened() {
        let test = writable("/remote/project", "first", "original");
        let mut app = app();
        app.device_ui.open = true;
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), true);

        changed(&mut app, id, "original");
        assert_eq!(state(&app, id), State::Idle, "nothing to send");
        changed(&mut app, id, "edited");
        let copy = &app.device_copies[&id];
        assert_eq!(copy.state, State::Sending);
        assert!(
            copy.record
                .submitted
                .contains(&copy_edits::digest("edited"))
        );
        changed(&mut app, id, "edited again");
        assert!(app.device_copies[&id].dirty, "one save at a time");

        let saved = Base {
            text: "edited".into(),
            revision: other_revision(),
        };
        sent(
            &mut app,
            id,
            "edited",
            Sent::Saved {
                base: saved.clone(),
                durability: None,
            },
        );
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some("Saved first to the device")
        );
        assert!(in_window(&app, id).is_none(), "the dialog says it");
        let copy = &app.device_copies[&id];
        assert_eq!(copy.record.base, saved);
        assert!(copy.record.submitted.is_empty());
        assert!(!copy.dirty, "the copy is read again");

        changed(&mut app, id, "edited again");
        app.device_ui.open = false;
        sent(
            &mut app,
            id,
            "edited again",
            Sent::Saved {
                base: Base {
                    text: "edited again".into(),
                    revision: other_revision(),
                },
                durability: None,
            },
        );
        let notice = in_window(&app, id).expect("the window says it once the dialog closed");
        assert_eq!(notice.message, "Saved first to the device");
        assert_eq!(notice.severity, NoticeSeverity::Success);
    }

    /// A device file that changed meanwhile is never written over: the edit
    /// stays in the copy, and the person chooses which version to keep,
    /// asked again each time the copy settles, so a dismissed notice never
    /// leaves the choice unmade.
    #[tokio::test]
    async fn a_conflict_keeps_the_local_edit_until_the_person_chooses() {
        let test = writable("/remote/project", "first", "original");
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        changed(&mut app, id, "mine");
        let theirs = Base {
            text: "theirs".into(),
            revision: other_revision(),
        };
        sent(&mut app, id, "mine", Sent::Conflict(theirs.clone()));
        assert_eq!(state(&app, id), State::Conflict(theirs.clone()));
        let notice = in_window(&app, id).unwrap();
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert!(
            notice
                .message
                .starts_with("first changed on the device since this computer's copy"),
            "{}",
            notice.message
        );
        let choices: Vec<_> = app
            .device_copy_choices(id)
            .into_iter()
            .map(|(label, ..)| label)
            .collect();
        assert_eq!(
            choices,
            ["Keep the device's version", "Save this computer's version"]
        );

        // Further saves in the app wait for the choice, and ask it again.
        app.resolve_notice(NoticeKey::DeviceCopy(id));
        changed(&mut app, id, "mine, more");
        assert_eq!(state(&app, id), State::Conflict(theirs.clone()));
        assert!(in_window(&app, id).is_some(), "asked again");
        app.resolve_notice(NoticeKey::DeviceCopy(id));
        changed(&mut app, id, "mine, more");
        assert!(in_window(&app, id).is_some(), "asked again once dismissed");
        app.resolve_notice(NoticeKey::DeviceCopy(id));
        drop(app.update(Message::DeviceCopy(Event::Changed(id, not_text(b"\0")))));
        assert_eq!(state(&app, id), State::Conflict(theirs.clone()));
        assert!(in_window(&app, id).is_some(), "asked again");

        // Keeping this computer's version sends what the copy holds now,
        // over the device's version the person saw and no other.
        std::fs::write(&test.copy, "mine, as saved").unwrap();
        round(&mut app, Message::DeviceCopy(Event::KeepLocal(id))).await;
        let copy = &app.device_copies[&id];
        assert_eq!(copy.state, State::Sending);
        assert_eq!(copy.record.base, theirs);
        assert!(
            copy.record
                .submitted
                .contains(&copy_edits::digest("mine, as saved"))
        );
        assert!(in_window(&app, id).is_none(), "the choice is made");
    }

    /// Keeping this computer's version of a copy that no longer holds text
    /// sends nothing, and says why.
    #[tokio::test]
    async fn keeping_a_copy_that_is_not_text_sends_nothing() {
        let test = writable("/remote/project", "first", "original");
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        changed(&mut app, id, "mine");
        // Binary content saved while the save is under way is read again
        // once it ends rather than forgotten.
        drop(app.update(Message::DeviceCopy(Event::Changed(id, not_text(b"\0")))));
        assert!(app.device_copies[&id].dirty);
        let theirs = Base {
            text: "theirs".into(),
            revision: other_revision(),
        };
        std::fs::write(&test.copy, b"\0binary").unwrap();
        round(
            &mut app,
            Message::DeviceCopy(Event::Sent {
                id,
                content: "mine".into(),
                sent: Sent::Conflict(theirs.clone()),
            }),
        )
        .await;
        assert_eq!(state(&app, id), State::Conflict(theirs.clone()));
        round(&mut app, Message::DeviceCopy(Event::KeepLocal(id))).await;
        assert!(matches!(state(&app, id), State::Failed(_)));
        let notice = in_window(&app, id).unwrap();
        assert!(
            notice.message.contains("only UTF-8 text up to 512 KiB"),
            "{}",
            notice.message
        );
        assert_eq!(app.device_copy_choices(id)[0].0, "Try again");
    }

    /// The device's version, written over the copy, really replaces it only
    /// while the copy still holds what the person chose against; the copy
    /// is replaced before its record says it was.
    #[tokio::test]
    async fn keeping_the_devices_version_replaces_the_copy_and_its_record() {
        let test = writable("/remote/project", "first", "original");
        let folder = test.copy.parent().unwrap().to_owned();
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        std::fs::write(&test.copy, "mine").unwrap();
        changed(&mut app, id, "mine");
        let theirs = Base {
            text: "theirs".into(),
            revision: other_revision(),
        };
        sent(&mut app, id, "mine", Sent::Conflict(theirs.clone()));

        // Saved again after the choice was offered: kept, and asked again.
        std::fs::write(&test.copy, "mine, since").unwrap();
        round(&mut app, Message::DeviceCopy(Event::KeepDevice(id))).await;
        assert_eq!(std::fs::read_to_string(&test.copy).unwrap(), "mine, since");
        assert_eq!(state(&app, id), State::Conflict(theirs.clone()));
        assert_eq!(
            app.device_copies[&id].local,
            Change::Text("mine, since".into())
        );
        assert!(in_window(&app, id).is_some());
        let record = folder.join(".cagents-device-file.json");
        assert!(
            !std::fs::read_to_string(&record)
                .unwrap_or_default()
                .contains("theirs"),
            "the record follows its copy"
        );

        round(&mut app, Message::DeviceCopy(Event::KeepDevice(id))).await;
        assert_eq!(std::fs::read_to_string(&test.copy).unwrap(), "theirs");
        let copy = &app.device_copies[&id];
        assert_eq!(copy.state, State::Idle);
        assert_eq!(copy.record.base, theirs);
        assert!(std::fs::read_to_string(&record).unwrap().contains("theirs"));
        assert!(app.device_copy_choices(id).is_empty());
        let notice = in_window(&app, id).unwrap();
        assert_eq!(
            notice.severity,
            NoticeSeverity::Warning,
            "stays until the person has read it"
        );
        assert!(
            notice
                .message
                .contains("reload it there; saving them again sends them to"),
            "{}",
            notice.message
        );
    }

    #[tokio::test]
    async fn a_failed_save_keeps_the_edit_and_offers_to_try_again() {
        let test = writable("/remote/project", "first", "original");
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        changed(&mut app, id, "mine");
        sent(
            &mut app,
            id,
            "mine",
            Sent::Failed("Lost the connection to the device".into()),
        );
        let notice = in_window(&app, id).unwrap();
        assert_eq!(notice.severity, NoticeSeverity::Error);
        assert_eq!(
            notice.message,
            "Couldn't save first to the device. Your edits are kept in this computer's copy."
        );
        assert!(
            notice
                .details
                .unwrap()
                .contains(&test.copy.display().to_string())
        );
        assert_eq!(app.device_copies[&id].record.base.text, "original");
        let choices: Vec<_> = app
            .device_copy_choices(id)
            .into_iter()
            .map(|(label, ..)| label)
            .collect();
        assert_eq!(choices, ["Try again"]);

        // A copy still changing when read after a save waits for its
        // watch rather than fail.
        app.resolve_notice(NoticeKey::DeviceCopy(id));
        drop(app.update(Message::DeviceCopy(Event::Unread { id, asked: false })));
        assert!(in_window(&app, id).is_none());
        drop(app.update(Message::DeviceCopy(Event::Unread { id, asked: true })));
        assert!(in_window(&app, id).is_some(), "a choice's read answers");

        // Trying again when the copy is back to what the device holds
        // leaves nothing to send, and nothing to report.
        round(&mut app, Message::DeviceCopy(Event::Retry(id))).await;
        assert_eq!(state(&app, id), State::Idle);
        assert!(in_window(&app, id).is_none());

        // A copy that went missing fails again, saying so.
        changed(&mut app, id, "mine");
        sent(&mut app, id, "mine", Sent::Failed("again".into()));
        std::fs::remove_file(&test.copy).unwrap();
        round(&mut app, Message::DeviceCopy(Event::Retry(id))).await;
        assert!(matches!(state(&app, id), State::Failed(_)));
        assert!(
            in_window(&app, id)
                .unwrap()
                .details
                .unwrap()
                .contains("missing")
        );
        // Saving it again in the app sends it again.
        changed(&mut app, id, "mine");
        assert_eq!(state(&app, id), State::Sending);
    }

    /// A copy whose watch fails says so once, and stops saying it once the
    /// watch is back.
    #[test]
    fn a_lost_watch_is_reported_once_and_withdrawn_when_back() {
        let test = writable("/remote/project", "first", "original");
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        let unwatched = |app: &mut Cagents| {
            drop(app.update(Message::DeviceCopy(Event::Changed(
                id,
                Change::Unwatched("no watches left".into()),
            ))));
        };
        unwatched(&mut app);
        assert!(in_window(&app, id).is_some());
        app.resolve_notice(NoticeKey::DeviceCopy(id));
        unwatched(&mut app);
        assert!(in_window(&app, id).is_none(), "said once");
        // The watch's first read once it's back.
        changed(&mut app, id, "original");
        unwatched(&mut app);
        assert!(in_window(&app, id).is_some(), "a new failure says so");
        changed(&mut app, id, "original");
        assert!(in_window(&app, id).is_none(), "withdrawn once it's back");
    }

    /// A save the device answered from a changed file that loses nothing,
    /// such as one whose revision alone changed, goes again from it, a
    /// bounded number of times.
    #[test]
    fn a_save_goes_again_from_a_device_file_whose_change_lost_nothing() {
        let test = writable("/remote/project", "first", "original");
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        changed(&mut app, id, "mine");
        for _ in 0..MAX_RESENDS {
            let touched = Base {
                text: "original".into(),
                revision: other_revision(),
            };
            sent(&mut app, id, "mine", Sent::Resend(touched.clone()));
            assert_eq!(state(&app, id), State::Sending);
            assert_eq!(app.device_copies[&id].record.base, touched);
        }
        sent(
            &mut app,
            id,
            "mine",
            Sent::Resend(Base {
                text: "original".into(),
                revision: other_revision(),
            }),
        );
        assert!(matches!(state(&app, id), State::Failed(_)));
    }
}
