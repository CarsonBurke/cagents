use super::{Icon, IconButton};
use std::borrow::Cow;

/// An action several parts of the app offer. Each takes its name and picture
/// from here, so the same thing reads the same wherever it is met. An action
/// that differs in what it does has its own name instead: a device's folder
/// is browsed in the app, since this computer's file manager can't reach it.
///
/// `docs/words.md` lists these for the guides and the phone.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommonAction {
    /// Opens a folder, or the folder a file is in, in this computer's file
    /// manager.
    ShowInFileManager,
    /// Puts the name of a branch on the clipboard.
    CopyBranch,
    /// Hands a file to the app this computer opens its kind with.
    OpenInDefaultApp,
    /// Copies a file another computer holds here, for the app this computer
    /// opens its kind with.
    OpenInThisComputersApp,
    /// Deletes a comment that wasn't sent.
    DeleteDraftComment,
    /// Does what failed once more. With more than one thing to do again beside
    /// it, it is Retry and what it repeats: Retry save.
    TryAgain,
}

impl CommonAction {
    pub const fn label(self) -> &'static str {
        match self {
            Self::ShowInFileManager => "Show in file manager",
            Self::CopyBranch => "Copy branch",
            Self::OpenInDefaultApp => "Open in default app",
            Self::OpenInThisComputersApp => "Open in this computer's app",
            Self::DeleteDraftComment => "Delete draft comment",
            Self::TryAgain => "Try again",
        }
    }

    pub const fn icon(self) -> Icon {
        match self {
            Self::ShowInFileManager => Icon::OpenFolder,
            Self::CopyBranch => Icon::Branch,
            Self::OpenInDefaultApp | Self::OpenInThisComputersApp => Icon::PopOut,
            Self::DeleteDraftComment => Icon::Delete,
            Self::TryAgain => Icon::Refresh,
        }
    }

    /// The name for opening a folder on `device`, or on this computer.
    pub fn folder_label(device: Option<&str>) -> Cow<'static, str> {
        device.map_or(Cow::Borrowed(Self::ShowInFileManager.label()), |device| {
            Cow::Owned(format!("Browse files on {device}"))
        })
    }

    /// Opening a file outside cagents, where `elsewhere` says another computer
    /// holds it.
    pub const fn open_file(elsewhere: bool) -> Self {
        if elsewhere {
            Self::OpenInThisComputersApp
        } else {
            Self::OpenInDefaultApp
        }
    }

    /// Its picture as the button's whole face, its name the tooltip.
    pub fn icon_button<'a, Message>(self) -> IconButton<'a, Message> {
        super::icon_button(self.icon(), self.label())
    }
}
