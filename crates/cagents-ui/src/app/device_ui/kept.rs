//! The open Files dialog, as the window's next process opens it again.

use super::*;

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(in crate::app) struct KeptFiles {
    device: Option<String>,
    directory: PathBuf,
    /// The open file's name in `directory`. What was typed in it is kept
    /// apart, and put back as the file is read.
    file: Option<PathBuf>,
    #[serde(deserialize_with = "crate::sidebar::known_or_default")]
    panel: Panel,
}

impl Cagents {
    /// The open dialog, for the window's next process. The one that adds a
    /// device isn't kept, nor the one that chooses a project's folder: each
    /// answers what asked for it, which is gone by then.
    pub(in crate::app) fn kept_files(&self) -> Option<KeptFiles> {
        let state = &self.device_ui;
        if !state.open || state.configure || state.choosing {
            return None;
        }
        // Another folder typed in the shown one's place isn't open before it
        // is asked for.
        let (directory, file) = match &state.pending {
            Some(Operation::List { path }) => (path, &state.linked_file),
            _ => (
                &state.directory,
                if state.file.is_some() {
                    &state.file
                } else {
                    &state.linked_file
                },
            ),
        };
        directory.to_str()?;
        Some(KeptFiles {
            device: selected_device(),
            directory: directory.clone(),
            file: file.clone().filter(|file| file.to_str().is_some()),
            panel: state.panel,
        })
    }

    pub(in crate::app) fn hash_kept_files(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        let files = &self.device_ui;
        if !files.open || files.configure || files.choosing {
            false.hash(state);
            return;
        }
        let (directory, file) = match &files.pending {
            Some(Operation::List { path }) => (path, &files.linked_file),
            _ => (
                &files.directory,
                if files.file.is_some() {
                    &files.file
                } else {
                    &files.linked_file
                },
            ),
        };
        let Some(directory) = directory.to_str() else {
            false.hash(state);
            return;
        };
        true.hash(state);
        crate::device::selected()
            .map(|device| device.name.as_str())
            .hash(state);
        directory.hash(state);
        file.as_ref().and_then(|file| file.to_str()).hash(state);
        files.panel.hash(state);
    }

    pub(in crate::app) fn reopen_files(&mut self, kept: KeptFiles) -> Task<Message> {
        if self.workspace_inputs_blocked() || kept.device != selected_device() {
            return Task::none();
        }
        let path = (!kept.directory.as_os_str().is_empty()).then_some(kept.directory);
        let opened = self.update_device(match (path, kept.file) {
            (Some(folder), Some(file)) if kept.panel == Panel::Files => Action::OpenFile {
                path: folder.join(file),
                fragment: None,
            },
            (path, _) => Action::OpenIn {
                path,
                panel: kept.panel,
            },
        });
        self.device_ui.linked_again = self.device_ui.linked_file.is_some();
        opened
    }
}
