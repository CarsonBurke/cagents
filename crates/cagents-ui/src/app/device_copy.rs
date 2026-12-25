//! Device files opened in this computer's app whose saves go back to the
//! device: the window watches each writable copy, sends what settles there
//! over the version of the file it was taken from, and asks the person which
//! version to keep when the device file changed meanwhile. See
//! `device_service::copy_edits` for the copy's record and its lifetime.
use super::*;
use crate::device_service::copy_edits::{self, Base, Content, Gone, Reason, Record, Sent};
use notify::Watcher as _;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

mod dialog;
mod patch;
pub(super) use dialog::{Comparison, banner_choice_id, comparison_focus};

/// How long a copy must go without a change before what it holds counts as
/// saved: an editor saves in several steps, by writing in place, by
/// truncating and writing, or by renaming a finished file into place.
const QUIET: Duration = Duration::from_millis(400);
/// How long one that is still open for writing must: its app may work for a
/// while between two writes, or after emptying it. One that keeps the file
/// open after a save is taken at its word then.
const QUIET_WHILE_OPEN: Duration = Duration::from_secs(10);
/// How long a copy whose watch couldn't be armed waits to try again.
const WATCH_RETRY: Duration = Duration::from_secs(10);
/// A lock release produces no file notification, even with a directory watch.
const LEFT_COPY_INTERVAL: Duration = Duration::from_secs(15);
/// How many times in a row a save is sent again from a device file whose
/// change lost nothing, before it counts as failed.
const MAX_RESENDS: u8 = 3;
/// How many returns of the device in a row may send a save that still gets no
/// answer. A device that answers everything but this save seems to go and
/// come back around each attempt, which must not go on forever.
const MAX_RETURNS: u8 = 5;

/// The events that may change a copy. Notify passes its `Any` and `Other`
/// events, such as a rescan after its queue overflowed, whatever the mask.
const WATCHED: notify::EventKindMask = notify::EventKindMask::CREATE
    .union(notify::EventKindMask::MODIFY_DATA)
    .union(notify::EventKindMask::MODIFY_NAME)
    .union(notify::EventKindMask::ACCESS_CLOSE);

/// A copy whose saves go back to the device.
pub(super) struct EditedCopy {
    pub(super) copy: PathBuf,
    record: Record,
    /// The save under way added the last digest `record` holds as submitted,
    /// which is taken off again if the device certainly didn't take it.
    newly_submitted: bool,
    name: String,
    /// Opened from the device dialog's Files, whose notices it reports to
    /// while the dialog is open.
    in_dialog: bool,
    /// What it last said in the device dialog, which a notice with a choice
    /// takes the place of while the dialog still says it.
    dialog_said: Option<String>,
    /// What the copy held when it last settled.
    local: Change,
    /// `local` is what the person discarded for the device's version,
    /// as [`Record::set_aside`] says, worked out as it settles.
    local_discarded: bool,
    state: State,
    /// The copy settled while a save or a replacement was under way: read
    /// it again once that ends, since only then is what it holds next.
    dirty: bool,
    /// How many times a save went again by itself since one was saved or the
    /// person last acted: see [`MAX_RESENDS`].
    resends: u8,
    /// The device answered again while a save was under way, which went to the
    /// connection from before, or while the person was asked about discarding
    /// one it didn't answer: that save goes again should it get no answer, or
    /// once the person keeps the edits.
    returned: bool,
    /// How many times a save went again because the device came back, since
    /// one was saved, made anew or the person last acted: see
    /// [`MAX_RETURNS`].
    returns: u8,
    /// How far the notice of a large save under way last said it had come,
    /// in tenths.
    tenths: u64,
    /// The watch is down, and the window's notices say so.
    unwatched: bool,
    /// Keeps other windows off the copy while this one watches it.
    /// Mutating workers keep their own reference if the window closes.
    hold: Arc<std::fs::File>,
}

impl EditedCopy {
    /// The copy holds what it was taken from again, while the device may hold
    /// an edit whose save went unanswered.
    fn undone(&self) -> bool {
        !self.record.submitted.is_empty() && self.local.content() == Some(&self.record.base.content)
    }

    /// The device gave its last save no answer, and the person isn't being
    /// asked about discarding it.
    fn unanswered(&self) -> bool {
        matches!(
            self.state,
            State::Failed {
                failure: Failure::Unanswered(_),
                discard: false,
            }
        )
    }

    /// Forgets the submission of a save the device certainly didn't take. An
    /// earlier one of the same content that went unanswered stays.
    fn withdraw_submission(&mut self) {
        if std::mem::take(&mut self.newly_submitted) {
            self.record.submitted.pop();
        }
    }

    /// The device's version and this computer's of a copy in conflict, when
    /// both are text, which is all that compares.
    fn versions(&self) -> Option<(&str, &str)> {
        match (&self.state, self.local.text()) {
            (
                State::Conflict(Base {
                    content: Content::Text(device),
                    ..
                }),
                Some(local),
            ) => Some((device, local)),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    /// In step with the device, or waiting for the next save.
    Idle,
    Sending,
    /// Putting the device's version in place of the copy's, which set aside
    /// the text with the digest `set_aside`.
    Replacing {
        device: Base,
        set_aside: Option<String>,
    },
    /// The device file changed to this; the person chooses which to keep.
    Conflict(Base),
    /// The last save didn't happen. `discard` while the person is asked
    /// whether to throw the copy's edits away.
    Failed {
        failure: Failure,
        discard: bool,
    },
}

/// Why a save didn't happen.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Failure {
    /// The device or this computer refused it, for this reason.
    Refused(String),
    /// The device gave no answer: it goes again once the device does.
    Unanswered(String),
    /// The device's cagents saves only text, which the copy isn't.
    Outdated,
    /// The device file is no longer where the copy was taken from.
    Gone(Gone),
}

impl From<Reason> for Failure {
    fn from(reason: Reason) -> Self {
        if reason.lost {
            Self::Unanswered(reason.text)
        } else {
            Self::Refused(reason.text)
        }
    }
}

/// The copies whose saves the device didn't answer, going to it one after
/// another now that it answers again.
#[derive(Default)]
pub(super) struct Returning {
    /// The one being read or sent.
    current: Option<uuid::Uuid>,
    waiting: VecDeque<uuid::Uuid>,
}

/// What a copy's watch saw settle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Holds(Content),
    /// The copy couldn't be watched, and why.
    Unwatched(String),
}

impl Change {
    /// What the copy held, if it could be read.
    fn content(&self) -> Option<&Content> {
        match self {
            Self::Holds(content) => Some(content),
            Self::Unwatched(_) => None,
        }
    }

    /// The text the copy held, if it was text.
    fn text(&self) -> Option<&str> {
        match self {
            Self::Holds(Content::Text(text)) => Some(text),
            _ => None,
        }
    }
}

/// What putting the device's version in place of the copy's came to.
#[derive(Clone, Debug)]
pub enum Replaced {
    /// The copy holds this, the device's version as it is now.
    Done(Base),
    /// The copy changed since the choice was offered, to this, and keeps it.
    Changed(Change),
    Failed(String),
}

