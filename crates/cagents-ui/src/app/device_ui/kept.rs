//! The open Files dialog, as the window's next process opens it again.

use super::*;

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(in crate::app) struct KeptFiles {
    device: Option<String>,
    directory: PathBuf,
    /// The name in `directory` of the file the dialog itself held open, in
    /// versions before files opened in panes. What was typed in it is kept
    /// apart, and put back as its pane reads it.
    #[serde(skip_serializing)]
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
        let directory = match &state.pending {
            Some(Operation::List { path }) => path,
            _ => &state.directory,
        };
        directory.to_str()?;
        Some(KeptFiles {
            device: selected_device(),
            directory: directory.clone(),
            file: None,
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
        let directory = match &files.pending {
            Some(Operation::List { path }) => path,
            _ => &files.directory,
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
        files.panel.hash(state);
    }

    pub(in crate::app) fn reopen_files(&mut self, kept: KeptFiles) -> Task<Message> {
        if self.workspace_inputs_blocked() || kept.device != selected_device() {
            return Task::none();
        }
        if let Some(file) = kept.file.filter(|file| {
            kept.panel == Panel::Files
                && kept.directory.is_absolute()
                && Some(file.as_os_str()) == file.file_name()
        }) {
            return self.open_file_in_pane(None, kept.directory.join(file), None);
        }
        let path = (!kept.directory.as_os_str().is_empty()).then_some(kept.directory);
        self.update_device(Action::OpenIn {
            path,
            panel: kept.panel,
        })
    }
}
