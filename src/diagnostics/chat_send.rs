use serde::{Deserialize, Serialize};

pub(super) const DIRECTORY: &str = "chat-send";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatSendRefusal {
    UpdatePrepared,
    DialogOpen,
    PaneMoving,
    FileChooserOpen,
    DraftReplaced,
    DraftAlreadyStarted,
    PaneClosed,
    CardStateMissing,
    StaleComposer,
    WaitingForWorkspace,
    WorkspaceReopening,
    WorkspaceRemoving,
    WorkspaceUnavailable,
    AwaitingAdmission,
    Starting,
    FirstMessagePending,
    PaneClosing,
    ConversationTransition,
    AccountUnavailable,
    AccountRecoveryRequired,
    AccountProviderMismatch,
    AccountLaunchSettings,
    AccountUnchanged,
    ConversationUnavailable,
    Reconnecting,
    PermissionModeChanged,
    DevicePermissionUnconfirmed,
    StorageUnavailable,
    ModeUnavailable,
    TurnChanged,
    CommandNotAdmitted,
    ProviderConversationChanged,
    SubmissionRejected,
    /// No longer written: no provider limits how many files a message
    /// carries, or refuses its images. Kept so a recorded file still reads.
    QueuedAttachmentLimit,
    ImagesRefused,
    AttachmentsElsewhere,
    ProjectUnchosen,
    OpeningOnDevice,
    ProjectTrust,
}

impl ChatSendRefusal {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::UpdatePrepared => "preparing an update",
            Self::DialogOpen => "dialog open",
            Self::PaneMoving => "pane moving",
            Self::FileChooserOpen => "file chooser open",
            Self::DraftReplaced => "draft replaced",
            Self::DraftAlreadyStarted => "draft already started",
            Self::PaneClosed => "pane closed",
            Self::CardStateMissing => "no card state",
            Self::StaleComposer => "draft changed",
            Self::WaitingForWorkspace => "waiting for the workspace",
            Self::WorkspaceReopening => "reopening the workspace",
            Self::WorkspaceRemoving => "project or worktree being removed",
            Self::WorkspaceUnavailable => "workspace unavailable",
            Self::AwaitingAdmission => "waiting for admission",
            Self::Starting => "conversation starting",
            Self::FirstMessagePending => "first message still being sent",
            Self::PaneClosing => "pane closing",
            Self::ConversationTransition => "conversation changing",
            Self::AccountUnavailable => "account unavailable",
            Self::AccountRecoveryRequired => "account recovery required",
            Self::AccountProviderMismatch => "account belongs to another provider",
            Self::AccountLaunchSettings => "account could not keep the launch settings",
            Self::AccountUnchanged => "account selection did not change the account",
            Self::ConversationUnavailable => "conversation unavailable",
            Self::Reconnecting => "reconnecting",
            Self::PermissionModeChanged => "permission mode changed",
            Self::DevicePermissionUnconfirmed => "device could not confirm the permission mode",
            Self::StorageUnavailable => "storage unavailable",
            Self::ModeUnavailable => "send mode unavailable",
            Self::TurnChanged => "turn changed while loading an attachment",
            Self::CommandNotAdmitted => "message could not enter the send queue",
            Self::ProviderConversationChanged => "provider switched conversations",
            Self::SubmissionRejected => "draft could not be prepared for submission",
            Self::QueuedAttachmentLimit => "combined queued message exceeds the attachment limit",
            Self::ImagesRefused => "provider refuses the draft's images",
            Self::AttachmentsElsewhere => "attachments cannot be sent to another computer yet",
            Self::ProjectUnchosen => "no project chosen on this device",
            Self::OpeningOnDevice => "chat opening on another device",
            Self::ProjectTrust => "waiting for an answer about trusting the project",
        }
    }
}