#[derive(Clone, Debug)]
pub enum Event {
    Changed(uuid::Uuid, Change),
    /// The result of an on-demand read, with `asked` set for a person’s choice.
    Read {
        id: uuid::Uuid,
        change: Option<Change>,
        asked: bool,
    },
    /// What the copy holds now that the device answers again: see
    /// [`Returning`].
    Returned {
        id: uuid::Uuid,
        change: Option<Change>,
    },
    /// The device holds this many bytes of a save under way, of how many.
    Sending {
        id: uuid::Uuid,
        received: u64,
        total: u64,
    },
    Sent {
        id: uuid::Uuid,
        content: Content,
        sent: Sent,
    },
    KeepDevice(uuid::Uuid),
    KeepLocal(uuid::Uuid),
    /// Compares the two versions of a copy in conflict in the device dialog.
    Compare(uuid::Uuid),
    Compared {
        id: uuid::Uuid,
        read: u64,
        prepared: patch::Prepared,
    },
    CompareView(chat_ui::patch_view::Event),
    /// Leaves the comparison for what the device dialog showed before it.
    CloseComparison,
    Retry(uuid::Uuid),
    /// Shows the copy in the system's file manager.
    Reveal(uuid::Uuid),
    /// Asks whether to throw away the edits of a copy that couldn't be
    /// saved; `confirmed` throws them away, and `false` keeps them.
    Discard {
        id: uuid::Uuid,
        confirmed: bool,
    },
    /// Keeps the edits the person was asked about discarding.
    KeepEdits(uuid::Uuid),
    /// What deleting a discarded copy came to: whether its folder stays,
    /// for something else saved in it.
    Discarded {
        id: uuid::Uuid,
        name: String,
        folder: PathBuf,
        removed: Result<bool, String>,
    },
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

pub(super) fn folder(copy: &Path) -> &Path {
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

/// Whether an app has `copy` open for writing after `event`, or `None` when
/// the event doesn't say. Only Linux says when one closes it.
fn left_open(event: &notify::Event) -> Option<bool> {
    use notify::event::{AccessKind, AccessMode, EventKind, ModifyKind};
    if !cfg!(target_os = "linux") {
        return None;
    }
    match event.kind {
        EventKind::Create(_) | EventKind::Modify(ModifyKind::Data(_)) => Some(true),
        // A finished file took its place.
        EventKind::Modify(ModifyKind::Name(_))
        | EventKind::Access(AccessKind::Close(AccessMode::Write)) => Some(false),
        _ => None,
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
    let content = Content::read(copy).ok()?;
    let after = std::fs::metadata(copy).ok()?;
    (stamp(&before) == stamp(&after)).then_some(Change::Holds(content))
}

/// What settles in `copy` after each change, `quiet` after the last event
/// that may have changed it, or [`QUIET_WHILE_OPEN`] while an app has it open
/// for writing, starting with what it holds once watched. A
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
            let open = Arc::new(AtomicBool::new(false));
            let watcher = {
                let look = look.clone();
                let rearm = rearm.clone();
                let open = open.clone();
                let target = copy.clone();
                cagents::path_watch::PathWatcher::new(
                    move |event: notify::Result<notify::Event>| match signal(&event, &target) {
                        Signal::None => {}
                        Signal::Look => {
                            if let Some(left) = event.as_ref().ok().and_then(left_open) {
                                open.store(left, Ordering::Relaxed);
                            }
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
                // Until the copy has gone long enough without a change.
                loop {
                    let wait = if open.load(Ordering::Relaxed) {
                        quiet.max(QUIET_WHILE_OPEN)
                    } else {
                        quiet
                    };
                    match tokio::time::timeout(wait, receiver.recv()).await {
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
/// Bind the copy's write-back to the window's selected device. `progress`
/// hears how many bytes of a file sent whole the device holds, of how many.
fn send(copy: &Path, record: &Record, content: &Content, progress: impl FnMut(u64, u64)) -> Sent {
    use crate::device_service::copy_edits::{Save, SaveFailure};
    use crate::device_service::{
        Operation, ReadConnection, ReadFailure, Reply, file_replace, request_editor_write,
        request_observed,
    };

    // Asked only when a failed save's file can't be read back, on one
    // connection in one budget: a device that stopped answering leaves the
    // failure as it is soon, not once per folder.
    const BUDGET: std::time::Duration = std::time::Duration::from_secs(5);
    let mut connection = None;
    let listed = move |folder: &Path| {
        let open = || {
            ReadConnection::open_until(0, |_| String::new(), std::time::Instant::now() + BUDGET)
                .ok()
        };
        let listing = connection
            .get_or_insert_with(open)
            .as_mut()?
            .request(Operation::List {
                path: folder.to_owned(),
            });
        match listing {
            Ok(Reply::Directory { entries, .. }) => {
                Some(entries.into_iter().map(|entry| entry.name).collect())
            }
            Ok(_) | Err(ReadFailure::Failed(_)) => None,
            Err(ReadFailure::Disconnected { .. }) => {
                connection = Some(None);
                None
            }
        }
    };
    copy_edits::send(
        copy,
        record,
        content,
        |save| match save {
            Save::Text(request) => request_editor_write(request),
            Save::File {
                root,
                path,
                expected,
                sha256,
            } => file_replace::request_replace(copy, root, path, expected, sha256, progress)
                .map_err(|failure| match failure {
                    file_replace::Failure::Outdated => SaveFailure::Outdated,
                    file_replace::Failure::Failed(reason) => SaveFailure::Failed(reason),
                    file_replace::Failure::Unanswered(reason) => SaveFailure::Unanswered(reason),
                }),
        },
        request_observed,
        listed,
    )
}

/// Puts the device's version, `record`'s base, in place of the copy while the
/// copy still holds `chosen_against`, then records it as the copy's base. The
/// copy is replaced first: a record ahead of its copy would send the edit it
/// still holds over the version the person chose to keep.
///
/// `cancel` ends reading a version that isn't text, and leaves the copy as
/// it is.
fn keep_device(
    copy: &Path,
    mut record: Record,
    chosen_against: Option<&Content>,
    cancel: &CancellationToken,
) -> Replaced {
    let holds = |held: &Content| Some(held) == chosen_against;
    let replaced = match &record.base.content {
        Content::Text(text) => copy_edits::replace_holding(copy, text.as_bytes(), holds)
            .map_err(|error| error.to_string()),
        Content::File(_) => match fetch_device_version(&record, cancel) {
            Ok((fetched, base)) => {
                record.base = base;
                let replaced = copy_edits::replace_holding_with(copy, &fetched, holds)
                    .map_err(|error| error.to_string());
                // Its folder is its own, and holds it still if the copy
                // couldn't take it.
                let _ = std::fs::remove_dir_all(folder(&fetched));
                replaced
            }
            Err(error) => Err(error),
        },
    };
    match replaced {
        Ok(Ok(())) => {
            if let Err(error) = copy_edits::save_record(folder(copy), &record) {
                // The copy holds the device's version, which a later window
                // sends from the earlier base and finds saved.
                tracing::warn!(%error, "could not record a device file copy's new base");
            }
            Replaced::Done(record.base)
        }
        Ok(Err(held)) => Replaced::Changed(Change::Holds(held)),
        Err(error) => Replaced::Failed(error),
    }
}

/// Fetches the device file `record` names, which only its digest is known of,
/// and the version that is: what the device holds now, which may be newer
/// than the one the person chose to keep.
fn fetch_device_version(
    record: &Record,
    cancel: &CancellationToken,
) -> Result<(PathBuf, Base), String> {
    use crate::device_service::{copy_edits::Observed, file_download, request_observed_unless};
    let fetched = file_download::fetch(&record.root, &record.path, cancel, |_, _| {})?;
    let base = match (
        Content::read(&fetched),
        request_observed_unless(&record.root, &record.path, cancel),
    ) {
        (
            Ok(held),
            Ok(Observed {
                content,
                revision: Some(revision),
            }),
        ) if content == held => Ok(Base { content, revision }),
        (Err(error), _) => Err(error.to_string()),
        (_, Err(copy_edits::ReadOnly::Unreadable(error) | copy_edits::ReadOnly::Local(error))) => {
            Err(error)
        }
        _ => Err(format!(
            "{} changed while its version was fetched",
            record.device
        )),
    };
    match base {
        Ok(base) => Ok((fetched, base)),
        Err(error) => {
            let _ = std::fs::remove_dir_all(folder(&fetched));
            Err(error)
        }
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
        self.external_opens.device_copies.insert(
            id,
            EditedCopy {
                copy,
                name,
                in_dialog,
                dialog_said: None,
                local: Change::Holds(writable.record.base.content.clone()),
                local_discarded: false,
                record: writable.record,
                newly_submitted: false,
                state: State::Idle,
                dirty: false,
                resends: 0,
                returned: false,
                returns: 0,
                tenths: 0,
                unwatched: false,
                hold: writable.hold,
            },
        );
        id
    }

    pub(super) fn device_copy_subscription(&self) -> Subscription<Message> {
        let copies = self.external_opens.device_copies.iter().map(|(&id, copy)| {
            Subscription::run_with((id, copy.copy.clone()), watch).map(Message::DeviceCopy)
        });
        let left = crate::device::selected().map(|device| {
            Subscription::run_with(device.name.as_str(), watch_left).map(Message::DeviceCopy)
        });
        Subscription::batch(copies.chain(left))
    }

    /// Reports on the copy `id`'s saves where its open was reported: in the
    /// device dialog while it is open, if the dialog opened it or the person
    /// chose there, and in the window's notices otherwise. A notice with a
    /// choice is always in the window's notices, which keep it once Device
    /// closes; while Device is open, its banner shows the notice with its
    /// choices.
    fn report_device_copy(&mut self, id: uuid::Uuid, notice: TransientNotice, choice: bool) {
        let Some(copy) = self.external_opens.device_copies.get_mut(&id) else {
            return;
        };
        let notice = notice.with_key(NoticeKey::DeviceCopy(id));
        if copy.in_dialog && self.device_ui.open {
            if !choice {
                let text = notice.into_text();
                copy.dialog_said = Some(text.clone());
                self.device_ui.notice = Some(text);
                // What the window's notices said of it before the dialog
                // opened, such as how far the save had come, is over.
                self.resolve_notice(NoticeKey::DeviceCopy(id));
                return;
            }
            // The banner says what the copy waits on, which what the dialog
            // last said about it no longer is.
            if let Some(said) = copy.dialog_said.take()
                && self.device_ui.notice.as_ref() == Some(&said)
            {
                self.device_ui.notice = None;
            }
        }
        self.status = Some(notice);
    }

    /// Reports what the copy `id` waits on the person for: which version to
    /// keep, or whether to try a failed save again. Reported again as the
    /// copy settles, so a dismissed or expired notice never strands it.
    fn report_device_copy_state(&mut self, id: uuid::Uuid) {
        if let Some(notice) = self.device_copy_notice(id) {
            self.report_device_copy(id, notice, true);
        }
    }

    /// What the copy `id` waits on the person for, as its notice says it.
    fn device_copy_notice(&self, id: uuid::Uuid) -> Option<TransientNotice> {
        let copy = self.external_opens.device_copies.get(&id)?;
        let (name, device) = (&copy.name, &copy.record.device);
        let location = copy_location(&copy.copy);
        let kept = "Your edits are kept in this computer's copy.";
        let choose = format!(
            "Keeping {device}'s version discards your edits; saving this computer's version \
             replaces {device}'s."
        );
        Some(match (&copy.state, &copy.local) {
            // An app that saved the discarded edits again likely still
            // holds them in what it saves next, so that asks too.
            (State::Conflict(device), _)
                if copy.record.set_aside.is_some() && *device == copy.record.base =>
            {
                TransientNotice::warning(Raised::Background, format!(
                    "This computer's app saved {name} again after you discarded your edits for \
                     {device}'s version, so it wasn't sent to {device}. {choose}",
                    device = copy.record.device
                ))
                .with_details(location)
            }
            (State::Conflict(_), _) => TransientNotice::warning(Raised::Asked, format!(
                "{name} changed on {device} since this computer's copy was opened or last \
                 saved, so your edits weren't saved there. {choose}"
            ))
            .with_details(location),
            (
                State::Failed {
                    discard: true,
                    failure,
                },
                _,
            ) => TransientNotice::warning(Raised::Asked, match failure {
                Failure::Gone(_) => format!(
                    "Discard your edits to {name}? They're only in this computer's copy, which \
                     will be deleted."
                ),
                Failure::Refused(_) | Failure::Unanswered(_) | Failure::Outdated => format!(
                    "Discard your edits to {name}? This computer's copy will be deleted; {name} \
                     on {device} stays as it is."
                ),
            })
            .with_details(location),
            (
                State::Failed {
                    failure: Failure::Outdated,
                    ..
                },
                _,
            ) => TransientNotice::error(Raised::Asked, format!(
                "Couldn't save {name} to {device}, which runs an older cagents that takes back \
                 only UTF-8 text up to {} KiB. Update it from the device banner, then try again. \
                 {kept}",
                crate::device_service::MAX_TEXT_BYTES / 1024
            ))
            .with_details(location),
            (
                State::Failed {
                    failure: Failure::Gone(Gone::File),
                    ..
                },
                _,
            ) => TransientNotice::error(Raised::Asked, format!(
                "Couldn't save {name} to {device}: it was deleted or renamed there. {kept}"
            ))
            .with_details(location),
            (
                State::Failed {
                    failure: Failure::Gone(Gone::Folder(folder)),
                    ..
                },
                _,
            ) => TransientNotice::error(Raised::Asked, format!(
                "Couldn't save {name} to {device}: the folder {} that held it was deleted or \
                 renamed there. {kept}",
                folder.display()
            ))
            .with_details(location),
            (
                State::Failed {
                    failure: Failure::Refused(reason) | Failure::Unanswered(reason),
                    ..
                },
                _,
            ) => {
                let left = if copy.undone() {
                    format!("The edit you undid may still be on {device}.")
                } else {
                    kept.to_owned()
                };
                TransientNotice::error(
                    Raised::Asked,
                    format!("Couldn't save {name} to {device}. {left}"),
                )
                .with_details(format!("{reason}\n{location}"))
            }
            _ => return None,
        })
    }

    pub(super) fn update_device_copy(&mut self, event: Event) -> Task<Message> {
        // A choice in the device dialog's banner can take the banner, and
        // the control the keyboard was on, with it.
        let chose = match event {
            Event::KeepDevice(id)
            | Event::KeepLocal(id)
            | Event::Retry(id)
            | Event::Discard {
                id,
                confirmed: true,
            } if self.device_ui.open => Some((id, self.device_copies_waiting())),
            _ => None,
        };
        let settles = match event {
            Event::Returned { id, .. } => Some((id, false)),
            Event::Sent { id, .. } => Some((id, true)),
            _ => None,
        };
        let task = self.device_copy_event(event);
        let task = match settles {
            Some((id, sent)) => Task::batch([task, self.returned_copy_settled(id, sent)]),
            None => task,
        };
        match chose {
            Some((id, waiting)) => {
                Task::batch([task, self.refocus_after_device_copy_choice(id, &waiting)])
            }
            None => task,
        }
    }

    /// The device answers again: the saves it gave no answer to go to it
    /// once more, one after another, as Try again sends each. One it answers,
    /// whatever it says, isn't sent again by itself.
    pub(super) fn send_unanswered_device_copies(&mut self) -> Task<Message> {
        let current = self.external_opens.copies_returning.current;
        let mut waiting = Vec::new();
        for (&id, copy) in &mut self.external_opens.device_copies {
            match copy.state {
                State::Sending
                | State::Failed {
                    failure: Failure::Unanswered(_),
                    discard: true,
                } => copy.returned = true,
                _ if copy.unanswered() && current != Some(id) => waiting.push(id),
                _ => {}
            }
        }
        self.external_opens.copies_returning.waiting = waiting.into();
        self.send_next_returned_copy()
    }

    /// Sends the next copy [`Self::send_unanswered_device_copies`] left
    /// waiting, unless one is on its way or none still waits for the device.
    fn send_next_returned_copy(&mut self) -> Task<Message> {
        let opens = &mut self.external_opens;
        if opens.copies_returning.current.is_some() {
            return Task::none();
        }
        while let Some(id) = opens.copies_returning.waiting.pop_front() {
            if opens
                .device_copies
                .get(&id)
                .is_some_and(|copy| copy.unanswered() && copy.returns < MAX_RETURNS)
            {
                opens.copies_returning.current = Some(id);
                return self.read_device_copy_as(id, move |change| Event::Returned { id, change });
            }
        }
        Task::none()
    }

    /// Sends the copy `id`, read as its turn came, unless something else
    /// became of it meanwhile. One that is missing, or holds other than what
    /// last settled, may be half written: it keeps its notice, and its watch
    /// sends what settles.
    fn send_returned_copy(&mut self, id: uuid::Uuid, change: Option<Change>) -> Task<Message> {
        let opens = &mut self.external_opens;
        if opens.copies_returning.current != Some(id) {
            return Task::none();
        }
        let Some((copy, change)) = opens.device_copies.get_mut(&id).zip(change) else {
            return Task::none();
        };
        if !copy.unanswered() || copy.local != change {
            return Task::none();
        }
        copy.returns += 1;
        copy.resends = 0;
        self.device_copy_changed(id, change)
    }

    /// The copy `id` was read as its turn came or, with `sent`, a save of it
    /// ended: the next one waiting for the device goes, or this one again, if
    /// the device came back only after its save was on its way.
    fn returned_copy_settled(&mut self, id: uuid::Uuid, sent: bool) -> Task<Message> {
        let opens = &mut self.external_opens;
        let copy = opens.device_copies.get_mut(&id);
        if copy
            .as_ref()
            .is_some_and(|copy| copy.state == State::Sending)
        {
            return Task::none();
        }
        let current = opens.copies_returning.current == Some(id);
        if current {
            opens.copies_returning.current = None;
        }
        if let Some(copy) = copy.filter(|copy| sent && copy.unanswered()) {
            if std::mem::take(&mut copy.returned) {
                opens.copies_returning.waiting.push_back(id);
            } else if current {
                // Gone again: the rest would only wait on it in turn.
                opens.copies_returning.waiting.clear();
            }
        }
        self.send_next_returned_copy()
    }

    fn device_copy_event(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Changed(id, change) => self.device_copy_watched(id, change),
            Event::Read { id, change, asked } => match change {
                Some(change) => self.device_copy_changed(id, change),
                None => self.device_copy_unread(id, asked),
            },
            Event::Returned { id, change } => self.send_returned_copy(id, change),
            Event::Sending {
                id,
                received,
                total,
            } => {
                self.device_copy_sending(id, received, total);
                Task::none()
            }
            Event::Sent { id, content, sent } => self.device_copy_sent(id, content, sent),
            Event::KeepDevice(id) => {
                self.chose_in_device_dialog(id);
                let kept = self.keep_device_version(id);
                Task::batch([kept, self.leave_device_copy_comparison(id, true)])
            }
            Event::Replaced(id, replaced) => self.device_version_kept(id, replaced),
            Event::KeepLocal(id) => {
                self.chose_in_device_dialog(id);
                let Some(copy) = self.external_opens.device_copies.get_mut(&id) else {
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
                copy.record.set_aside = None;
                copy.local_discarded = false;
                copy.resends = 0;
                copy.state = State::Idle;
                self.resolve_notice(NoticeKey::DeviceCopy(id));
                // Recorded, so a later window doesn't ask about edits the
                // person chose to keep should this read come to nothing.
                let recorded = self.record_device_copy(id);
                let read = self.read_device_copy(id, true);
                Task::batch([recorded, read, self.leave_device_copy_comparison(id, true)])
            }
            Event::Compare(id) => self.compare_device_copy(id),
            Event::Compared { id, read, prepared } => {
                self.device_copy_compared(id, read, prepared);
                Task::none()
            }
            Event::CompareView(event) => self.device_copy_comparison_view(event),
            Event::CloseComparison => self.close_device_copy_comparison(),
            Event::Retry(id) => {
                self.chose_in_device_dialog(id);
                let Some(copy) = self.external_opens.device_copies.get_mut(&id) else {
                    return Task::none();
                };
                if !matches!(copy.state, State::Failed { discard: false, .. }) {
                    return Task::none();
                }
                copy.resends = 0;
                copy.returns = 0;
                // What the copy holds now, which may not be what last
                // failed, answers it; a failure again says so again.
                self.resolve_notice(NoticeKey::DeviceCopy(id));
                self.read_device_copy(id, true)
            }
            Event::Reveal(id) => {
                let Some(copy) = self.external_opens.device_copies.get(&id) else {
                    return Task::none();
                };
                let path = copy.copy.clone();
                cosmic::task::future(async move {
                    Message::FileRevealed(file_manager::reveal(&path).await)
                })
            }
            Event::Discard { id, confirmed } => {
                self.chose_in_device_dialog(id);
                self.discard_device_copy(id, confirmed)
            }
            Event::KeepEdits(id) => {
                let asked = match self
                    .external_opens
                    .device_copies
                    .get_mut(&id)
                    .map(|copy| &mut copy.state)
                {
                    Some(State::Failed { discard, .. }) => std::mem::take(discard),
                    _ => false,
                };
                if !asked {
                    return Task::none();
                }
                self.report_device_copy_state(id);
                self.report_status_notice();
                let focused = self.focus_device_copy_choice(id, "discard");
                // The device came back while the question stood.
                let returned = self
                    .external_opens
                    .device_copies
                    .get_mut(&id)
                    .is_some_and(|copy| std::mem::take(&mut copy.returned));
                if !returned {
                    return focused;
                }
                self.external_opens.copies_returning.waiting.push_back(id);
                Task::batch([focused, self.send_next_returned_copy()])
            }
            Event::Discarded {
                id,
                name,
                folder,
                removed,
            } => {
                // The app it was open in still shows them.
                let discarded = format!(
                    "Discarded your edits to {name}. If this computer's app still shows them, \
                     close it there without saving."
                );
                let notice = match removed {
                    Ok(false) => TransientNotice::success(Raised::Asked, discarded),
                    Ok(true) => TransientNotice::success(
                        Raised::Asked,
                        format!("{discarded} Other files in its folder were kept."),
                    )
                    .with_details(format!("Folder: {}", folder.display())),
                    // Its folder keeps its record, so the next window on
                    // this device asks again.
                    Err(error) => TransientNotice::error(
                        Raised::Asked,
                        format!(
                            "Couldn't delete this computer's copy of {name}, so your edits to it \
                         may come back."
                        ),
                    )
                    .with_details(error),
                };
                // Discarded from the device dialog's banner: it answers there.
                if self.device_ui.open {
                    self.resolve_notice(NoticeKey::DeviceCopy(id));
                    self.device_ui.notice = Some(notice.into_text());
                    return Task::none();
                }
                self.status = Some(notice.with_key(NoticeKey::DeviceCopy(id)));
                // In the notices, where the question the keyboard was on
                // went, before this update would add it.
                self.report_status_notice();
                self.refocus_notices()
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
        self.read_device_copy_as(id, move |change| Event::Read { id, change, asked })
    }

    /// Reads the copy `id` now, off the UI thread, for the `event` made of
    /// what it holds.
    fn read_device_copy_as(
        &self,
        id: uuid::Uuid,
        event: impl Fn(Option<Change>) -> Event + Send + 'static,
    ) -> Task<Message> {
        let Some(copy) = self.external_opens.device_copies.get(&id) else {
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
            move |change| cosmic::Action::App(Message::DeviceCopy(event(change))),
        )
    }

    /// Reads the copy `id` again if it settled while a save or a replacement
    /// was under way, now that it ended.
    fn settle_device_copy(&mut self, id: uuid::Uuid) -> Task<Message> {
        let dirty = self
            .external_opens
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
        let Some(copy) = self.external_opens.device_copies.get_mut(&id) else {
            return Task::none();
        };
        match copy.state {
            State::Sending | State::Replacing { .. } => {
                copy.dirty = true;
                Task::none()
            }
            State::Conflict(_) => {
                if !self.notice_stands(NoticeKey::DeviceCopy(id)) {
                    self.report_device_copy_state(id);
                }
                Task::none()
            }
            State::Idle | State::Failed { .. } if asked => self.device_copy_failed(
                id,
                Failure::Refused(
                    "this computer's copy is missing, or was changing as it was read".into(),
                ),
            ),
            State::Idle | State::Failed { .. } => Task::none(),
        }
    }

    fn device_copy_watched(&mut self, id: uuid::Uuid, change: Change) -> Task<Message> {
        let Some(copy) = self.external_opens.device_copies.get_mut(&id) else {
            return Task::none();
        };
        if let Change::Unwatched(error) = change {
            if std::mem::replace(&mut copy.unwatched, true) {
                return Task::none();
            }
            let message = format!(
                "Can't watch this computer's copy of {}. New edits won't go back to {} \
                 until watching resumes.",
                copy.record.root.join(&copy.record.path).display(),
                copy.record.device,
            );
            self.report_notice(
                TransientNotice::error(Raised::Background, message)
                    .with_key(NoticeKey::DeviceCopyWatch(id))
                    .with_details(error),
            );
            return Task::none();
        }
        // A new save, rather than what is read again after one failed. One
        // after a failure the person was told of goes with a single retry, so
        // an app that keeps saving doesn't keep the failure from them.
        copy.resends = match copy.state {
            State::Idle => 0,
            State::Failed { .. } => copy.resends.min(MAX_RESENDS - 1),
            _ => copy.resends,
        };
        copy.returns = 0;
        if std::mem::take(&mut copy.unwatched) {
            self.resolve_notice(NoticeKey::DeviceCopyWatch(id));
        }
        self.device_copy_changed(id, change)
    }

    fn device_copy_changed(&mut self, id: uuid::Uuid, change: Change) -> Task<Message> {
        let Some(copy) = self.external_opens.device_copies.get_mut(&id) else {
            return Task::none();
        };
        let other = copy.local != change;
        copy.local = change.clone();
        copy.local_discarded = copy.record.set_aside.as_ref().is_some_and(|set_aside| {
            change
                .content()
                .is_some_and(|content| content.digest() == *set_aside)
        });
        match (copy.state.clone(), change) {
            (State::Sending | State::Replacing { .. }, _) => {
                copy.dirty = true;
                Task::none()
            }
            // Settled on the device's version: nothing is left to choose.
            (State::Conflict(device), Change::Holds(content)) if content == device.content => {
                copy.record.base = device;
                copy.record.submitted.clear();
                copy.state = State::Idle;
                self.resolve_notice(NoticeKey::DeviceCopy(id));
                let recorded = self.record_device_copy(id);
                Task::batch([recorded, self.leave_device_copy_comparison(id, false)])
            }
            // Asked again with what the copy now holds, or when its notice
            // was dismissed or expired.
            (State::Conflict(_), _) => {
                if other || !self.notice_stands(NoticeKey::DeviceCopy(id)) {
                    self.report_device_copy_state(id);
                }
                if other {
                    return self.refresh_device_copy_comparison(id);
                }
                Task::none()
            }
            // Nothing to send, unless an earlier save went unanswered: the
            // device may hold what it sent, so the original goes over it.
            (state @ (State::Idle | State::Failed { .. }), Change::Holds(content))
                if content == copy.record.base.content && copy.record.submitted.is_empty() =>
            {
                copy.state = State::Idle;
                copy.resends = 0;
                if matches!(state, State::Failed { .. }) {
                    self.resolve_notice(NoticeKey::DeviceCopy(id));
                }
                Task::none()
            }
            // The edits the person discarded for the device's version, saved
            // back by an app that still held them: asked again rather than
            // sent over the version they kept.
            (state @ (State::Idle | State::Failed { .. }), Change::Holds(_))
                if copy.local_discarded =>
            {
                copy.state = State::Conflict(copy.record.base.clone());
                self.report_device_copy_state(id);
                if matches!(state, State::Failed { .. }) {
                    self.report_status_notice();
                    return self.refocus_notices();
                }
                Task::none()
            }
            (state @ (State::Idle | State::Failed { .. }), Change::Holds(content)) => {
                if matches!(state, State::Failed { .. }) {
                    // Its choices, and a question about discarding, are
                    // moot while this save goes, as with Try again.
                    self.resolve_notice(NoticeKey::DeviceCopy(id));
                    let sending = self.send_device_copy(id, content);
                    return Task::batch([sending, self.refocus_notices()]);
                }
                self.send_device_copy(id, content)
            }
            (State::Idle | State::Failed { .. }, Change::Unwatched(_)) => Task::none(),
        }
    }

    fn send_device_copy(&mut self, id: uuid::Uuid, content: Content) -> Task<Message> {
        let Some(copy) = self.external_opens.device_copies.get_mut(&id) else {
            return Task::none();
        };
        copy.state = State::Sending;
        copy.returned = false;
        copy.tenths = 0;
        // Something else goes now, so an app saving the discarded edits
        // again saves what the person chose to send.
        copy.record.set_aside = None;
        copy.local_discarded = false;
        let record = copy.record.clone();
        let digest = content.digest();
        copy.newly_submitted = !copy.record.submitted.contains(&digest);
        if copy.newly_submitted {
            copy.record.submitted.push(digest);
        }
        let path = copy.copy.clone();
        let hold = Arc::clone(&copy.hold);
        use cosmic::iced::futures::SinkExt;
        cosmic::task::stream(cosmic::iced::stream::channel(
            2,
            async move |mut output: cosmic::iced::futures::channel::mpsc::Sender<Message>| {
                let (sender, receiver) = async_channel::bounded(2);
                let work = async {
                    let sent = tokio::task::spawn_blocking(move || {
                        let _hold = hold;
                        let sent = send(&path, &record, &content, |received, total| {
                            let _ = sender.try_send((received, total));
                        });
                        (content, sent)
                    })
                    .await
                    .unwrap_or_else(|error| {
                        (
                            String::new().into(),
                            Sent::Unconfirmed(error.to_string().into()),
                        )
                    });
                    receiver.close();
                    sent
                };
                let mut reports = output.clone();
                let forward = async {
                    while let Ok((received, total)) = receiver.recv().await {
                        let _ = reports
                            .send(Message::DeviceCopy(Event::Sending {
                                id,
                                received,
                                total,
                            }))
                            .await;
                    }
                };
                let ((content, sent), ()) =
                    cosmic::iced::futures::future::join(work, forward).await;
                let _ = output
                    .send(Message::DeviceCopy(Event::Sent { id, content, sent }))
                    .await;
            },
        ))
    }

    /// Says how far a save has come, in tenths, for one large enough to take
    /// a while.
    fn device_copy_sending(&mut self, id: uuid::Uuid, received: u64, total: u64) {
        let Some(copy) = self
            .external_opens
            .device_copies
            .get_mut(&id)
            .filter(|copy| copy.state == State::Sending)
        else {
            return;
        };
        let tenths = received.saturating_mul(10) / total.max(1);
        if total <= crate::device_service::file_upload::PART_BYTES as u64
            || received >= total
            || tenths <= copy.tenths
        {
            return;
        }
        copy.tenths = tenths;
        let notice = TransientNotice::progress(
            Raised::Asked,
            NoticeKey::DeviceCopy(id),
            format!(
                "Saving {} to {}… {}%",
                copy.name,
                copy.record.device,
                tenths * 10
            ),
        );
        self.report_device_copy(id, notice, false);
    }

    /// Withdraws what [`Self::device_copy_sending`] said of a save that ended
    /// with nothing else to say.
    fn device_copy_not_sending(&mut self, id: uuid::Uuid) {
        let Some(copy) = self.external_opens.device_copies.get_mut(&id) else {
            return;
        };
        if std::mem::take(&mut copy.tenths) == 0 {
            return;
        }
        if let Some(said) = copy.dialog_said.take()
            && self.device_ui.notice.as_ref() == Some(&said)
        {
            self.device_ui.notice = None;
        }
        self.resolve_notice(NoticeKey::DeviceCopy(id));
    }

    fn device_copy_sent(&mut self, id: uuid::Uuid, content: Content, sent: Sent) -> Task<Message> {
        let Some(copy) = self.external_opens.device_copies.get_mut(&id) else {
            return Task::none();
        };
        if copy.state != State::Sending {
            return Task::none();
        }
        let device = copy.record.device.clone();
        if matches!(sent, Sent::Failed(_) | Sent::Outdated) {
            copy.withdraw_submission();
        }
        match sent {
            Sent::Saved { base, durability } => {
                copy.record.base = base;
                copy.record.submitted.clear();
                copy.resends = 0;
                copy.returns = 0;
                copy.state = State::Idle;
                let root = copy.record.root.clone();
                let path = copy.record.path.clone();
                let destination = root.join(&path);
                let saved = format!("Saved {} to {device}", destination.display());
                let notice = match durability {
                    None => TransientNotice::success(Raised::Asked, saved),
                    Some(error) => TransientNotice::warning(
                        Raised::Asked,
                        format!("{saved}, but it might not survive a power cut there, because its disk didn't confirm it."),
                    )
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
                    self.device_copy_not_sending(id);
                    self.settle_device_copy(id)
                } else {
                    self.device_copy_not_sending(id);
                    self.send_device_copy(id, content)
                }
            }
            // Past the limit the person is told, and what the copy holds
            // waits for its next save or Try again: read again now, it would
            // go again and take the failure back.
            Sent::Resend(_) => {
                copy.dirty = false;
                let reason = format!("{device} kept changing the file while it was saved");
                self.device_copy_failed(id, Failure::Refused(reason))
            }
            // The app saved again meanwhile, so what was sent is no longer
            // what the copy holds, which the device refuses: that goes next.
            Sent::Failed(_) | Sent::Unconfirmed(_) if copy.dirty && copy.resends < MAX_RESENDS => {
                copy.resends += 1;
                copy.state = State::Idle;
                self.device_copy_not_sending(id);
                self.settle_device_copy(id)
            }
            Sent::Outdated => {
                let failed = self.device_copy_failed(id, Failure::Outdated);
                Task::batch([failed, self.settle_device_copy(id)])
            }
            Sent::Failed(reason) | Sent::Unconfirmed(reason) => {
                copy.dirty = false;
                self.device_copy_failed(id, reason.into())
            }
            // The original, sent only to take back an edit the device turns
            // out not to have: nothing is left to save or choose.
            Sent::Gone(_) | Sent::Conflict(_) if content == copy.record.base.content => {
                copy.record.submitted.clear();
                copy.resends = 0;
                copy.state = State::Idle;
                self.device_copy_not_sending(id);
                self.settle_device_copy(id)
            }
            Sent::Gone(gone) => {
                copy.record.submitted.clear();
                let failed = self.device_copy_failed(id, Failure::Gone(gone));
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

    fn device_copy_failed(&mut self, id: uuid::Uuid, failure: Failure) -> Task<Message> {
        let Some(copy) = self.external_opens.device_copies.get_mut(&id) else {
            return Task::none();
        };
        copy.state = State::Failed {
            failure,
            discard: false,
        };
        self.report_device_copy_state(id);
        Task::none()
    }

    /// Asks whether to throw away the edits of the copy `id`, which couldn't
    /// be saved, or, `confirmed`, stops watching it and deletes it, so no
    /// later window on this device takes it over and asks again.
    fn discard_device_copy(&mut self, id: uuid::Uuid, confirmed: bool) -> Task<Message> {
        let Some(copy) = self.external_opens.device_copies.get_mut(&id) else {
            return Task::none();
        };
        let State::Failed { discard, .. } = &mut copy.state else {
            return Task::none();
        };
        if !confirmed {
            *discard = true;
            // Its turn to go to the device again passes meanwhile.
            let returning = &self.external_opens.copies_returning;
            copy.returned |= returning.current == Some(id) || returning.waiting.contains(&id);
            self.report_device_copy_state(id);
            // The question replaced the notice the keyboard was on.
            self.report_status_notice();
            return self.focus_device_copy_choice(id, "keep-edits");
        }
        if !*discard {
            return Task::none();
        }
        let copy = self
            .external_opens
            .device_copies
            .remove(&id)
            .expect("the copy was just found");
        let EditedCopy {
            copy: path,
            name,
            hold,
            ..
        } = copy;
        self.resolve_notice(NoticeKey::DeviceCopyWatch(id));
        // In the question's place until the answer replaces it, so the
        // notices stay open for that answer; the keyboard was on a choice
        // that went with the question. The device dialog, whose banner
        // asked, answers in its own place.
        let refocused = if self.device_ui.open {
            self.resolve_notice(NoticeKey::DeviceCopy(id));
            Task::none()
        } else {
            self.status = Some(TransientNotice::progress(
                Raised::Asked,
                NoticeKey::DeviceCopy(id),
                format!("Discarding your edits to {name}…"),
            ));
            self.report_status_notice();
            self.refocus_notices()
        };
        let folder = folder(&path).to_owned();
        let discarded = Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    // Held while it goes, so no other window takes it over.
                    let removed = copy_edits::discard(&path);
                    drop(hold);
                    removed.map_err(|error| error.to_string())
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()))
            },
            move |removed| {
                cosmic::Action::App(Message::DeviceCopy(Event::Discarded {
                    id,
                    name,
                    folder,
                    removed,
                }))
            },
        );
        Task::batch([refocused, discarded])
    }

    fn keep_device_version(&mut self, id: uuid::Uuid) -> Task<Message> {
        let Some(copy) = self.external_opens.device_copies.get_mut(&id) else {
            return Task::none();
        };
        let State::Conflict(device) = &copy.state else {
            return Task::none();
        };
        let set_aside = copy.local.content().map(Content::digest);
        let record = Record {
            base: device.clone(),
            submitted: Vec::new(),
            set_aside: set_aside.clone(),
            ..copy.record.clone()
        };
        copy.state = State::Replacing {
            device: device.clone(),
            set_aside,
        };
        // The copy as the person chose against it: a save since stays.
        let chosen_against = copy.local.content().cloned();
        let path = copy.copy.clone();
        let hold = Arc::clone(&copy.hold);
        let cancel = self.external_opens.copy_refreshes.token();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let _hold = hold;
                    keep_device(&path, record, chosen_against.as_ref(), &cancel)
                })
                .await
                .unwrap_or_else(|error| Replaced::Failed(error.to_string()))
            },
            move |replaced| cosmic::Action::App(Message::DeviceCopy(Event::Replaced(id, replaced))),
        )
    }

    fn device_version_kept(&mut self, id: uuid::Uuid, replaced: Replaced) -> Task<Message> {
        let Some(copy) = self.external_opens.device_copies.get_mut(&id) else {
            return Task::none();
        };
        let State::Replacing { device, set_aside } = copy.state.clone() else {
            return Task::none();
        };
        let name = copy.name.clone();
        let device_name = copy.record.device.clone();
        match replaced {
            Replaced::Done(device) => {
                copy.local = Change::Holds(device.content.clone());
                copy.local_discarded = false;
                copy.record.base = device;
                copy.record.submitted.clear();
                copy.record.set_aside = set_aside;
                copy.state = State::Idle;
                // An editor holding the edit in memory saves it again unless
                // it reloads; the system's opener doesn't say which app that
                // is. Such a save asks again. A warning stays until read.
                let warning = TransientNotice::warning(
                    Raised::Asked,
                    format!(
                        "Kept {device_name}'s version of {name} and discarded your edits. If this \
                     computer's app still shows them, reload it there; saving them again asks \
                     you again before they go to {device_name}."
                    ),
                );
                // Said in the dialog too, if the choice was made there, and
                // kept in the window's notices for once it closes.
                let in_dialog = copy.in_dialog && self.device_ui.open;
                self.report_device_copy(id, warning.clone(), false);
                if in_dialog {
                    self.status = Some(warning.with_key(NoticeKey::DeviceCopy(id)));
                }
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
                    TransientNotice::warning(Raised::Asked, format!(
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
        let Some(copy) = self.external_opens.device_copies.get(&id) else {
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
        let Some(copy) = self.external_opens.device_copies.get(&id) else {
            return Vec::new();
        };
        let device = &copy.record.device;
        match &copy.state {
            State::Conflict(_) => {
                let mut choices = Vec::with_capacity(3);
                if copy.versions().is_some() {
                    choices.push((
                        "Compare versions".to_owned(),
                        format!(
                            "Compare {device}'s version of {} with this computer's",
                            copy.name
                        ),
                        Message::DeviceCopy(Event::Compare(id)),
                        "compare",
                    ));
                }
                choices.extend(self.device_copy_conflict_choices(id));
                choices
            }
            State::Failed { discard: true, .. } => vec![
                (
                    "Discard edits".to_owned(),
                    format!("Delete this computer's copy of {} and its edits", copy.name),
                    Message::DeviceCopy(Event::Discard {
                        id,
                        confirmed: true,
                    }),
                    "discard-confirm",
                ),
                (
                    "Keep edits".to_owned(),
                    format!("Keep this computer's copy of {}", copy.name),
                    Message::DeviceCopy(Event::KeepEdits(id)),
                    "keep-edits",
                ),
            ],
            State::Failed { discard: false, .. } => vec![
                (
                    "Try again".to_owned(),
                    format!("Save {} to {device} again", copy.name),
                    Message::DeviceCopy(Event::Retry(id)),
                    "retry",
                ),
                (
                    "Show in file manager".to_owned(),
                    format!(
                        "Show this computer's copy of {} in the file manager",
                        copy.name
                    ),
                    Message::DeviceCopy(Event::Reveal(id)),
                    "reveal",
                ),
                (
                    "Discard edits…".to_owned(),
                    format!(
                        "Throw away your edits to this computer's copy of {}",
                        copy.name
                    ),
                    Message::DeviceCopy(Event::Discard {
                        id,
                        confirmed: false,
                    }),
                    "discard",
                ),
            ],
            _ => Vec::new(),
        }
    }

    /// The two ways out of the copy `id`'s conflict, as
    /// [`Self::device_copy_choices`] lists them.
    fn device_copy_conflict_choices(
        &self,
        id: uuid::Uuid,
    ) -> [(String, String, Message, &'static str); 2] {
        let (name, device) = self
            .external_opens
            .device_copies
            .get(&id)
            .map_or(("", ""), |copy| (&copy.name, &copy.record.device));
        [
            (
                format!("Keep {device}'s version"),
                format!(
                    "Discard your edits to {name} and put {device}'s version in this computer's \
                     copy"
                ),
                Message::DeviceCopy(Event::KeepDevice(id)),
                "keep-device",
            ),
            (
                "Save this computer's version".to_owned(),
                format!("Replace {name} on {device} with this computer's copy"),
                Message::DeviceCopy(Event::KeepLocal(id)),
                "keep-local",
            ),
        ]
    }

    /// The person chose about the copy `id` in the device dialog, whose
    /// banner the choice was in: the window's notices are out of reach
    /// behind it. What the choice comes to is reported there too.
    fn chose_in_device_dialog(&mut self, id: uuid::Uuid) {
        if self.device_ui.open
            && let Some(copy) = self.external_opens.device_copies.get_mut(&id)
        {
            copy.in_dialog = true;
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
                    content: text.into(),
                    revision,
                },
                submitted: Vec::new(),
                set_aside: None,
                unedited: None,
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
        let recovered = app.external_opens.device_copies.values().next().unwrap();
        assert_eq!(recovered.copy, test.copy);
        assert_eq!(recovered.record.base.content, "original".into());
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
            Change::Holds(text.into()),
        ))));
    }

    fn not_text(content: &[u8]) -> Change {
        let content = Content::of(content.to_vec());
        assert!(matches!(content, Content::File(_)));
        Change::Holds(content)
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
        app.external_opens.device_copies[&id].state.clone()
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
            AccessKind, AccessMode, CreateKind, DataChange, EventKind, Flag, ModifyKind, RenameMode,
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
        let closed = EventKind::Access(AccessKind::Close(AccessMode::Write));
        assert_eq!(look(event(closed, &[copy])), Signal::Look, "closed");
        let read = EventKind::Access(AccessKind::Close(AccessMode::Read));
        assert_eq!(look(event(read, &[copy])), Signal::None);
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
            Some(Change::Holds("saved before the watch".into()))
        );

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&copy)
            .unwrap();
        file.write_all(b"in place, ").unwrap();
        // Longer than a closed copy takes to settle.
        #[cfg(target_os = "linux")]
        tokio::time::sleep(quiet * 3).await;
        file.write_all(b"in two steps").unwrap();
        drop(file);
        assert_eq!(
            next(&mut settled).await,
            Some(Change::Holds("in place, in two steps".into()))
        );

        let swap = directory.path().join(".notes.md.swp");
        std::fs::write(&swap, "swap").unwrap();
        let staged = directory.path().join(".notes.md.tmp");
        std::fs::write(&staged, "renamed into place").unwrap();
        std::fs::rename(&staged, &copy).unwrap();
        assert_eq!(
            next(&mut settled).await,
            Some(Change::Holds("renamed into place".into()))
        );

        std::fs::write(&swap, "swap again").unwrap();
        assert!(
            tokio::time::timeout(quiet * 3, settled.next())
                .await
                .is_err(),
            "a swap file isn't the copy"
        );

        std::fs::write(&copy, b"\0binary").unwrap();
        assert_eq!(next(&mut settled).await, Some(not_text(b"\0binary")));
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
            Some(Change::Holds("saved while unwatched".into())),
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
        let copy = &app.external_opens.device_copies[&id];
        assert_eq!(copy.state, State::Sending);
        assert!(
            copy.record
                .submitted
                .contains(&copy_edits::digest("edited"))
        );
        changed(&mut app, id, "edited again");
        assert!(
            app.external_opens.device_copies[&id].dirty,
            "one save at a time"
        );

        let saved = Base {
            content: "edited".into(),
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
            Some("Saved /remote/project/first to the device")
        );
        assert!(in_window(&app, id).is_none(), "the dialog says it");
        let copy = &app.external_opens.device_copies[&id];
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
                    content: "edited again".into(),
                    revision: other_revision(),
                },
                durability: None,
            },
        );
        let notice = in_window(&app, id).expect("the window says it once the dialog closed");
        assert_eq!(notice.message, "Saved /remote/project/first to the device");
        assert_eq!(notice.severity, NoticeSeverity::Success);
    }

    #[test]
    fn save_notices_identify_same_named_files_by_their_device_paths() {
        let work = writable("/remote/work", "notes.md", "original");
        let personal = writable("/remote/personal", "notes.md", "original");
        let mut app = app();
        app.device_ui.open = true;
        let work_id = app.watch_device_copy(work.copy.clone(), work.writable.clone(), true);
        let personal_id =
            app.watch_device_copy(personal.copy.clone(), personal.writable.clone(), false);
        for (id, durability) in [(work_id, None), (personal_id, Some("sync failed".into()))] {
            changed(&mut app, id, "edited");
            sent(
                &mut app,
                id,
                "edited",
                Sent::Saved {
                    base: Base {
                        content: "edited".into(),
                        revision: other_revision(),
                    },
                    durability,
                },
            );
        }
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some("Saved /remote/work/notes.md to the device")
        );
        let notice = in_window(&app, personal_id).unwrap();
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert_eq!(
            notice.message,
            "Saved /remote/personal/notes.md to the device, but it might not survive a power cut there, because its disk didn't confirm it."
        );
        assert_eq!(notice.details.as_deref(), Some("sync failed"));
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
            content: "theirs".into(),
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
            [
                "Compare versions",
                "Keep the device's version",
                "Save this computer's version"
            ]
        );
        assert!(
            notice.message.contains(
                "Keeping the device's version discards your edits; saving this computer's \
                 version replaces the device's."
            ),
            "says what each choice costs: {}",
            notice.message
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
        assert_eq!(
            app.device_copy_choices(id)[0].0,
            "Keep the device's version",
            "only text compares"
        );

        // Keeping this computer's version sends what the copy holds now,
        // over the device's version the person saw and no other.
        std::fs::write(&test.copy, "mine, as saved").unwrap();
        round(&mut app, Message::DeviceCopy(Event::KeepLocal(id))).await;
        let copy = &app.external_opens.device_copies[&id];
        assert_eq!(copy.state, State::Sending);
        assert_eq!(copy.record.base, theirs);
        assert!(
            copy.record
                .submitted
                .contains(&copy_edits::digest("mine, as saved"))
        );
        assert!(in_window(&app, id).is_none(), "the choice is made");
    }

    /// A copy that no longer holds text goes to the device like any other,
    /// but doesn't compare; a device that saves only text says to update it.
    #[tokio::test]
    async fn a_copy_that_is_not_text_goes_too_and_an_older_device_says_so() {
        let test = writable("/remote/project", "first", "original");
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        changed(&mut app, id, "mine");
        // Binary content saved while the save is under way is read again
        // once it ends rather than forgotten.
        drop(app.update(Message::DeviceCopy(Event::Changed(id, not_text(b"\0")))));
        assert!(app.external_opens.device_copies[&id].dirty);
        let theirs = Base {
            content: "theirs".into(),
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
        assert!(
            app.device_copy_choices(id)[0].0.starts_with("Keep"),
            "only text compares"
        );
        round(&mut app, Message::DeviceCopy(Event::KeepLocal(id))).await;
        assert_eq!(state(&app, id), State::Sending);
        let binary = Content::of(b"\0binary".to_vec());
        let copy = &app.external_opens.device_copies[&id];
        assert!(copy.record.submitted.contains(&binary.digest()));

        drop(app.update(Message::DeviceCopy(Event::Sent {
            id,
            content: binary,
            sent: Sent::Outdated,
        })));
        let notice = in_window(&app, id).unwrap();
        assert!(
            notice.message.contains("only UTF-8 text up to 512 KiB")
                && notice.message.contains("Update it from the device banner"),
            "{}",
            notice.message
        );
        assert_eq!(app.device_copy_choices(id)[0].0, "Try again");
    }

    /// A large save says how far it has come, and one the app has saved over
    /// since goes again instead of reporting a failure.
    #[tokio::test]
    async fn a_large_save_says_how_far_it_is_and_gives_way_to_a_newer_one() {
        let test = writable("/remote/project", "first", "original");
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        std::fs::write(&test.copy, b"\0one").unwrap();
        drop(app.update(Message::DeviceCopy(Event::Changed(id, not_text(b"\0one")))));
        let total = 10 * crate::device_service::file_upload::PART_BYTES as u64;
        let sending = |received| {
            Message::DeviceCopy(Event::Sending {
                id,
                received,
                total,
            })
        };
        drop(app.update(sending(total * 3 / 10)));
        assert_eq!(
            in_window(&app, id).unwrap().message,
            "Saving first to the device… 30%"
        );

        std::fs::write(&test.copy, b"\0two").unwrap();
        drop(app.update(Message::DeviceCopy(Event::Changed(id, not_text(b"\0two")))));
        round(
            &mut app,
            Message::DeviceCopy(Event::Sent {
                id,
                content: Content::of(b"\0one".to_vec()),
                sent: Sent::Failed("this computer's copy changed while it was sent".into()),
            }),
        )
        .await;
        assert_eq!(state(&app, id), State::Sending);
        assert!(in_window(&app, id).is_none(), "nothing failed");
        let two = Content::of(b"\0two".to_vec()).digest();
        let copy = &app.external_opens.device_copies[&id];
        assert!(copy.record.submitted.contains(&two));

        // Once it ended, a late report says nothing.
        sent(&mut app, id, "x", Sent::Failed("refused".into()));
        drop(app.update(sending(total * 9 / 10)));
        assert!(matches!(state(&app, id), State::Failed { .. }));
        assert!(!in_window(&app, id).unwrap().message.contains("90%"));
    }

    /// An app that saves again faster than each save fails can't keep the
    /// failure from the person, nor have it go round forever.
    #[tokio::test]
    async fn a_save_the_app_keeps_overtaking_is_said_to_fail() {
        let test = writable("/remote/project", "first", "original");
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        changed(&mut app, id, "draft 0");
        for draft in 1..=MAX_RESENDS + 1 {
            assert_eq!(state(&app, id), State::Sending, "draft {draft}");
            let text = format!("draft {draft}");
            std::fs::write(&test.copy, &text).unwrap();
            changed(&mut app, id, &text);
            round(
                &mut app,
                Message::DeviceCopy(Event::Sent {
                    id,
                    content: "earlier".into(),
                    sent: Sent::Failed("Lost the connection to the device".into()),
                }),
            )
            .await;
        }
        assert!(matches!(state(&app, id), State::Failed { .. }));
        assert!(
            in_window(&app, id)
                .unwrap()
                .message
                .contains("Couldn't save")
        );

        // Its next save goes again, and is told of too.
        changed(&mut app, id, "later");
        assert_eq!(state(&app, id), State::Sending);
        sent(&mut app, id, "later", Sent::Failed("still".into()));
        assert!(matches!(state(&app, id), State::Failed { .. }));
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
            content: "theirs".into(),
            revision: other_revision(),
        };
        sent(&mut app, id, "mine", Sent::Conflict(theirs.clone()));

        // Saved again after the choice was offered: kept, and asked again.
        std::fs::write(&test.copy, "mine, since").unwrap();
        round(&mut app, Message::DeviceCopy(Event::KeepDevice(id))).await;
        assert_eq!(std::fs::read_to_string(&test.copy).unwrap(), "mine, since");
        assert_eq!(state(&app, id), State::Conflict(theirs.clone()));
        assert_eq!(
            app.external_opens.device_copies[&id].local,
            Change::Holds("mine, since".into())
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
        let copy = &app.external_opens.device_copies[&id];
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
            notice.message.starts_with(
                "Kept the device's version of first and discarded your edits. If this \
                 computer's app still shows them, reload it there; saving them again asks you \
                 again"
            ),
            "{}",
            notice.message
        );
    }

    /// An app that still holds the edits the person discarded for the
    /// device's version, saving them again, asks again rather than sending
    /// them over the version kept, in this window or a later one, until the
    /// person chooses this computer's version or saves something else.
    #[tokio::test]
    async fn discarded_edits_saved_again_ask_again_rather_than_go() {
        let test = writable("/remote/project", "first", "original");
        let folder = test.copy.parent().unwrap().to_owned();
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        std::fs::write(&test.copy, "mine").unwrap();
        changed(&mut app, id, "mine");
        let theirs = Base {
            content: "theirs".into(),
            revision: other_revision(),
        };
        sent(&mut app, id, "mine", Sent::Conflict(theirs.clone()));
        round(&mut app, Message::DeviceCopy(Event::KeepDevice(id))).await;
        assert_eq!(state(&app, id), State::Idle);
        let record: Record = serde_json::from_slice(
            &std::fs::read(folder.join(".cagents-device-file.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            record.set_aside.as_deref(),
            Some(copy_edits::digest("mine").as_str()),
            "a later window taking the copy over knows them too"
        );

        // The app saves what it still shows.
        changed(&mut app, id, "mine");
        assert_eq!(state(&app, id), State::Conflict(theirs.clone()), "not sent");
        let notice = in_window(&app, id).unwrap();
        assert!(
            notice.message.starts_with(
                "This computer's app saved first again after you discarded your edits for the \
                 device's version, so it wasn't sent to the device."
            ),
            "{}",
            notice.message
        );
        // Reloaded to the version kept: nothing is left to choose, and the
        // discarded edits still ask.
        changed(&mut app, id, "theirs");
        assert_eq!(state(&app, id), State::Idle);
        assert!(in_window(&app, id).is_none());
        changed(&mut app, id, "mine");
        assert_eq!(state(&app, id), State::Conflict(theirs.clone()));

        // Chosen after all, they go.
        std::fs::write(&test.copy, "mine").unwrap();
        round(&mut app, Message::DeviceCopy(Event::KeepLocal(id))).await;
        let copy = &app.external_opens.device_copies[&id];
        assert_eq!(copy.state, State::Sending);
        assert_eq!(copy.record.set_aside, None);

        // Anything else saved goes, and lets them go after it; but once
        // asked, what the app saves next still waits for the answer: it
        // likely still holds them.
        for asked in [false, true] {
            let test = writable("/remote/project", "second", "original");
            let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
            changed(&mut app, id, "mine");
            sent(&mut app, id, "mine", Sent::Conflict(theirs.clone()));
            std::fs::write(&test.copy, "mine").unwrap();
            round(&mut app, Message::DeviceCopy(Event::KeepDevice(id))).await;
            if asked {
                changed(&mut app, id, "mine");
                assert!(matches!(state(&app, id), State::Conflict(_)));
            }
            changed(&mut app, id, "mine, and more");
            let copy = &app.external_opens.device_copies[&id];
            if asked {
                assert!(matches!(copy.state, State::Conflict(_)), "still asked");
                assert!(
                    in_window(&app, id)
                        .unwrap()
                        .message
                        .starts_with("This computer's app saved second again"),
                    "and says why"
                );
            } else {
                assert_eq!(copy.state, State::Sending);
                assert_eq!(copy.record.set_aside, None);
            }
        }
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
        assert_eq!(
            app.external_opens.device_copies[&id].record.base.content,
            "original".into()
        );
        let choices: Vec<_> = app
            .device_copy_choices(id)
            .into_iter()
            .map(|(label, ..)| label)
            .collect();
        assert_eq!(
            choices,
            ["Try again", "Show in file manager", "Discard edits…"]
        );

        // A copy still changing when read after a save waits for its
        // watch rather than fail.
        app.resolve_notice(NoticeKey::DeviceCopy(id));
        drop(app.update(Message::DeviceCopy(Event::Read {
            id,
            change: None,
            asked: false,
        })));
        assert!(in_window(&app, id).is_none());
        drop(app.update(Message::DeviceCopy(Event::Read {
            id,
            change: None,
            asked: true,
        })));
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
        assert!(matches!(state(&app, id), State::Failed { .. }));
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

    /// Undoing an edit whose save went unanswered sends the original, since
    /// the device may hold the edit; the failure isn't taken back before that
    /// is settled. An edit the device refused has nothing to take back.
    #[test]
    fn undoing_an_edit_whose_save_went_unanswered_takes_it_back_from_the_device() {
        let test = writable("/remote/project", "first", "original");
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        let unanswered = || Sent::Unconfirmed("Lost the connection to the device".into());
        let submitted = |app: &Cagents| {
            app.external_opens.device_copies[&id]
                .record
                .submitted
                .clone()
        };

        changed(&mut app, id, "mine");
        sent(&mut app, id, "mine", Sent::Failed("refused".into()));
        assert!(submitted(&app).is_empty());
        changed(&mut app, id, "original");
        assert_eq!(state(&app, id), State::Idle);
        assert!(in_window(&app, id).is_none());

        changed(&mut app, id, "mine");
        sent(&mut app, id, "mine", unanswered());
        assert!(
            in_window(&app, id)
                .unwrap()
                .message
                .ends_with("Your edits are kept in this computer's copy.")
        );
        // Refused when tried again, it may still be there from before.
        drop(app.update(Message::DeviceCopy(Event::Retry(id))));
        changed(&mut app, id, "mine");
        assert_eq!(state(&app, id), State::Sending);
        sent(&mut app, id, "mine", Sent::Failed("away".into()));
        assert_eq!(submitted(&app), [copy_edits::digest("mine")]);

        changed(&mut app, id, "original");
        assert_eq!(state(&app, id), State::Sending);
        sent(&mut app, id, "original", Sent::Failed("away".into()));
        assert_eq!(
            in_window(&app, id).unwrap().message,
            "Couldn't save first to the device. The edit you undid may still be on the device."
        );
        assert_eq!(submitted(&app), [copy_edits::digest("mine")]);

        // Saved once the device answers again.
        changed(&mut app, id, "original");
        assert_eq!(state(&app, id), State::Sending);
        let base = Base {
            content: "original".into(),
            revision: other_revision(),
        };
        sent(
            &mut app,
            id,
            "original",
            Sent::Saved {
                base,
                durability: None,
            },
        );
        assert_eq!(state(&app, id), State::Idle);
        assert!(submitted(&app).is_empty());
        changed(&mut app, id, "original");
        assert_eq!(state(&app, id), State::Idle, "sent once");
    }

    /// A save that brought back no answer, as when the connection is lost.
    fn lost() -> Sent {
        Sent::Failed(Reason {
            text: "Lost the connection to the device".into(),
            lost: true,
        })
    }

    /// Reads what `task` was started to read, without the saves that follow.
    async fn read(app: &mut Cagents, task: Task<Message>) {
        for event in answers(task).await {
            drop(app.update(Message::DeviceCopy(event)));
        }
    }

    fn saved(content: &str) -> Sent {
        Sent::Saved {
            base: Base {
                content: content.into(),
                revision: other_revision(),
            },
            durability: None,
        }
    }

    /// Every save the device didn't answer goes to it again once it does,
    /// one after another and once each time it comes back. One it refused,
    /// and one the person is asked about discarding, wait for the person.
    #[tokio::test]
    async fn a_device_that_answers_again_gets_the_saves_it_did_not_answer() {
        use crate::daemon_health::State as Health;
        let copies = [(); 4].map(|()| writable("/remote/project", "first", "original"));
        let mut app = app();
        let ids = copies.each_ref().map(|test| {
            std::fs::write(&test.copy, "mine").unwrap();
            let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
            changed(&mut app, id, "mine");
            id
        });
        let [one, other, refused, discarding] = ids;
        for id in [one, other, discarding] {
            sent(&mut app, id, "mine", lost());
        }
        sent(&mut app, refused, "mine", Sent::Failed("refused".into()));
        drop(app.update(Message::DeviceCopy(Event::Discard {
            id: discarding,
            confirmed: false,
        })));
        let waits = [state(&app, refused), state(&app, discarding)];

        let task = app.send_unanswered_device_copies();
        read(&mut app, task).await;
        let sending = |app: &Cagents| {
            ids.into_iter()
                .filter(|id| state(app, *id) == State::Sending)
                .collect::<Vec<_>>()
        };
        let [first] = sending(&app)[..] else {
            panic!("one goes at a time");
        };
        assert!(first == one || first == other);
        round(
            &mut app,
            Message::DeviceCopy(Event::Sent {
                id: first,
                content: "mine".into(),
                sent: saved("mine"),
            }),
        )
        .await;
        let second = if first == one { other } else { one };
        assert_eq!(sending(&app), [second], "the next follows");
        assert_eq!(state(&app, first), State::Idle);

        // Gone again before it answered: it waits for the next return.
        round(
            &mut app,
            Message::DeviceCopy(Event::Sent {
                id: second,
                content: "mine".into(),
                sent: lost(),
            }),
        )
        .await;
        assert!(sending(&app).is_empty(), "once for each return");
        assert!(in_window(&app, second).is_some(), "said again");
        drop(app.update(Message::DaemonHealth(Health::Unreachable {
            since: std::time::SystemTime::now(),
        })));
        assert_eq!(app.external_opens.copies_returning.current, None);
        drop(app.update(Message::DaemonHealth(Health::Responsive)));
        assert_eq!(app.external_opens.copies_returning.current, Some(second));
        assert_eq!(
            [state(&app, refused), state(&app, discarding)],
            waits,
            "these wait for the person"
        );
    }

    /// The device can be back before a save sent to its old connection is
    /// given up: that one goes again too, here the original of an edit undone
    /// after its own save went unanswered.
    #[tokio::test]
    async fn a_save_given_up_after_the_device_came_back_goes_again() {
        let test = writable("/remote/project", "first", "original");
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        let given_up = || {
            Sent::Unconfirmed(Reason {
                text: "Lost the connection to the device".into(),
                lost: true,
            })
        };
        let unconfirmed = || Event::Sent {
            id,
            content: "original".into(),
            sent: given_up(),
        };
        changed(&mut app, id, "mine");
        sent(&mut app, id, "mine", given_up());
        changed(&mut app, id, "original");
        assert_eq!(state(&app, id), State::Sending);
        drop(app.send_unanswered_device_copies());
        round(&mut app, Message::DeviceCopy(unconfirmed())).await;
        assert_eq!(state(&app, id), State::Sending);
        // The copy holds the original, so what goes takes the edit back.
        let copy = &app.external_opens.device_copies[&id];
        assert!(copy.undone());
        assert!(copy.record.submitted.contains(&copy_edits::digest("mine")));

        round(&mut app, Message::DeviceCopy(unconfirmed())).await;
        assert!(
            app.external_opens.device_copies[&id].unanswered(),
            "once for each return"
        );

        // A device that comes back around each attempt but never answers it
        // is left alone in the end, until the person tries again.
        let mut sends = 1;
        loop {
            let task = app.send_unanswered_device_copies();
            read(&mut app, task).await;
            if state(&app, id) != State::Sending {
                break;
            }
            sends += 1;
            assert!(sends <= MAX_RETURNS, "it must end");
            drop(app.update(Message::DeviceCopy(unconfirmed())));
        }
        assert_eq!(sends, MAX_RETURNS);
        round(&mut app, Message::DeviceCopy(Event::Retry(id))).await;
        assert_eq!(state(&app, id), State::Sending);
    }

    /// The person asked to discard the edits between the device's return and
    /// the copy being read, so nothing goes until they answer.
    #[tokio::test]
    async fn a_returned_save_the_person_may_discard_is_not_sent() {
        let test = writable("/remote/project", "first", "original");
        std::fs::write(&test.copy, "mine").unwrap();
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        changed(&mut app, id, "mine");
        sent(&mut app, id, "mine", lost());
        let task = app.send_unanswered_device_copies();
        drop(app.update(Message::DeviceCopy(Event::Discard {
            id,
            confirmed: false,
        })));
        read(&mut app, task).await;
        assert!(matches!(
            state(&app, id),
            State::Failed { discard: true, .. }
        ));
        assert_eq!(app.external_opens.copies_returning.current, None);

        // Kept, they go to the device that came back.
        round(&mut app, Message::DeviceCopy(Event::KeepEdits(id))).await;
        assert_eq!(state(&app, id), State::Sending);

        // So they do when it comes back while the question stands, but not
        // unless it came back.
        for returns in [false, true] {
            sent(&mut app, id, "mine", lost());
            drop(app.update(Message::DeviceCopy(Event::Discard {
                id,
                confirmed: false,
            })));
            if returns {
                let task = app.send_unanswered_device_copies();
                assert!(answers(task).await.is_empty(), "nothing is even read");
            }
            round(&mut app, Message::DeviceCopy(Event::KeepEdits(id))).await;
            assert_eq!(state(&app, id) == State::Sending, returns);
            if !returns {
                changed(&mut app, id, "mine");
                assert_eq!(state(&app, id), State::Sending);
            }
        }
    }

    /// An app can empty a file before it writes it: what the copy holds
    /// before its watch says it settled never goes to the device.
    #[tokio::test]
    async fn a_returned_save_whose_copy_is_being_written_waits_for_its_watch() {
        let test = writable("/remote/project", "first", "original");
        std::fs::write(&test.copy, "mine").unwrap();
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        changed(&mut app, id, "mine");
        sent(&mut app, id, "mine", lost());

        std::fs::write(&test.copy, "").unwrap();
        let task = app.send_unanswered_device_copies();
        read(&mut app, task).await;
        let copy = &app.external_opens.device_copies[&id];
        assert!(copy.unanswered(), "nothing was sent");
        assert_eq!(copy.returns, 0, "only a save that went counts");
        assert_eq!(copy.local, Change::Holds("mine".into()));
        assert_eq!(app.external_opens.copies_returning.current, None);

        std::fs::write(&test.copy, "mine, since").unwrap();
        changed(&mut app, id, "mine, since");
        assert_eq!(state(&app, id), State::Sending, "its watch sends it");
    }

    /// A copy that can't be read here doesn't keep the others from the
    /// device, whichever comes first.
    #[tokio::test]
    async fn a_returned_copy_that_is_missing_does_not_hold_up_the_others() {
        for missing_first in [true, false] {
            let copies = [(); 2].map(|()| writable("/remote/project", "first", "original"));
            let mut app = app();
            let [missing, kept] = copies.each_ref().map(|test| {
                std::fs::write(&test.copy, "mine").unwrap();
                let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
                changed(&mut app, id, "mine");
                sent(&mut app, id, "mine", lost());
                id
            });
            std::fs::remove_file(&copies[0].copy).unwrap();
            let order = if missing_first {
                [missing, kept]
            } else {
                [kept, missing]
            };
            app.external_opens.copies_returning.waiting = order.into();

            // One read for each copy at most before `kept` goes.
            let mut task = app.send_next_returned_copy();
            for _ in order {
                if state(&app, kept) == State::Sending {
                    break;
                }
                let read = answers(std::mem::replace(&mut task, Task::none())).await;
                for event in read {
                    task = app.update(Message::DeviceCopy(event));
                }
            }
            assert_eq!(state(&app, kept), State::Sending, "{missing_first}");
            round(
                &mut app,
                Message::DeviceCopy(Event::Sent {
                    id: kept,
                    content: "mine".into(),
                    sent: saved("mine"),
                }),
            )
            .await;
            assert_eq!(state(&app, kept), State::Idle);
            assert!(app.external_opens.device_copies[&missing].unanswered());
            assert_eq!(app.external_opens.copies_returning.current, None);
        }
    }

    /// The original, sent to take back an edit, asks nothing when the device
    /// turns out to hold something else, or nothing at all.
    #[test]
    fn an_undone_edit_the_device_does_not_have_leaves_nothing_to_choose() {
        let theirs = Base {
            content: "theirs".into(),
            revision: other_revision(),
        };
        for answer in [Sent::Conflict(theirs), Sent::Gone(Gone::File)] {
            let test = writable("/remote/project", "first", "original");
            let mut app = app();
            let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
            changed(&mut app, id, "mine");
            sent(&mut app, id, "mine", Sent::Unconfirmed("lost".into()));
            changed(&mut app, id, "original");
            assert_eq!(state(&app, id), State::Sending);
            sent(&mut app, id, "original", answer);
            assert_eq!(state(&app, id), State::Idle);
            assert!(in_window(&app, id).is_none());
            let copy = &app.external_opens.device_copies[&id];
            assert!(copy.record.submitted.is_empty());
        }
    }

    /// A save whose device file was deleted or renamed says so, rather than
    /// failing for no reason the person can act on.
    #[test]
    fn a_save_to_a_gone_device_file_says_so() {
        let test = writable("/remote/project", "notes.md", "original");
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        changed(&mut app, id, "mine");
        sent(&mut app, id, "mine", Sent::Gone(Gone::File));
        let notice = in_window(&app, id).unwrap();
        assert_eq!(notice.severity, NoticeSeverity::Error);
        assert_eq!(
            notice.message,
            "Couldn't save notes.md to the device: it was deleted or renamed there. Your edits \
             are kept in this computer's copy."
        );
        changed(&mut app, id, "mine, more");
        sent(
            &mut app,
            id,
            "mine, more",
            Sent::Gone(Gone::Folder("/remote/project/docs".into())),
        );
        assert_eq!(
            in_window(&app, id).unwrap().message,
            "Couldn't save notes.md to the device: the folder /remote/project/docs that held \
             it was deleted or renamed there. Your edits are kept in this computer's copy."
        );
        assert_eq!(app.device_copy_choices(id).len(), 3);
    }

    /// Discarding a copy's unsaved edits asks first, and once confirmed,
    /// deletes the copy, so neither this window nor a later one on the
    /// device asks about it again. Keeping them goes back to the failure.
    #[tokio::test]
    async fn discarding_a_failed_copy_asks_then_deletes_it_for_good() {
        let test = writable("/remote/project", "notes.md", "original");
        let folder = test.copy.parent().unwrap().to_owned();
        let cache = folder.parent().unwrap().to_owned();
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        std::fs::write(&test.copy, "mine").unwrap();
        changed(&mut app, id, "mine");
        sent(&mut app, id, "mine", Sent::Failed("refused".into()));
        let labels = |app: &Cagents| -> Vec<String> {
            app.device_copy_choices(id)
                .into_iter()
                .map(|(label, ..)| label)
                .collect()
        };

        // Not without asking.
        let confirm = Message::DeviceCopy(Event::Discard {
            id,
            confirmed: true,
        });
        round(&mut app, confirm.clone()).await;
        assert!(test.copy.exists());
        let ask = Message::DeviceCopy(Event::Discard {
            id,
            confirmed: false,
        });
        // The question replaces the notice whose button the keyboard was
        // on; the keyboard goes to keeping the edits.
        drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleNotices)));
        let focused = |app: &Cagents| app.focused_popup_control().unwrap_or_default();
        round(&mut app, ask.clone()).await;
        assert!(focused(&app).contains(".keep-edits."), "{}", focused(&app));
        let notice = in_window(&app, id).unwrap();
        assert!(
            notice
                .message
                .starts_with("Discard your edits to notes.md?"),
            "{}",
            notice.message
        );
        assert_eq!(labels(&app), ["Discard edits", "Keep edits"]);
        // Retrying waits for the answer.
        round(&mut app, Message::DeviceCopy(Event::Retry(id))).await;
        assert!(matches!(
            state(&app, id),
            State::Failed { discard: true, .. }
        ));

        round(&mut app, Message::DeviceCopy(Event::KeepEdits(id))).await;
        assert_eq!(labels(&app)[0], "Try again");
        assert!(focused(&app).contains(".discard."), "{}", focused(&app));
        assert!(
            in_window(&app, id)
                .unwrap()
                .message
                .starts_with("Couldn't save notes.md")
        );

        // A save while asked ends the question, rather than leaving it
        // without choices while that save goes.
        round(&mut app, ask.clone()).await;
        std::fs::write(&test.copy, "mine, more").unwrap();
        changed(&mut app, id, "mine, more");
        assert!(matches!(state(&app, id), State::Sending));
        assert!(in_window(&app, id).is_none());
        // It was the only notice, so the popup closed with it.
        assert!(app.focused_popup_control().is_none());
        sent(&mut app, id, "mine, more", Sent::Failed("refused".into()));
        drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleNotices)));

