use super::*;

/// What a shell command was actually for.
///
/// Providers classify their own command invocations, which is what lets a
/// transcript say "Read src/app.rs" instead of reprinting an argv. Anything a
/// provider does not classify stays [`CommandAction::Run`] and is shown as the
/// command it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandAction {
    #[default]
    Run,
    Read,
    Search,
    List,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangeKind {
    Added,
    Deleted,
    Updated,
    /// `from` is the pre-rename path; the change's own path is the new one.
    Renamed {
        from: String,
    },
}

/// What a patch's hunk ranges count from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineOrigin {
    /// Positions in the file: line 12 of the patch is line 12 of the file.
    File,
    /// Not known to be file positions, such as the start of the text a Claude
    /// `Edit` searches for, which can be anywhere in the file. The lines'
    /// order and context hold; their numbers don't say where they are. A
    /// patch whose origin was not recorded is read this way.
    #[default]
    Excerpt,
}

/// One file's worth of a provider's edit, carrying the patch rather than a
/// rendering of it so the view can use the repository pane's diff canvas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct FileChange {
    pub path: String,
    pub kind: ChangeKind,
    /// Unified diff for this path alone.
    pub diff: String,
    /// What the diff's line numbers count from. Absent from an older record
    /// or source, which said nothing about it.
    #[serde(default)]
    pub lines: LineOrigin,
}

#[cfg(feature = "host")]
impl FileChange {
    pub fn confirm(&mut self, updated: bool, diff: Option<String>) -> bool {
        let kind_changed = updated && self.kind != ChangeKind::Updated;
        if kind_changed {
            self.kind = ChangeKind::Updated;
        }
        let patch_changed = diff.is_some_and(|diff| {
            let changed = self.lines != LineOrigin::File || self.diff != diff;
            self.diff = diff;
            self.lines = LineOrigin::File;
            changed
        });
        kind_changed || patch_changed
    }
}

/// As derived, except that a client from before [`LineOrigin`] is sent the
/// fields it decodes.
impl Serialize for FileChange {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !crate::terminal_ipc::encoding_before(crate::terminal_ipc::PATCH_LINE_ORIGIN) {
            return Self::serialize(self, serializer);
        }
        #[derive(Serialize)]
        #[serde(rename = "FileChange")]
        struct Before<'a> {
            path: &'a str,
            kind: &'a ChangeKind,
            diff: &'a str,
        }
        Before {
            path: &self.path,
            kind: &self.kind,
            diff: &self.diff,
        }
        .serialize(serializer)
    }
}

/// As derived, except that one from a source before [`LineOrigin`] has no
/// origin to read and is taken as an excerpt.
impl<'de> Deserialize<'de> for FileChange {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if !crate::terminal_ipc::decoding_before(crate::terminal_ipc::PATCH_LINE_ORIGIN) {
            return Self::deserialize(deserializer);
        }
        #[derive(Deserialize)]
        #[serde(rename = "FileChange")]
        struct Before {
            path: String,
            kind: ChangeKind,
            diff: String,
        }
        let Before { path, kind, diff } = Before::deserialize(deserializer)?;
        Ok(Self {
            path,
            kind,
            diff,
            lines: LineOrigin::Excerpt,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileChangeReply {
    Files(FileChangesSummary),
    Patches(FileChangePage),
}

/// Changes belong to the conversation or to an explicitly named delegate.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum FileChangeSource {
    Conversation,
    Subagent { id: String },
}
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FileChangeKey {
    pub source: FileChangeSource,
    pub path: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChangeSummary {
    pub ownership_unverified: bool,
    /// Absolute opening pathname from a known provider cwd (or absolute
    /// report). Parent traversal is preserved; this is not filesystem identity.
    pub resolved_path: Option<String>,
    pub revision: u64,
    pub key: FileChangeKey,
    pub kind: ChangeKind,
    pub succeeded: u64,
    pub pending: u64,
    pub failed: u64,
    /// Sum of reported successful patch edits, not a net repository diff.
    /// None when any successful patch lacks recognizable unified hunks.
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
    /// Replayed contributions whose ownership this process did not observe.
    /// These may be inherited by a fork; they are not this run's edits.
    pub imported: u64,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChangesCoverage {
    pub has_unloaded_history: bool,
    pub has_imported_history: bool,
    pub has_incomplete_delegated_history: bool,
    pub has_uncached_changes: bool,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChangesSummary {
    pub request_id: u64,
    pub revision: u64,
    pub files: Vec<FileChangeSummary>,
    pub total_files: usize,
    pub applied_files: usize,
    pub has_more: bool,
    pub coverage: FileChangesCoverage,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePatchCursor {
    pub ordinal: i64,
    pub file_index: usize,
    pub offset: usize,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct FileChangePatch {
    pub ownership_unverified: bool,
    pub item_id: String,
    pub kind: ChangeKind,
    pub status: ToolStatus,
    pub imported: bool,
    pub offset: usize,
    pub total_bytes: usize,
    pub diff: String,
    /// What the edit's line numbers count from, as [`FileChange::lines`].
    #[serde(default)]
    pub lines: LineOrigin,
}

/// The fields of a [`FileChangePatch`] before [`LineOrigin`], in order.
#[derive(Serialize, Deserialize)]
#[serde(rename = "FileChangePatch")]
pub(super) struct PatchBefore<Text, Kind> {
    ownership_unverified: bool,
    item_id: Text,
    kind: Kind,
    status: ToolStatus,
    imported: bool,
    offset: usize,
    total_bytes: usize,
    diff: Text,
}

/// As derived, except that a client from before [`LineOrigin`] is sent the
/// fields it decodes.
impl Serialize for FileChangePatch {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !crate::terminal_ipc::encoding_before(crate::terminal_ipc::PATCH_LINE_ORIGIN) {
            return Self::serialize(self, serializer);
        }
        PatchBefore {
            ownership_unverified: self.ownership_unverified,
            item_id: self.item_id.as_str(),
            kind: &self.kind,
            status: self.status,
            imported: self.imported,
            offset: self.offset,
            total_bytes: self.total_bytes,
            diff: self.diff.as_str(),
        }
        .serialize(serializer)
    }
}

/// As derived, except that one from a source before [`LineOrigin`] is taken
/// as an excerpt.
impl<'de> Deserialize<'de> for FileChangePatch {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if !crate::terminal_ipc::decoding_before(crate::terminal_ipc::PATCH_LINE_ORIGIN) {
            return Self::deserialize(deserializer);
        }
        let before = PatchBefore::<String, ChangeKind>::deserialize(deserializer)?;
        Ok(Self {
            ownership_unverified: before.ownership_unverified,
            item_id: before.item_id,
            kind: before.kind,
            status: before.status,
            imported: before.imported,
            offset: before.offset,
            total_bytes: before.total_bytes,
            diff: before.diff,
            lines: LineOrigin::Excerpt,
        })
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChangePage {
    pub request_id: u64,
    pub key: FileChangeKey,
    pub revision: u64,
    pub patches: Vec<FileChangePatch>,
    pub next: Option<FilePatchCursor>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}