#[cfg(feature = "ui")]
mod writer {
    use std::sync::{
        OnceLock,
        atomic::{AtomicU32, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    };
    use std::thread::{self, JoinHandle};

    use super::{ChatSendRefusal, DIRECTORY};
    use crate::diagnostics::{self, Event, Product, Recorder};
    use crate::model::CardId;

    static PENDING: OnceLock<SyncSender<Option<Event>>> = OnceLock::new();
    static SKIPPED: AtomicU32 = AtomicU32::new(0);
    const UNAVAILABLE: &str = "cagents-ui: private chat send diagnostics are unavailable";

    fn skip(count: u32) {
        let _ = SKIPPED.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
            Some(previous.saturating_add(count))
        });
    }

    pub struct Writer {
        pending: SyncSender<Option<Event>>,
        thread: Option<JoinHandle<()>>,
    }

    impl Writer {
        fn start(
            open: impl FnOnce() -> std::io::Result<Recorder> + Send + 'static,
        ) -> std::io::Result<Self> {
            let (pending, events) = mpsc::sync_channel(32);
            let thread = thread::Builder::new()
                .name("cagents-chat-diagnostics".into())
                .spawn(move || {
                    let Ok(mut recorder) = open() else {
                        eprintln!("{UNAVAILABLE}");
                        return;
                    };
                    while let Ok(Some(event)) = events.recv() {
                        let mut skipped = SKIPPED.swap(0, Ordering::Relaxed);
                        if let Err(error) = recorder.append_with_gap(event, &mut skipped) {
                            if !diagnostics::transient(&error) {
                                eprintln!("{UNAVAILABLE}");
                                return;
                            }
                            skip(skipped.saturating_add(1));
                        }
                    }
                    let count = SKIPPED.swap(0, Ordering::Relaxed);
                    if count > 0 {
                        let _ = recorder.append_with_gap(Event::EventsSkipped { count }, &mut 0);
                    }
                })?;
            Ok(Self {
                pending,
                thread: Some(thread),
            })
        }
    }

    impl Drop for Writer {
        fn drop(&mut self) {
            let _ = self.pending.send(None);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// The recorder can wait for file locks and sync to disk. Keep that off
    /// the UI thread, and drain admitted events before recording process exit.
    pub fn start_writer() -> std::io::Result<Writer> {
        // The updater relies on a complete window lifecycle log. Chat events
        // and any gaps in them have their own retention and lock.
        let path = diagnostics::state_path()?.join(DIRECTORY);
        let writer =
            Writer::start(move || Recorder::open_version(&path, Product::Ui, crate::version()))?;
        PENDING
            .set(writer.pending.clone())
            .map_err(|_| std::io::Error::other("chat diagnostics already started"))?;
        Ok(writer)
    }

    impl ChatSendRefusal {
        pub fn record(self, card: CardId, generation: u64) {
            // Composer notes can include account names or provider details.
            tracing::info!(
                target: "cagents::chat::send",
                %card,
                generation,
                reason = ?self,
                "Chat submission refused"
            );
            if let Some(pending) = PENDING.get()
                && matches!(
                    pending.try_send(Some(Event::ChatSendRefused {
                        card,
                        generation,
                        reason: self
                    })),
                    Err(TrySendError::Full(_))
                )
            {
                skip(1);
            }
        }
    }

    #[test]
    fn writer_drains_an_admitted_refusal_before_exit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cagents/diagnostics");
        let chat_path = path.join(DIRECTORY);
        let writer = Writer::start(move || Recorder::open(&chat_path, Product::Ui)).unwrap();
        let event = Event::ChatSendRefused {
            card: CardId::new(),
            generation: 12,
            reason: ChatSendRefusal::DialogOpen,
        };
        writer.pending.try_send(Some(event.clone())).unwrap();
        drop(writer);
        let report = diagnostics::inspect_at(path).unwrap();
        assert_eq!(report.chat_send_records.unwrap()[0].event, event);
    }
}

#[cfg(feature = "ui")]
pub use writer::start_writer;