        // Rescued beside the copy, through the file manager.
        let rescued = folder.join("notes (copy).md");
        std::fs::write(&rescued, "rescued").unwrap();
        round(&mut app, ask).await;
        round(&mut app, confirm).await;
        assert!(!app.external_opens.device_copies.contains_key(&id));
        // The notices stay open for the answer, with the keyboard in them,
        // though the question was the only one.
        assert!(app.focused_popup_control().is_some());
        assert!(!test.copy.exists(), "the copy is gone");
        assert_eq!(
            std::fs::read_to_string(&rescued).unwrap(),
            "rescued",
            "what else was saved there stays"
        );
        let notice = in_window(&app, id).unwrap();
        assert_eq!(notice.severity, NoticeSeverity::Success);
        assert_eq!(
            notice.message,
            "Discarded your edits to notes.md. If this computer's app still shows them, close \
             it there without saving. Other files in its folder were kept."
        );
        assert!(
            copy_edits::Recovery::new("the device")
                .scan(&cache)
                .is_empty()
        );
    }

    /// A copy whose watch fails says so once, and stops saying it once the
    /// watch is back.
    #[test]
    fn a_lost_watch_is_reported_once_and_withdrawn_when_back() {
        let test = writable("/remote/project", "first", "original");
        let mut app = app();
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), false);
        let key = NoticeKey::DeviceCopyWatch(id);
        let unwatched = |app: &mut Cagents| {
            drop(app.update(Message::DeviceCopy(Event::Changed(
                id,
                Change::Unwatched("no watches left".into()),
            ))));
        };
        unwatched(&mut app);
        assert!(app.notice_stands(key.clone()));
        app.resolve_notice(key.clone());
        unwatched(&mut app);
        assert!(!app.notice_stands(key.clone()), "said once");
        // The watch's first read once it's back.
        changed(&mut app, id, "original");
        unwatched(&mut app);
        assert!(app.notice_stands(key.clone()), "a new failure says so");
        changed(&mut app, id, "original");
        assert!(!app.notice_stands(key), "withdrawn once it's back");
    }

    #[test]
    fn a_watch_failure_and_an_in_flight_save_keep_their_own_notices() {
        let test = writable("/remote/project", "notes.md", "original");
        let mut app = app();
        app.device_ui.open = true;
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), true);
        changed(&mut app, id, "edited");
        drop(app.update(Message::DeviceCopy(Event::Changed(
            id,
            Change::Unwatched("cannot watch the copy directory".into()),
        ))));

        sent(
            &mut app,
            id,
            "edited",
            Sent::Saved {
                base: Base {
                    content: "edited".into(),
                    revision: other_revision(),
                },
                durability: None,
            },
        );
        let key = NoticeKey::DeviceCopyWatch(id);
        assert!(app.notice_stands(key.clone()));
        assert_eq!(app.device_copy_banners().len(), 1);
        let saved = Some("Saved /remote/project/notes.md to the device");
        assert_eq!(app.device_ui.notice.as_deref(), saved);

        app.device_ui.open = false;
        assert!(app.notice_stands(key.clone()), "the window still shows it");
        app.device_ui.open = true;
        drop(app.update(Message::DeviceCopy(Event::Read {
            id,
            change: Some(Change::Holds("edited".into())),
            asked: false,
        })));
        assert!(app.notice_stands(key.clone()), "the watch is still down");
        changed(&mut app, id, "edited");
        assert!(!app.notice_stands(key));
        assert!(app.device_copy_banners().is_empty());
        assert_eq!(app.device_ui.notice.as_deref(), saved);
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
                content: "original".into(),
                revision: other_revision(),
            };
            sent(&mut app, id, "mine", Sent::Resend(touched.clone()));
            assert_eq!(state(&app, id), State::Sending);
            assert_eq!(app.external_opens.device_copies[&id].record.base, touched);
        }
        sent(
            &mut app,
            id,
            "mine",
            Sent::Resend(Base {
                content: "original".into(),
                revision: other_revision(),
            }),
        );
        assert!(matches!(state(&app, id), State::Failed { .. }));
    }
}
