use super::*;

pub fn parse_worktree_list(output: &[u8]) -> Result<Vec<WorktreeRecord>, GitParseError> {
    let fields = nul_fields(output, "git worktree list")?;
    let mut records = Vec::new();
    let mut current: Option<WorktreeRecord> = None;

    for (index, field) in fields.iter().enumerate() {
        if field.is_empty() {
            if let Some(record) = current.take() {
                records.push(record);
            }
            continue;
        }
        let (key, value) = split_once_space(field);
        match key {
            b"worktree" => {
                if current.is_some() {
                    return Err(malformed(
                        "git worktree list",
                        index,
                        "missing record separator",
                    ));
                }
                let value = value.filter(|value| !value.is_empty()).ok_or_else(|| {
                    malformed("git worktree list", index, "worktree path is missing")
                })?;
                let path = bytes_to_path(value);
                current = Some(WorktreeRecord {
                    id: stable_worktree_id(&path),
                    path,
                    created_at_unix_ms: None,
                    head_oid: None,
                    branch: None,
                    detached: false,
                    bare: false,
                    lock: WorktreeLock::default(),
                    prunable_reason: None,
                });
            }
            b"HEAD" => {
                let record = current.as_mut().ok_or_else(|| {
                    malformed("git worktree list", index, "HEAD appeared before worktree")
                })?;
                let oid = utf8_value(value, "git worktree list", index, "HEAD")?;
                if !is_hex_oid(oid) {
                    return Err(malformed(
                        "git worktree list",
                        index,
                        "invalid HEAD object id",
                    ));
                }
                if oid != ZERO_SHA1 && !oid.bytes().all(|byte| byte == b'0') {
                    record.head_oid = Some(oid.into());
                }
            }
            b"branch" => {
                let record = current.as_mut().ok_or_else(|| {
                    malformed(
                        "git worktree list",
                        index,
                        "branch appeared before worktree",
                    )
                })?;
                let value = value
                    .ok_or_else(|| malformed("git worktree list", index, "branch is missing"))?;
                // A ref name is an arbitrary byte string and this label is
                // shown, never handed back to Git — the same standing as
                // `branch.head` in `git status`. Forcing it through a
                // conversion that can fail let one worktree checked out on an
                // undecodable branch fail the entire listing, and with it the
                // project load, `discover`, and every worktree reconciliation
                // that reads the list back.
                record.branch = Some(String::from_utf8_lossy(value).into_owned());
            }
            b"detached" => current_record(&mut current, index)?.detached = true,
            b"bare" => current_record(&mut current, index)?.bare = true,
            b"locked" => {
                let record = current_record(&mut current, index)?;
                record.lock.locked = true;
                record.lock.reason = optional_utf8(value, "git worktree list", index)?;
            }
            b"prunable" => {
                current_record(&mut current, index)?.prunable_reason =
                    optional_utf8(value, "git worktree list", index)?
                        .or_else(|| Some(String::new()));
            }
            _ => {
                if current.is_none() {
                    return Err(malformed(
                        "git worktree list",
                        index,
                        "field appeared before worktree",
                    ));
                }
                // Porcelain output may gain fields. Unknown fields are scoped to the
                // current record and can be ignored safely.
            }
        }
    }
    if current.is_some() {
        return Err(GitParseError::Truncated {
            format: "git worktree list",
        });
    }
    Ok(records)
}

/// Maximum untracked overflow bytes streamed past [`MAX_UNTRACKED_ENTRIES`]
/// before stopping `git status` early and reporting a lower bound (`N+ more`).
pub(super) const MAX_UNTRACKED_OVERFLOW_BYTES: usize = 16 * 1024 * 1024;

/// Hard upper bound on total bytes streamed from one `git status` invocation
/// (never buffered in memory).
pub(super) const MAX_STREAMED_STATUS_BYTES: usize = 64 * 1024 * 1024;

struct PendingRename {
    xy: [u8; 2],
    submodule: bool,
    index_oid: Option<String>,
    modes: [Vec<u8>; 3],
    path: Vec<u8>,
}

/// Incremental streaming parser for `git status --porcelain=v2 --branch -z`.
///
/// Keeps every header and tracked change (`1`, `2`, `u`), caps materialized
/// untracked entries (`?`) at `untracked_cap` (default [`MAX_UNTRACKED_ENTRIES`])
/// in Git's deterministic reporting order, counts excess untracked entries
/// without allocating paths, and stops the child stream once overflow bytes
/// reach `overflow_byte_limit` (`untracked_overflow_at_least = true`).
pub struct StatusStreamParser {
    untracked_cap: usize,
    overflow_byte_limit: usize,
    pending: Vec<u8>,
    expecting_rename_source: Option<(PendingRename, usize)>,
    field_index: usize,
    oid: Option<String>,
    branch: Option<String>,
    saw_oid: bool,
    saw_head: bool,
    upstream: Option<String>,
    ahead_behind: Option<(u64, u64)>,
    dirty: DirtyState,
    entries: Vec<ChangedPath>,
    untracked_kept: usize,
    untracked_overflow: bool,
    untracked_overflow_count: u64,
    untracked_overflow_at_least: bool,
    overflow_bytes: usize,
    hasher: sha2::Sha256,
    error: Option<GitParseError>,
}

impl Default for StatusStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

impl StatusStreamParser {
    pub fn new() -> Self {
        Self::with_limits(MAX_UNTRACKED_ENTRIES, MAX_UNTRACKED_OVERFLOW_BYTES)
    }

    pub fn with_limits(untracked_cap: usize, overflow_byte_limit: usize) -> Self {
        use sha2::Digest as _;
        Self {
            untracked_cap,
            overflow_byte_limit,
            pending: Vec::new(),
            expecting_rename_source: None,
            field_index: 0,
            oid: None,
            branch: None,
            saw_oid: false,
            saw_head: false,
            upstream: None,
            ahead_behind: None,
            dirty: DirtyState::default(),
            entries: Vec::new(),
            untracked_kept: 0,
            untracked_overflow: false,
            untracked_overflow_count: 0,
            untracked_overflow_at_least: false,
            overflow_bytes: 0,
            hasher: sha2::Sha256::new(),
            error: None,
        }
    }

    pub fn has_error(&self) -> bool {
        self.error.is_some()
    }

    pub fn push_chunk(&mut self, chunk: &[u8]) -> StreamControl {
        const MAX_PENDING_FIELD_BYTES: usize = 1024 * 1024;
        if self.error.is_some() || self.untracked_overflow_at_least {
            return StreamControl::Stop;
        }
        let mut rest = chunk;
        while let Some(nul) = rest.iter().position(|&byte| byte == 0) {
            let segment = &rest[..nul];
            rest = &rest[nul + 1..];
            if self.pending.len().saturating_add(segment.len()) > MAX_PENDING_FIELD_BYTES {
                self.error = Some(malformed(
                    "git status",
                    self.field_index,
                    "record exceeds maximum length",
                ));
                return StreamControl::Stop;
            }
            let control = if self.pending.is_empty() {
                self.parse_field(segment)
            } else {
                self.pending.extend_from_slice(segment);
                let field = std::mem::take(&mut self.pending);
                let control = self.parse_field(&field);
                self.pending = field;
                self.pending.clear();
                control
            };
            if control == StreamControl::Stop {
                return StreamControl::Stop;
            }
        }
        if !rest.is_empty() {
            if self.pending.len().saturating_add(rest.len()) > MAX_PENDING_FIELD_BYTES {
                self.error = Some(malformed(
                    "git status",
                    self.field_index,
                    "record exceeds maximum length",
                ));
                return StreamControl::Stop;
            }
            self.pending.extend_from_slice(rest);
        }
        StreamControl::Continue
    }

    fn parse_field(&mut self, field: &[u8]) -> StreamControl {
        use sha2::Digest as _;
        self.hasher.update(field);
        self.hasher.update([0]);
        let index = self.field_index;
        self.field_index += 1;
        if let Some((rename, record_index)) = self.expecting_rename_source.take() {
            if field.is_empty() {
                self.error = Some(malformed(
                    "git status",
                    index,
                    "rename source path is empty",
                ));
                return StreamControl::Stop;
            }
            let source = match repo_path_field(field, "git status", index) {
                Ok(source) => source,
                Err(error) => {
                    self.error = Some(error);
                    return StreamControl::Stop;
                }
            };
            let record = ChangedRecord {
                xy: &rename.xy,
                submodule: rename.submodule,
                index_oid: rename.index_oid,
                modes: [
                    rename.modes[0].as_slice(),
                    rename.modes[1].as_slice(),
                    rename.modes[2].as_slice(),
                ],
                path: rename.path.as_slice(),
            };
            if let Err(error) = push_changed_entries(
                &mut self.entries,
                &mut self.dirty,
                &record,
                Some(source),
                record_index,
            ) {
                self.error = Some(error);
                return StreamControl::Stop;
            }
            return StreamControl::Continue;
        }
        if field.is_empty() {
            return StreamControl::Continue;
        }
        if let Some(header) = field.strip_prefix(b"# ") {
            if let Some(value) = header.strip_prefix(b"branch.oid ") {
                self.saw_oid = true;
                let value = match utf8(value, "git status", index, "branch.oid") {
                    Ok(value) => value,
                    Err(error) => {
                        self.error = Some(error);
                        return StreamControl::Stop;
                    }
                };
                if value == "(initial)" {
                    self.oid = None;
                } else if is_hex_oid(value) {
                    self.oid = Some(value.into());
                } else {
                    self.error = Some(malformed("git status", index, "invalid branch.oid"));
                    return StreamControl::Stop;
                }
            } else if let Some(value) = header.strip_prefix(b"branch.head ") {
                self.saw_head = true;
                // A ref name is an arbitrary NUL- and LF-free byte string, not
                // UTF-8, and `git checkout -b` accepts one that no encoding
                // decodes. These two labels are display data — the branch is
                // shown, and the upstream is shown beside its ahead/behind
                // counts — so an undecodable byte renders as U+FFFD instead of
                // discarding every changed path in the snapshot with it.
                //
                // The exact bytes are deliberately not kept alongside, because
                // acting on the label is not what stops a lossy name from
                // naming the wrong ref. `ValidatedBranchName::parse` screens
                // ASCII only — U+FFFD contains no byte it forbids, so the
                // lossy name parses — and what actually refuses it is the
                // existence check every branch operation makes first:
                // `Self::push` resolves `refs/heads/<name>` through
                // `resolve_optional_revision` and reports "does not exist"
                // before a `git push` is ever spawned, because
                // `refs/heads/b<U+FFFD>ad` is not a ref this repository has.
                // That check is load-bearing, not incidental, and
                // `a_lossy_branch_label_cannot_act_on_the_branch_it_names`
                // pins it.
                self.branch = Some(String::from_utf8_lossy(value).into_owned());
            } else if let Some(value) = header.strip_prefix(b"branch.upstream ") {
                self.upstream = Some(String::from_utf8_lossy(value).into_owned());
            } else if let Some(value) = header.strip_prefix(b"branch.ab ") {
                // `--no-ahead-behind` says only that the branch and its
                // upstream differ, which leaves the counts unknown.
                if value != b"+? -?" {
                    match parse_ahead_behind(value, index) {
                        Ok(ab) => self.ahead_behind = Some(ab),
                        Err(error) => {
                            self.error = Some(error);
                            return StreamControl::Stop;
                        }
                    }
                }
            }
            return StreamControl::Continue;
        }

        match field[0] {
            b'1' => {
                let record = match parse_changed_record(field, index, 9) {
                    Ok(record) => record,
                    Err(error) => {
                        self.error = Some(error);
                        return StreamControl::Stop;
                    }
                };
                if let Err(error) =
                    push_changed_entries(&mut self.entries, &mut self.dirty, &record, None, index)
                {
                    self.error = Some(error);
                    return StreamControl::Stop;
                }
            }
            b'2' => {
                let record = match parse_changed_record(field, index, 10) {
                    Ok(record) => record,
                    Err(error) => {
                        self.error = Some(error);
                        return StreamControl::Stop;
                    }
                };
                let rename = PendingRename {
                    xy: [record.xy[0], record.xy[1]],
                    submodule: record.submodule,
                    index_oid: record.index_oid,
                    modes: [
                        record.modes[0].to_vec(),
                        record.modes[1].to_vec(),
                        record.modes[2].to_vec(),
                    ],
                    path: record.path.to_vec(),
                };
                self.expecting_rename_source = Some((rename, index));
            }
            b'u' => {
                let record = match fixed_fields(field, index, 11) {
                    Ok(record) => record,
                    Err(error) => {
                        self.error = Some(error);
                        return StreamControl::Stop;
                    }
                };
                let xy = record[1];
                if xy.len() != 2 {
                    self.error = Some(malformed(
                        "git status",
                        index,
                        "XY status must contain two bytes",
                    ));
                    return StreamControl::Stop;
                }
                if let Err(error) = increment(&mut self.dirty.conflicted) {
                    self.error = Some(error);
                    return StreamControl::Stop;
                }
                let submodule = record[2].first() == Some(&b'S');
                if submodule && let Err(error) = increment(&mut self.dirty.submodule) {
                    self.error = Some(error);
                    return StreamControl::Stop;
                }
                let path = match repo_path_field(record[10], "git status", index) {
                    Ok(path) => path,
                    Err(error) => {
                        self.error = Some(error);
                        return StreamControl::Stop;
                    }
                };
                let conflict = match parse_conflict_kind(xy, index) {
                    Ok(conflict) => conflict,
                    Err(error) => {
                        self.error = Some(error);
                        return StreamControl::Stop;
                    }
                };
                self.entries.push(ChangedPath {
                    path,
                    old_path: None,
                    area: ChangeArea::Conflict,
                    kind: ChangeKind::Unmerged,
                    conflict: Some(conflict),
                    submodule,
                    added_lines: None,
                    removed_lines: None,
                    index_oid: None,
                    // Each stage's mode and the worktree's: `m1 m2 m3 mW`.
                    link: Some(record[3..7].iter().any(|mode| is_link_mode(mode))),
                });
            }
            b'?' => {
                let path = match path_record(field, index) {
                    Ok(path) => path,
                    Err(error) => {
                        self.error = Some(error);
                        return StreamControl::Stop;
                    }
                };
                if let Err(error) = increment(&mut self.dirty.untracked) {
                    self.error = Some(error);
                    return StreamControl::Stop;
                }
                if self.untracked_kept < self.untracked_cap {
                    let repo_path = match repo_path_field(path, "git status", index) {
                        Ok(path) => path,
                        Err(error) => {
                            self.error = Some(error);
                            return StreamControl::Stop;
                        }
                    };
                    self.untracked_kept += 1;
                    self.entries.push(ChangedPath {
                        path: repo_path,
                        old_path: None,
                        area: ChangeArea::Untracked,
                        kind: ChangeKind::Untracked,
                        conflict: None,
                        // Every untracked file is listed by name, so a folder is
                        // another repository, which Git lists but doesn't enter.
                        submodule: path.ends_with(b"/"),
                        added_lines: None,
                        removed_lines: None,
                        index_oid: None,
                        // Git reports no mode for an untracked path; measuring
                        // it reads the file's own type.
                        link: None,
                    });
                } else {
                    self.untracked_overflow = true;
                    self.untracked_overflow_count = self.untracked_overflow_count.saturating_add(1);
                    self.overflow_bytes = self.overflow_bytes.saturating_add(field.len() + 1);
                    if self.overflow_bytes >= self.overflow_byte_limit {
                        self.untracked_overflow_at_least = true;
                        return StreamControl::Stop;
                    }
                }
            }
            // Only reported with `--ignored`, which this service never passes;
            // tolerated so a caller that adds it does not fail parsing.
            b'!' => {
                if let Err(error) = path_record(field, index) {
                    self.error = Some(error);
                    return StreamControl::Stop;
                }
            }
            _ => {
                self.error = Some(malformed("git status", index, "unknown record type"));
                return StreamControl::Stop;
            }
        }
        StreamControl::Continue
    }

    pub fn finish(self, stopped_early: bool) -> Result<(StatusSnapshot, [u8; 32]), GitParseError> {
        use sha2::Digest as _;
        if let Some(error) = self.error {
            return Err(error);
        }
        if !stopped_early {
            if let Some((_, index)) = self.expecting_rename_source {
                return Err(malformed(
                    "git status",
                    index + 1,
                    "rename source path is missing",
                ));
            }
            if !self.pending.is_empty() {
                return Err(GitParseError::Truncated {
                    format: "git status",
                });
            }
        }
        if !self.saw_oid || !self.saw_head {
            return Err(malformed(
                "git status",
                self.field_index,
                "branch.oid and branch.head headers are required",
            ));
        }

        let head = if let Some(oid) = self.oid {
            match self.branch.as_deref() {
                Some("(detached)") | None => HeadState::Detached { oid },
                Some(name) => HeadState::Branch {
                    name: name.into(),
                    oid,
                },
            }
        } else {
            HeadState::Unborn {
                branch: self.branch.filter(|name| name != "(detached)"),
            }
        };
        let tracking = match (self.upstream, self.ahead_behind) {
            (None, None) => TrackingState::NoUpstream,
            (Some(upstream), Some((ahead, behind))) => TrackingState::Compared {
                upstream,
                ahead,
                behind,
            },
            (upstream, _) => TrackingState::Unknown { upstream },
        };
        let status = StatusSnapshot {
            untracked_omitted: false,
            untracked_overflow: self.untracked_overflow,
            untracked_overflow_count: self.untracked_overflow_count,
            untracked_overflow_at_least: self.untracked_overflow_at_least,
            head,
            tracking,
            dirty: self.dirty,
            entries: self.entries,
        };
        Ok((status, self.hasher.finalize().into()))
    }
}

pub fn parse_status(output: &[u8]) -> Result<StatusSnapshot, GitParseError> {
    let mut parser = StatusStreamParser::new();
    let stopped_early = parser.push_chunk(output) == StreamControl::Stop;
    parser.finish(stopped_early).map(|(status, _)| status)
}

/// The fields of a porcelain-v2 `1` or `2` record that this service uses.
struct ChangedRecord<'a> {
    xy: &'a [u8],
    submodule: bool,
    /// `hI`, absent for a deletion staged from the index.
    index_oid: Option<String>,
    /// `mH mI mW`: the file modes in `HEAD`, the index and the worktree.
    modes: [&'a [u8]; 3],
    path: &'a [u8],
}

/// Whether a Git file mode names a symbolic link or a submodule's commit.
fn is_link_mode(mode: &[u8]) -> bool {
    matches!(mode, b"120000" | b"160000")
}

fn parse_changed_record<'a>(
    field: &'a [u8],
    index: usize,
    count: usize,
) -> Result<ChangedRecord<'a>, GitParseError> {
    let fields = fixed_fields(field, index, count)?;
    let xy = fields[1];
    if xy.len() != 2 {
        return Err(malformed(
            "git status",
            index,
            "XY status must contain two bytes",
        ));
    }
    // A staged deletion has an all-zero `hI`: there is nothing in the index.
    let index_oid = std::str::from_utf8(fields[7])
        .ok()
        .filter(|oid| is_hex_oid(oid) && oid.bytes().any(|byte| byte != b'0'))
        .map(str::to_owned);
    Ok(ChangedRecord {
        xy,
        submodule: fields[2].first() == Some(&b'S'),
        index_oid,
        modes: [fields[3], fields[4], fields[5]],
        path: fields[count - 1],
    })
}

/// Emits one entry per non-`.` half of an XY status.
///
/// A path staged *and* modified again in the worktree is two separate pieces of
/// work — the staged version can be committed while the worktree version is
/// still being edited — so it becomes two entries rather than one ambiguous
/// row. `dirty` is incremented exactly as it was before entries existed, so
/// the sidebar badges keep their current counts.
fn push_changed_entries(
    entries: &mut Vec<ChangedPath>,
    dirty: &mut DirtyState,
    record: &ChangedRecord<'_>,
    source: Option<RepoPath>,
    index: usize,
) -> Result<(), GitParseError> {
    let path = repo_path_field(record.path, "git status", index)?;
    if record.xy[0] != b'.' {
        increment(&mut dirty.staged)?;
    }
    if record.xy[1] != b'.' {
        increment(&mut dirty.unstaged)?;
    }
    if record.submodule {
        increment(&mut dirty.submodule)?;
    }
    let [head, index_mode, worktree] = record.modes;
    // The staged half compares HEAD with the index; the unstaged half, the
    // index with the worktree.
    for (code, area, sides) in [
        (record.xy[0], ChangeArea::Staged, [head, index_mode]),
        (record.xy[1], ChangeArea::Unstaged, [index_mode, worktree]),
    ] {
        if code == b'.' {
            continue;
        }
        let kind = change_kind_from_code(code);
        entries.push(ChangedPath {
            path: path.clone(),
            // The source belongs to the half that actually renamed or copied:
            // for `R.` the index moved the file, and the worktree half of `RM`
            // is an ordinary modification of the destination.
            old_path: match kind {
                ChangeKind::Renamed | ChangeKind::Copied => source.clone(),
                _ => None,
            },
            area,
            kind,
            conflict: None,
            submodule: record.submodule,
            added_lines: None,
            removed_lines: None,
            index_oid: record.index_oid.clone(),
            link: Some(sides.iter().any(|mode| is_link_mode(mode))),
        });
    }
    Ok(())
}

pub(super) fn change_kind_from_code(code: u8) -> ChangeKind {
    match code {
        b'M' => ChangeKind::Modified,
        b'T' => ChangeKind::TypeChanged,
        b'A' => ChangeKind::Added,
        b'D' => ChangeKind::Deleted,
        b'R' => ChangeKind::Renamed,
        b'C' => ChangeKind::Copied,
        b'U' => ChangeKind::Unmerged,
        b'?' => ChangeKind::Untracked,
        b'!' => ChangeKind::Ignored,
        other => ChangeKind::Unknown(char::from(other)),
    }
}

pub(super) fn parse_conflict_kind(xy: &[u8], index: usize) -> Result<ConflictKind, GitParseError> {
    Ok(match (xy[0], xy[1]) {
        (b'D', b'D') => ConflictKind::BothDeleted,
        (b'A', b'U') => ConflictKind::AddedByUs,
        (b'U', b'D') => ConflictKind::DeletedByThem,
        (b'U', b'A') => ConflictKind::AddedByThem,
        (b'D', b'U') => ConflictKind::DeletedByUs,
        (b'A', b'A') => ConflictKind::BothAdded,
        (b'U', b'U') => ConflictKind::BothModified,
        _ => {
            return Err(malformed("git status", index, "unknown unmerged XY status"));
        }
    })
}

pub(super) fn repo_path_field(
    bytes: &[u8],
    format: &'static str,
    index: usize,
) -> Result<RepoPath, GitParseError> {
    RepoPath::from_bytes(bytes).map_err(|error| malformed(format, index, error.to_string()))
}

fn parse_ahead_behind(value: &[u8], index: usize) -> Result<(u64, u64), GitParseError> {
    let value = utf8(value, "git status", index, "branch.ab")?;
    let mut parts = value.split_ascii_whitespace();
    let ahead = parts
        .next()
        .and_then(|part| part.strip_prefix('+'))
        .and_then(|part| part.parse().ok());
    let behind = parts
        .next()
        .and_then(|part| part.strip_prefix('-'))
        .and_then(|part| part.parse().ok());
    if parts.next().is_some() || ahead.is_none() || behind.is_none() {
        return Err(malformed("git status", index, "invalid branch.ab"));
    }
    Ok((ahead.unwrap(), behind.unwrap()))
}

/// Parses `git rev-list --left-right --count HEAD...UPSTREAM` output: two
/// counts, how far the left-hand commit is ahead, then behind.
pub fn parse_ahead_behind_counts(output: &[u8]) -> Result<(u64, u64), GitParseError> {
    let value = utf8(output, "git rev-list", 0, "left-right count")?;
    let mut parts = value.split_ascii_whitespace();
    let counts = (parts.next(), parts.next(), parts.next());
    match counts {
        (Some(ahead), Some(behind), None) => match (ahead.parse(), behind.parse()) {
            (Ok(ahead), Ok(behind)) => Ok((ahead, behind)),
            _ => Err(malformed("git rev-list", 0, "invalid left-right count")),
        },
        _ => Err(malformed("git rev-list", 0, "invalid left-right count")),
    }
}

fn fixed_fields(field: &[u8], index: usize, count: usize) -> Result<Vec<&[u8]>, GitParseError> {
    let fields: Vec<_> = field.splitn(count, |byte| *byte == b' ').collect();
    if fields.len() != count || fields.iter().any(|field| field.is_empty()) {
        Err(malformed(
            "git status",
            index,
            "record has missing or empty fields",
        ))
    } else {
        Ok(fields)
    }
}

/// The path of a `?` or `!` record, which is one space-separated field.
fn path_record(field: &[u8], index: usize) -> Result<&[u8], GitParseError> {
    if field.len() < 3 || field[1] != b' ' {
        Err(malformed("git status", index, "path is missing"))
    } else {
        Ok(&field[2..])
    }
}

/// One `git diff --numstat -z` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumstatRecord {
    pub path: RepoPath,
    pub old_path: Option<RepoPath>,
    /// `None` where Git printed `-`, which it does for binary files.
    pub added: Option<u64>,
    pub removed: Option<u64>,
}

pub fn parse_numstat(output: &[u8]) -> Result<Vec<NumstatRecord>, GitParseError> {
    const FORMAT: &str = "git diff --numstat";
    let fields = nul_fields(output, FORMAT)?;
    let mut records = Vec::new();
    let mut index = 0;
    while index < fields.len() {
        let field = fields[index];
        if field.is_empty() {
            return Err(malformed(FORMAT, index, "record is empty"));
        }
        let mut columns = field.splitn(3, |byte| *byte == b'\t');
        let added = columns
            .next()
            .ok_or_else(|| malformed(FORMAT, index, "added count is missing"))?;
        let removed = columns
            .next()
            .ok_or_else(|| malformed(FORMAT, index, "removed count is missing"))?;
        let path = columns
            .next()
            .ok_or_else(|| malformed(FORMAT, index, "path is missing"))?;
        let added = parse_numstat_count(added, FORMAT, index)?;
        let removed = parse_numstat_count(removed, FORMAT, index)?;
        let (path, old_path) = if path.is_empty() {
            // A rename or copy: the in-record path column is empty and the
            // source and destination follow as two more NUL-delimited fields.
            let source = fields
                .get(index + 1)
                .copied()
                .ok_or(GitParseError::Truncated { format: FORMAT })?;
            let destination = fields
                .get(index + 2)
                .copied()
                .ok_or(GitParseError::Truncated { format: FORMAT })?;
            index += 2;
            (
                repo_path_field(destination, FORMAT, index)?,
                Some(repo_path_field(source, FORMAT, index)?),
            )
        } else {
            (repo_path_field(path, FORMAT, index)?, None)
        };
        records.push(NumstatRecord {
            path,
            old_path,
            added,
            removed,
        });
        index += 1;
    }
    Ok(records)
}

fn parse_numstat_count(
    value: &[u8],
    format: &'static str,
    index: usize,
) -> Result<Option<u64>, GitParseError> {
    if value == b"-" {
        return Ok(None);
    }
    utf8(value, format, index, "count")?
        .parse::<u64>()
        .map(Some)
        .map_err(|_| malformed(format, index, "count is not a number"))
}

/// Compact measured line changes, omitting zero and unavailable sides.
///
/// A missing count is never promoted to zero: binary or unreadable paths can
/// remain unmeasured even when their change status is known.
pub fn line_change_counts(added: Option<u64>, removed: Option<u64>) -> String {
    match (
        added.filter(|count| *count != 0),
        removed.filter(|count| *count != 0),
    ) {
        (Some(added), Some(removed)) => format!("+{added} −{removed}"),
        (Some(added), None) => format!("+{added}"),
        (None, Some(removed)) => format!("−{removed}"),
        (None, None) => String::new(),
    }
}

/// Fills measured line counts into the entries of one area.
///
/// Counts stay `None` where Git reported none, which is every binary file.
/// Conflicts have no comparison; untracked text is measured separately from
/// the worktree because it does not appear in `git diff`.
pub fn merge_numstat(entries: &mut [ChangedPath], area: ChangeArea, records: &[NumstatRecord]) {
    let counts: BTreeMap<&[u8], (Option<u64>, Option<u64>)> = records
        .iter()
        .map(|record| (record.path.as_bytes(), (record.added, record.removed)))
        .collect();
    for entry in entries.iter_mut().filter(|entry| entry.area == area) {
        if let Some((added, removed)) = counts.get(entry.path.as_bytes()) {
            entry.added_lines = *added;
            entry.removed_lines = *removed;
        }
    }
}

pub(super) fn merge_diff_numstat(entries: &mut [DiffEntry], records: &[NumstatRecord]) {
    let counts: BTreeMap<&[u8], (Option<u64>, Option<u64>)> = records
        .iter()
        .map(|record| (record.path.as_bytes(), (record.added, record.removed)))
        .collect();
    for entry in entries.iter_mut() {
        if let Some((added, removed)) = counts.get(entry.path.as_bytes()) {
            entry.added_lines = *added;
            entry.removed_lines = *removed;
        }
    }
}

pub fn parse_name_status(output: &[u8]) -> Result<Vec<DiffEntry>, GitParseError> {
    const FORMAT: &str = "git diff --name-status";
    let fields = nul_fields(output, FORMAT)?;
    let mut entries = Vec::new();
    let mut index = 0;
    while index < fields.len() {
        let status = fields[index];
        let code = *status
            .first()
            .ok_or_else(|| malformed(FORMAT, index, "status is empty"))?;
        let kind = change_kind_from_code(code);
        let path_index = index + 1;
        let path = fields
            .get(path_index)
            .copied()
            .ok_or(GitParseError::Truncated { format: FORMAT })?;
        if matches!(kind, ChangeKind::Renamed | ChangeKind::Copied) {
            let destination = fields
                .get(path_index + 1)
                .copied()
                .ok_or(GitParseError::Truncated { format: FORMAT })?;
            entries.push(DiffEntry {
                path: repo_path_field(destination, FORMAT, path_index)?,
                old_path: Some(repo_path_field(path, FORMAT, path_index)?),
                kind,
                added_lines: None,
                removed_lines: None,
            });
            index = path_index + 2;
        } else {
            entries.push(DiffEntry {
                path: repo_path_field(path, FORMAT, path_index)?,
                old_path: None,
                kind,
                added_lines: None,
                removed_lines: None,
            });
            index = path_index + 1;
        }
    }
    Ok(entries)
}

/// Fields per commit in [`RepositoryService::history_command`]'s format.
pub(super) const HISTORY_FIELDS: usize = 10;

pub fn parse_history(output: &[u8]) -> Result<Vec<CommitSummary>, GitParseError> {
    const FORMAT: &str = "git log";
    let fields = nul_fields(output, FORMAT)?;
    if !fields.len().is_multiple_of(HISTORY_FIELDS) {
        return Err(malformed(
            FORMAT,
            fields.len() / HISTORY_FIELDS,
            "record does not have the requested field count",
        ));
    }
    let mut commits = Vec::with_capacity(fields.len() / HISTORY_FIELDS);
    for (record, chunk) in fields.chunks_exact(HISTORY_FIELDS).enumerate() {
        let oid = Oid::parse_object(utf8(chunk[0], FORMAT, record, "commit id")?)
            .map_err(|error| malformed(FORMAT, record, error.to_string()))?;
        let parents = utf8(chunk[1], FORMAT, record, "parents")?
            .split_ascii_whitespace()
            .map(|parent| {
                Oid::parse_object(parent)
                    .map_err(|error| malformed(FORMAT, record, error.to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        commits.push(CommitSummary {
            oid,
            parents,
            author: parse_identity(chunk[2], chunk[3], chunk[4]),
            committer: parse_identity(chunk[5], chunk[6], chunk[7]),
            // Message text is display data, not a protocol field: a commit
            // written in a legacy encoding still has a usable subject, so it is
            // rendered lossily instead of failing the page.
            subject: String::from_utf8_lossy(chunk[8]).into_owned(),
            body: String::from_utf8_lossy(chunk[9])
                .trim_end_matches('\n')
                .to_owned(),
        });
    }
    Ok(commits)
}

/// Builds one signature, degrading a date this cannot read rather than
/// discarding the page it belongs to.
///
/// A commit object's date line is whatever was written into it, and a history
/// imported from CVS or Subversion carries offsets Git itself will not
/// normalise: `+051800` comes back as `+51800`, `+0060` comes back verbatim,
/// and an offset that is not a number at all makes `%ad` print nothing. None
/// of that is evidence about the other 199 commits in the chunk, and a date is
/// display data — so an unreadable one becomes the epoch in UTC for that one
/// commit, which is visibly wrong in the row it belongs to instead of
/// invisibly fatal for the whole page.
fn parse_identity(name: &[u8], email: &[u8], date: &[u8]) -> CommitIdentity {
    let (timestamp, offset) = match std::str::from_utf8(date)
        .unwrap_or_default()
        .split_once(' ')
    {
        Some((timestamp, offset)) => (timestamp.parse::<i64>().unwrap_or_default(), offset),
        None => (0, ""),
    };
    CommitIdentity {
        name: String::from_utf8_lossy(name).into_owned(),
        email: String::from_utf8_lossy(email).into_owned(),
        timestamp,
        offset_minutes: parse_timezone_offset(offset).unwrap_or_default(),
    }
}

/// Parses a commit's recorded UTC offset into minutes, exactly as Git reads it.
///
/// Git treats the field as a signed decimal number `N` and splits it as
/// `N / 100` hours plus `N % 100` minutes, with no range check on either: that
/// is why `+0060` displays an hour east of UTC and `+51800` displays 518 hours
/// east of it. Reproducing the same arithmetic is what makes a rendered
/// timestamp agree with `git log` on the commits that have such an offset,
/// rather than merely not crashing on them. `None` means the field was not a
/// number, or named an offset too large to hold.
pub(super) fn parse_timezone_offset(value: &str) -> Option<i32> {
    let (sign, digits) = match value.as_bytes().first()? {
        b'+' => (1, &value[1..]),
        b'-' => (-1, &value[1..]),
        _ => return None,
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value = digits.parse::<i32>().ok()?;
    (value / 100)
        .checked_mul(60)?
        .checked_add(value % 100)?
        .checked_mul(sign)
}

/// Parses the `for-each-ref` format used by
/// [`RepositoryService::refs_command`]: NUL-separated fields, one newline-
/// terminated line per ref. Ref names cannot contain either byte, so the
/// framing is unambiguous.
///
/// A ref this cannot classify is skipped rather than fatal, exactly as
/// [`parse_worktree_list`] skips a field it does not know and
/// [`ChangeKind::Unknown`] absorbs a status letter it does not know. The
/// alternative — one `git update-ref refs/remotes/weird` or one branch whose
/// name is not UTF-8 discarding every changed path in the snapshot — treats a
/// ref nobody asked about as evidence that Git's whole answer is untrustworthy.
pub fn parse_refs(output: &[u8]) -> Result<RefListing, GitParseError> {
    const FORMAT: &str = "git for-each-ref";
    const REMOTES: &str = "refs/remotes/";
    let mut listing = RefListing::default();
    // A remote name may contain a slash, so `refs/remotes/te/am/main` is
    // `main` on a remote called `te/am` or `am/main` on one called `te`, and
    // the ref name alone cannot say which. The symbolic
    // `refs/remotes/<remote>/HEAD` refs in this same output are the one place
    // the boundary is unambiguous, because `HEAD` is always the last
    // component — so the remote-tracking refs are held back until every one of
    // those has been read, and then split at the longest remote name the
    // listing actually proved exists.
    let mut pending: Vec<(ValidatedRefName, Oid)> = Vec::new();
    for (record, line) in output
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .enumerate()
    {
        let fields: Vec<_> = line.split(|byte| *byte == 0).collect();
        if fields.len() != 5 {
            return Err(malformed(
                FORMAT,
                record,
                "ref record has a wrong field count",
            ));
        }
        // The field count is the framing and stays a hard requirement; the
        // name is not, because a ref name is bytes and only a `ValidatedRefName`
        // can ever be handed back to Git as a revision.
        let Some(name) = std::str::from_utf8(fields[0])
            .ok()
            .and_then(|name| ValidatedRefName::parse(name).ok())
        else {
            continue;
        };
        let oid = Oid::parse_object(utf8(fields[1], FORMAT, record, "objectname")?)
            .map_err(|error| malformed(FORMAT, record, error.to_string()))?;
        if name.as_str().starts_with("refs/heads/") {
            listing.local.push(LocalRefRecord {
                name,
                oid,
                upstream: optional_ref(fields[3]),
                head: fields[4] == b"*",
            });
            continue;
        }
        let Some(rest) = name.as_str().strip_prefix(REMOTES) else {
            continue;
        };
        // Symbolic-ness is read from the raw field rather than from a parsed
        // target, so a target this cannot represent still keeps the ref out of
        // the branch list.
        if !fields[2].is_empty() {
            if let (Some(remote), Some(target)) =
                (rest.strip_suffix("/HEAD"), optional_ref(fields[2]))
            {
                listing.remote_heads.push(RemoteHead {
                    remote: remote.to_owned(),
                    target,
                });
            }
            listing.unoffered.push((name, oid));
            continue;
        }
        pending.push((name, oid));
    }
    let remotes: Vec<&str> = listing
        .remote_heads
        .iter()
        .map(|head| head.remote.as_str())
        .collect();
    for (name, oid) in pending {
        // Guaranteed: only a name carrying this prefix reaches `pending`.
        let rest = &name.as_str()[REMOTES.len()..];
        let split = remotes
            .iter()
            .filter(|remote| {
                rest.strip_prefix(**remote)
                    .is_some_and(|branch| branch.starts_with('/'))
            })
            .max_by_key(|remote| remote.len())
            .map(|remote| ((*remote).to_owned(), rest[remote.len() + 1..].to_owned()))
            // No remote in this listing advertises a `HEAD` that covers this
            // ref, so the first component is the only reading there is — and
            // it is the one Git's own default refspec produces.
            .or_else(|| {
                rest.split_once('/')
                    .map(|(remote, branch)| (remote.to_owned(), branch.to_owned()))
            });
        let Some((remote, branch)) = split else {
            listing.unoffered.push((name, oid));
            continue;
        };
        listing.remote.push(RemoteRefRecord {
            remote,
            branch,
            name,
            oid,
        });
    }
    Ok(listing)
}

/// A ref name Git reported in an optional field, or `None` when the field was
/// empty or named something this cannot hand back to Git.
fn optional_ref(value: &[u8]) -> Option<ValidatedRefName> {
    ValidatedRefName::parse(std::str::from_utf8(value).ok()?).ok()
}

/// Parses `git config -z --get-regexp ^remote\.` output, whose records are
/// `key LF value NUL`.
pub fn parse_remote_config(output: &[u8]) -> Result<Vec<RemoteRecord>, GitParseError> {
    const FORMAT: &str = "git config";
    let mut remotes: BTreeMap<String, RemoteRecord> = BTreeMap::new();
    for (record, field) in nul_fields(output, FORMAT)?.into_iter().enumerate() {
        if field.is_empty() {
            continue;
        }
        let (key, value) = match field.iter().position(|byte| *byte == b'\n') {
            Some(split) => (&field[..split], &field[split + 1..]),
            None => (field, &field[field.len()..]),
        };
        let Some(rest) = key.strip_prefix(b"remote.") else {
            continue;
        };
        let rest = utf8(rest, FORMAT, record, "config key")?;
        // A remote name may itself contain dots, so the *last* dot separates
        // the name from the variable.
        let Some((name, variable)) = rest.rsplit_once('.') else {
            continue;
        };
        if name.is_empty() || !matches!(variable, "url" | "pushurl" | "gh-resolved") {
            continue;
        }
        let entry = remotes
            .entry(name.to_owned())
            .or_insert_with(|| RemoteRecord {
                name: name.to_owned(),
                fetch_url: None,
                push_url: None,
                gh_resolved: None,
            });
        // URLs are opaque configuration text rather than a path this service
        // reopens, so an undecodable byte is rendered rather than fatal.
        let value = String::from_utf8_lossy(value).into_owned();
        // Git fetches from the first configured URL. Preserve that primary
        // destination when a remote has multiple fetch or push URLs.
        match variable {
            "url" => _ = entry.fetch_url.get_or_insert(value),
            "pushurl" => _ = entry.push_url.get_or_insert(value),
            _ => entry.gh_resolved = Some(value),
        }
    }
    // A remote is somewhere to fetch from or push to; gh's note alone is not.
    Ok(remotes
        .into_values()
        .filter(|remote| remote.fetch_url.is_some() || remote.push_url.is_some())
        .collect())
}

/// Parses a NUL-delimited path list, deduplicated and sorted.
///
/// `git ls-files -c` prints one line per index stage, so an unmerged path
/// appears up to three times; the file tree wants it once.
pub fn parse_path_list(
    output: &[u8],
    format: &'static str,
) -> Result<Vec<RepoPath>, GitParseError> {
    let mut paths = nul_fields(output, format)?
        .into_iter()
        .filter(|field| !field.is_empty())
        .enumerate()
        .map(|(index, field)| repo_path_field(field, format, index))
        .collect::<Result<Vec<_>, _>>()?;
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Parses `git ls-files -t`, deduplicated, sorted, and counted by
/// trackedness.
///
/// `-t` puts a one-byte status tag and a space ahead of each path. `?` is an
/// "other", i.e. an untracked file; every other tag a listing of cached and
/// other files can carry — `H` cached, `S` skip-worktree, `M` unmerged —
/// describes an index entry, so anything but `?` is tracked. `git ls-files`
/// prints one record per index stage, so an unmerged path arrives three times
/// and the count is taken after deduplication.
pub fn parse_working_files(output: &[u8]) -> Result<WorkingFiles, GitParseError> {
    const FORMAT: &str = "git ls-files -t";
    let mut tagged: BTreeMap<RepoPath, bool> = BTreeMap::new();
    for (record, field) in nul_fields(output, FORMAT)?.into_iter().enumerate() {
        if field.is_empty() {
            continue;
        }
        if field.len() < 2 || field[1] != b' ' {
            return Err(malformed(FORMAT, record, "record has no status tag"));
        }
        let tracked = tagged
            .entry(repo_path_field(&field[2..], FORMAT, record)?)
            .or_default();
        *tracked |= field[0] != b'?';
    }
    let tracked_count = tagged.values().filter(|tracked| **tracked).count();
    let untracked = tagged
        .values()
        .enumerate()
        .filter(|(_, tracked)| !**tracked)
        .filter_map(|(index, _)| u32::try_from(index).ok())
        .collect();
    Ok(WorkingFiles {
        paths: tagged.into_keys().collect(),
        tracked_count,
        untracked,
        ..WorkingFiles::default()
    })
}

pub(super) fn file_inventory_digest(files: &[u8], status: &[u8]) -> FileInventoryDigest {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    for part in [files, status] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    FileInventoryDigest(hasher.finalize().into())
}

/// SHA-256 over the snapshot's options, every raw listing, and the filesystem
/// identity of every path status reports, or `None` when one of those paths
/// was modified or changed at or after `racy_after`.
///
/// Status alone cannot stand for the line counts: an unstaged file edited
/// again keeps its status line, and an untracked file's line is only its
/// name. Their contents cannot change without changing the identity hashed
/// here, except within one timestamp tick, which the racy window excludes.
/// The ctime is checked as well as the mtime because a copy that restores
/// the mtime (`cp -p`, `rsync -t`) leaves only the ctime current.
///
/// Not covered: configuration that changes line counts without changing
/// status, such as `.git/info/attributes` or a `diff` driver. A read after
/// any other change picks it up.
///
/// A path stamped in the future, as an archive or a skewed network
/// filesystem can leave it, counts as racy until the clock passes it. Every
/// read runs in full until then; none is ever wrongly reported unchanged.
pub(super) fn snapshot_digest(
    worktree: &Path,
    options: SnapshotOptions,
    listing: &SnapshotListing,
    racy_after: std::time::SystemTime,
) -> Option<SnapshotDigest> {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;

    let mut hasher = Sha256::new();
    let part = |hasher: &mut Sha256, bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    part(&mut hasher, worktree.as_os_str().as_encoded_bytes());
    part(
        &mut hasher,
        &[
            u8::from(options.untracked_changes),
            u8::from(options.untracked_files),
            u8::from(listing.status.untracked_overflow),
            u8::from(listing.status.untracked_overflow_at_least),
        ],
    );
    part(
        &mut hasher,
        &listing.status.untracked_overflow_count.to_le_bytes(),
    );
    part(&mut hasher, &listing.status_hash);
    match &listing.files {
        SnapshotFiles::Listed(files) => {
            part(&mut hasher, &[1]);
            part(&mut hasher, &files.stdout);
        }
        SnapshotFiles::TrackedCount(count) => {
            part(&mut hasher, &[0]);
            part(&mut hasher, &(*count as u64).to_le_bytes());
        }
    }
    part(
        &mut hasher,
        &listing.remotes.exit_code.unwrap_or(-1).to_le_bytes(),
    );
    part(&mut hasher, &listing.remotes.stdout);
    part(&mut hasher, &listing.refs.stdout);
    let operation = serde_json::to_vec(&listing.operation).unwrap_or_default();
    part(&mut hasher, &operation);
    for entry in &listing.status.entries {
        let Ok(metadata) = fs::symlink_metadata(worktree.join(entry.path.as_path())) else {
            hasher.update([0]);
            continue;
        };
        let changed = std::time::UNIX_EPOCH
            + Duration::new(
                metadata.ctime().max(0) as u64,
                metadata.ctime_nsec().clamp(0, 999_999_999) as u32,
            );
        if changed >= racy_after
            || metadata
                .modified()
                .map_or(true, |modified| modified >= racy_after)
        {
            return None;
        }
        hasher.update([1]);
        for field in [
            metadata.dev(),
            metadata.ino(),
            u64::from(metadata.mode()),
            metadata.size(),
            metadata.mtime() as u64,
            metadata.mtime_nsec() as u64,
            metadata.ctime() as u64,
            metadata.ctime_nsec() as u64,
        ] {
            hasher.update(field.to_le_bytes());
        }
    }
    Some(SnapshotDigest(hasher.finalize().into()))
}

/// Parses `git config --get-regexp ^remote\.`, whose exit 1 only means the
/// repository has no remotes configured.
pub(super) fn remote_records(
    command: &CommandSpec,
    output: ProcessOutput,
) -> Result<Vec<RemoteRecord>, RepositoryError> {
    if output.success {
        let parsed = parse_remote_config(&output.stdout);
        invalid_output(parsed, output)
    } else if output.exit_code == Some(1) {
        Ok(Vec::new())
    } else {
        Err(git_failure(command, output).into())
    }
}

/// What `git ls-files -t` says of an index entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum IndexTag {
    Merged,
    SkipWorktree,
    /// In conflict: the path has an entry for each side that has the file.
    Unmerged,
}

/// Parses `git ls-files -t -z` index records into each path and its entry's
/// tag. Conflict stages repeat a path.
#[doc(hidden)]
pub fn parse_tagged_index_paths(output: &[u8]) -> Result<Vec<(RepoPath, IndexTag)>, GitParseError> {
    const FORMAT: &str = "git ls-files -t";
    let mut paths = Vec::new();
    for (record, field) in nul_fields(output, FORMAT)?.into_iter().enumerate() {
        if field.is_empty() {
            continue;
        }
        if field.len() < 2 || field[1] != b' ' {
            return Err(malformed(FORMAT, record, "record has no status tag"));
        }
        paths.push((
            repo_path_field(&field[2..], FORMAT, record)?,
            match field[0] {
                b'S' => IndexTag::SkipWorktree,
                b'M' => IndexTag::Unmerged,
                _ => IndexTag::Merged,
            },
        ));
    }
    Ok(paths)
}

/// Git's file mode for a gitlink, i.e. a submodule's recorded commit.
#[doc(hidden)]
pub const GITLINK_MODE: u32 = 0o160_000;
/// Git's file mode for a symbolic link blob.
pub(super) const SYMLINK_MODE: u32 = 0o120_000;

/// One index entry from `git ls-files -s -z`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct IndexEntry {
    pub mode: u32,
    pub oid: Oid,
    /// 0 for a merged path, 1/2/3 for base/ours/theirs of a conflict.
    pub stage: u8,
    pub path: RepoPath,
}

#[doc(hidden)]
pub fn parse_index_entries(output: &[u8]) -> Result<Vec<IndexEntry>, GitParseError> {
    const FORMAT: &str = "git ls-files -s";
    let mut entries = Vec::new();
    for (record, field) in nul_fields(output, FORMAT)?.into_iter().enumerate() {
        if field.is_empty() {
            continue;
        }
        let split = field
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(|| malformed(FORMAT, record, "index entry has no path separator"))?;
        let mut columns = utf8(&field[..split], FORMAT, record, "index entry")?.split(' ');
        let mode = columns
            .next()
            .and_then(|mode| u32::from_str_radix(mode, 8).ok())
            .ok_or_else(|| malformed(FORMAT, record, "index entry mode is invalid"))?;
        let oid = columns
            .next()
            .ok_or_else(|| malformed(FORMAT, record, "index entry object id is missing"))
            .and_then(|oid| {
                Oid::parse_object(oid).map_err(|error| malformed(FORMAT, record, error.to_string()))
            })?;
        let stage = columns
            .next()
            .and_then(|stage| stage.parse::<u8>().ok())
            .filter(|stage| *stage <= 3)
            .ok_or_else(|| malformed(FORMAT, record, "index entry stage is invalid"))?;
        entries.push(IndexEntry {
            mode,
            oid,
            stage,
            path: repo_path_field(&field[split + 1..], FORMAT, record)?,
        });
    }
    Ok(entries)
}

pub(super) fn parse_index_paths(output: &[u8]) -> Result<IndexPaths, GitParseError> {
    let entries = parse_index_entries(output)?;
    let gitlinks = entries.iter().any(|entry| entry.mode == GITLINK_MODE);
    let mut paths = entries
        .into_iter()
        .map(|entry| entry.path)
        .collect::<Vec<_>>();
    // Git lists the index in path order, conflict stages adjacent.
    paths.dedup();
    Ok(IndexPaths { paths, gitlinks })
}

/// One tree entry from `git ls-tree -z`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct TreeEntry {
    pub mode: u32,
    pub oid: Oid,
    pub path: RepoPath,
}

#[doc(hidden)]
pub fn parse_tree_entries(output: &[u8]) -> Result<Vec<TreeEntry>, GitParseError> {
    const FORMAT: &str = "git ls-tree";
    let mut entries = Vec::new();
    for (record, field) in nul_fields(output, FORMAT)?.into_iter().enumerate() {
        if field.is_empty() {
            continue;
        }
        let split = field
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(|| malformed(FORMAT, record, "tree entry has no path separator"))?;
        let mut columns = utf8(&field[..split], FORMAT, record, "tree entry")?.split(' ');
        let mode = columns
            .next()
            .and_then(|mode| u32::from_str_radix(mode, 8).ok())
            .ok_or_else(|| malformed(FORMAT, record, "tree entry mode is invalid"))?;
        // The object type column is redundant with the mode this service acts
        // on, so it is validated for shape and then skipped.
        columns
            .next()
            .ok_or_else(|| malformed(FORMAT, record, "tree entry type is missing"))?;
        let oid = columns
            .next()
            .ok_or_else(|| malformed(FORMAT, record, "tree entry object id is missing"))
            .and_then(|oid| {
                Oid::parse_object(oid).map_err(|error| malformed(FORMAT, record, error.to_string()))
            })?;
        entries.push(TreeEntry {
            mode,
            oid,
            path: repo_path_field(&field[split + 1..], FORMAT, record)?,
        });
    }
    Ok(entries)
}

/// One object of a `git cat-file --batch` stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BatchObject {
    Content(Vec<u8>),
    /// Git answered `<oid> missing`, which it does for an object this
    /// repository does not have — the state a blobless or otherwise partial
    /// clone is left in when its promisor remote cannot be reached.
    Missing,
}

/// Splits `git cat-file --batch` output into one payload per requested object.
///
/// Each present object is a `<oid> <type> <size>` header line, exactly `size`
/// bytes of content, and a terminating newline, so the content itself needs no
/// escaping and a NUL or newline inside a blob cannot desynchronise the
/// stream. An absent object is a bare `<oid> missing` line with no content and
/// no trailing newline of its own.
pub(super) fn parse_batch_blobs(
    output: &[u8],
    format: &'static str,
) -> Result<Vec<BatchObject>, GitParseError> {
    let mut objects = Vec::new();
    let mut cursor = 0;
    while cursor < output.len() {
        let record = objects.len();
        let header_end = output[cursor..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|offset| cursor + offset)
            .ok_or(GitParseError::Truncated { format })?;
        let header = utf8(&output[cursor..header_end], format, record, "batch header")?;
        if header.ends_with(" missing") {
            objects.push(BatchObject::Missing);
            cursor = header_end + 1;
            continue;
        }
        let size = header
            .rsplit(' ')
            .next()
            .and_then(|size| size.parse::<usize>().ok())
            .ok_or_else(|| malformed(format, record, "batch header size is invalid"))?;
        let content_start = header_end + 1;
        let content_end = content_start
            .checked_add(size)
            .filter(|end| *end < output.len())
            .ok_or(GitParseError::Truncated { format })?;
        objects.push(BatchObject::Content(
            output[content_start..content_end].to_vec(),
        ));
        // Skip the newline Git appends after the content.
        cursor = content_end + 1;
    }
    Ok(objects)
}

/// Whether Git's porcelain output proves that no destination took the update.
///
/// `--porcelain` lines are `<flag> TAB <from>:<to> TAB <summary>`, and `!`
/// means a remote refused the update, which is definitive evidence that its
/// ref did not move, unless the summary is `[remote failure]`: then it never
/// said. A remote with several push URLs is pushed to each in
/// turn, each reporting under its own `To` header, and one can refuse what
/// another accepted. So the push was refused only when every destination it
/// was sent to reported `!`; a destination that reported nothing, perhaps
/// because it could not be reached, proves nothing either way. Without the
/// captured destination list there is no count to hold the report to.
pub(super) fn push_refused_everywhere(
    output: &[u8],
    refspec: &str,
    destinations: Option<&[OsString]>,
) -> bool {
    let refusals: Vec<bool> = output
        .split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let mut columns = line.split(|byte| *byte == b'\t');
            let flag = columns.next()?;
            (columns.next()? == refspec.as_bytes()).then(|| {
                flag.first() == Some(&b'!')
                    && !columns
                        .next()
                        .is_some_and(|summary| summary.starts_with(b"[remote failure]"))
            })
        })
        .collect();
    destinations.is_some_and(|destinations| {
        !destinations.is_empty()
            && refusals.len() == destinations.len()
            && refusals.iter().all(|refused| *refused)
    })
}

/// Whether a failed push may have sent a destination the update, as far as
/// its output tells.
///
/// Git's exit status doesn't: a connection lost over HTTP ends with 1, as a
/// `pre-push` hook's refusal does, and the server may still apply what it was
/// sent. But the hook runs first, so Git then prints neither a status for the
/// ref nor `Done`, and says nothing of the connection. A hook that prints one
/// of these itself only makes the outcome less certain.
pub(super) fn push_may_have_sent(
    stdout: &[u8],
    stderr: &[u8],
    refspec: &str,
    destinations: Option<&[OsString]>,
) -> bool {
    // What one destination reported follows its hook's output, so it is kept.
    // An earlier one's may be among what is left out.
    let several = destinations.is_none_or(|destinations| destinations.len() != 1);
    let dropped = crate::process::OUTPUT_DROPPED.trim_ascii_end();
    stdout.split(|byte| *byte == b'\n').any(|line| {
        line == b"Done"
            || line.split(|byte| *byte == b'\t').nth(1) == Some(refspec.as_bytes())
            || several && line == dropped
    }) || stderr.split(|byte| *byte == b'\n').any(|line| {
        [
            b"error: RPC failed".as_slice(),
            b"send-pack: unexpected disconnect",
            b"fatal: the remote end hung up unexpectedly",
        ]
        .iter()
        .any(|start| line.starts_with(start))
            || several && line == dropped
    })
}

/// Whether a failed push that shows no sign of having sent anything, by
/// [`push_may_have_sent`], says that Git never reached the remote.
///
/// Git ends with one of these when it can't read what refs the remote has,
/// which it does before it sends anything; a connection lost later ends with
/// another message.
pub(super) fn push_never_connected(stderr: &[u8]) -> bool {
    stderr
        .split(|byte| *byte == b'\n')
        .rfind(|line| line.starts_with(b"fatal: "))
        .is_some_and(|line| {
            [
                b"fatal: Could not read from remote repository.".as_slice(),
                b"fatal: unable to access '",
                b"fatal: Authentication failed for '",
                b"fatal: could not read Username for '",
                b"fatal: could not read Password for '",
            ]
            .iter()
            .any(|start| line.starts_with(start))
                || line.starts_with(b"fatal: repository '") && line.ends_with(b"' not found")
        })
}

/// The submodules for whose commits Git refused a push, as
/// `--recurse-submodules=check` has it do before it sends anything. It then
/// hangs up on the remote, which otherwise reads as a lost connection.
pub(super) fn push_refused_for_submodules(
    stdout: &[u8],
    stderr: &[u8],
    refspec: &str,
) -> Option<Vec<String>> {
    if push_may_have_sent(stdout, b"", refspec, Some(&[OsString::new()])) {
        return None;
    }
    let mut lines = stderr.split(|byte| *byte == b'\n');
    lines.find(|line| *line == b"The following submodule paths contain changes that can")?;
    lines
        .next()
        .filter(|line| *line == b"not be found on any remote:")?;
    let mut submodules = Vec::new();
    for line in lines.by_ref() {
        let Some(path) = line.strip_prefix(b"  ") else {
            break;
        };
        submodules.push(String::from_utf8_lossy(path).into_owned());
    }
    (!submodules.is_empty() && lines.any(|line| line == b"fatal: Aborting.")).then_some(submodules)
}

/// Whether a push must find the commits its submodules are at on a remote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SubmoduleCheck {
    Off,
    On,
}

impl SubmoduleCheck {
    /// From `git config -z --get-regexp` of `push.recurseSubmodules` and
    /// `submodule.recurse`, of which Git takes the last. A value this doesn't
    /// know is no reason to skip the check.
    pub(super) fn configured(output: &[u8]) -> Self {
        let last = output
            .split(|byte| *byte == 0)
            .rfind(|entry| !entry.is_empty());
        // A key without a value means true.
        let value = last.map(|entry| {
            entry
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(b"true".as_slice(), |at| &entry[at + 1..])
        });
        match value {
            None => Self::Off,
            Some(value)
                if [b"no".as_slice(), b"false", b"off", b"0", b""]
                    .iter()
                    .any(|off| value.eq_ignore_ascii_case(off)) =>
            {
                Self::Off
            }
            Some(_) => Self::On,
        }
    }
}

/// Classifies raw bytes of a file with `mode` without ever decoding them
/// lossily.
pub(super) fn classify_bytes(bytes: Vec<u8>, mode: u32) -> DiffSide {
    let size = bytes.len() as u64;
    if bytes.iter().take(BINARY_SNIFF_BYTES).any(|byte| *byte == 0) {
        return DiffSide::Binary { bytes: size };
    }
    match String::from_utf8(bytes) {
        Ok(text) => DiffSide::Text {
            text,
            bytes: size,
            // Git records only whether the owner may run a file.
            executable: mode & 0o100 != 0,
        },
        Err(_) => DiffSide::InvalidUtf8 { bytes: size },
    }
}

/// Reads one comparison side from the worktree.
///
/// Every step here is anchored to a descriptor rather than to a name, because a
/// name resolves to whatever is there at the moment it is resolved. A symlink
/// is still reported as a link with its target rather than read as though it
/// were the file itself, but no component of the path is ever followed, the
/// size comes from the same descriptor the bytes come from, and the read is
/// bounded — so a classification and the read that acts on it cannot describe
/// different objects.
pub(super) fn read_worktree_side(root: &fs_safety::Root, path: &RepoPath) -> DiffSide {
    let unreadable = |error: &dyn fmt::Display| DiffSide::Unreadable {
        reason: error.to_string(),
    };
    let relative = path.as_path();
    let metadata = match fs_safety::metadata_beneath(root, relative) {
        Ok(metadata) => metadata,
        Err(error) if error.is_not_found() => return DiffSide::Absent,
        Err(error) => return unreadable(&error),
    };
    if metadata.file_type().is_symlink() {
        return match fs_safety::read_link_beneath(root, relative) {
            Ok(target) => DiffSide::Symlink { target },
            Err(error) => unreadable(&error),
        };
    }
    if !metadata.is_file() {
        return DiffSide::NotRegularFile;
    }

    let mut file = match fs_safety::open_beneath(root, relative) {
        Ok(file) => file,
        Err(error) if error.is_not_found() => return DiffSide::Absent,
        Err(error) => return unreadable(&error),
    };
    let opened = match fs_safety::metadata_of(&file) {
        Ok(metadata) => metadata,
        Err(error) => return unreadable(&error),
    };
    if !opened.is_file() {
        return DiffSide::NotRegularFile;
    }
    if opened.len() > MAX_DIFF_SIDE_BYTES {
        return DiffSide::Oversize {
            bytes: opened.len(),
        };
    }
    match fs_safety::read_bounded(&mut file, MAX_DIFF_SIDE_BYTES) {
        // `read_bounded` reads one byte past the limit precisely so that "at the
        // limit" and "over it" stay distinguishable. A file that grew after its
        // size was taken from the descriptor lands here.
        Ok(bytes) if bytes.len() as u64 > MAX_DIFF_SIDE_BYTES => DiffSide::Oversize {
            bytes: bytes.len() as u64,
        },
        Ok(bytes) => classify_bytes(bytes, std::os::unix::fs::MetadataExt::mode(&opened)),
        Err(error) => unreadable(&error),
    }
}

/// Measures untracked text without one Git process (or allocation) per file.
/// The same descriptor-relative resolver and per-side limit as the diff reader
/// apply; failed, changing, and budget-exhausted reads leave honest unknowns.
pub(super) fn measure_untracked(
    worktree: &Path,
    entries: &mut [ChangedPath],
    cancellation: &CancellationToken,
) {
    let mut untracked = entries
        .iter_mut()
        .filter(|entry| entry.area == ChangeArea::Untracked && !entry.submodule)
        .take(MAX_UNTRACKED_STATUS_FILES)
        .peekable();
    if cancellation.is_cancelled() || untracked.peek().is_none() {
        return;
    }
    let Ok(root) = fs_safety::Root::open(worktree) else {
        return;
    };
    let mut remaining = MAX_UNTRACKED_STATUS_BYTES;
    let mut bytes = Vec::new();
    for entry in untracked {
        if cancellation.is_cancelled() {
            break;
        }
        // Whether the path is a link, even where the byte budget leaves its
        // lines uncounted.
        entry.link = fs_safety::metadata_beneath(&root, entry.path.as_path())
            .ok()
            .map(|metadata| metadata.file_type().is_symlink());
        if remaining == 0 {
            continue;
        }
        if let Some(lines) =
            untracked_line_count(&root, &entry.path, cancellation, &mut remaining, &mut bytes)
        {
            entry.added_lines = Some(lines);
            entry.removed_lines = Some(0);
        }
    }
}

/// Resolve the checkout locator once for operations that mix Git and direct
/// file access. If resolution fails, let Git report its usual path error.
#[doc(hidden)]
pub fn physical_worktree(worktree: &Path) -> Cow<'_, Path> {
    match worktree.canonicalize() {
        Ok(path) => Cow::Owned(path),
        Err(_) => Cow::Borrowed(worktree),
    }
}

pub(super) fn untracked_line_count(
    root: &fs_safety::Root,
    path: &RepoPath,
    cancellation: &CancellationToken,
    remaining: &mut u64,
    bytes: &mut Vec<u8>,
) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;

    let relative = path.as_path();
    // Refuse known nonregular objects before opening, then classify the actual
    // descriptor again: a name can change between these two calls.
    let metadata = fs_safety::metadata_beneath(root, relative).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let mut file = fs_safety::open_beneath(root, relative).ok()?;
    let opened = fs_safety::metadata_of(&file).ok()?;
    if !opened.is_file() || opened.len() > MAX_DIFF_SIDE_BYTES || opened.len() >= *remaining {
        return None;
    }
    bytes.clear();
    let mut chunk = [0; 64 * 1024];
    loop {
        if cancellation.is_cancelled() || *remaining == 0 {
            return None;
        }
        // One extra byte distinguishes a file that grew beyond the limit.
        let limit = (MAX_DIFF_SIDE_BYTES + 1 - bytes.len() as u64)
            .min(*remaining)
            .min(chunk.len() as u64) as usize;
        let read = match file.read(&mut chunk[..limit]) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        *remaining -= read as u64;
        if read == 0 {
            break;
        }
        let sniff = read.min(BINARY_SNIFF_BYTES.saturating_sub(bytes.len()));
        if chunk[..sniff].contains(&0) {
            return None;
        }
        if bytes.len() as u64 + read as u64 > MAX_DIFF_SIDE_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    // Reject concurrent writes and replacement/unlink races rather than attach
    // counts from a different object to this path in the snapshot.
    let identity = |metadata: &fs::Metadata| {
        (
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    };
    let after = fs_safety::metadata_of(&file).ok()?;
    let named = fs_safety::metadata_beneath(root, relative).ok()?;
    if identity(&opened) != identity(&after)
        || identity(&after) != identity(&named)
        || bytes.len() as u64 != after.len()
        || cancellation.is_cancelled()
    {
        return None;
    }
    std::str::from_utf8(bytes).ok()?;
    Some(
        bytes.iter().filter(|byte| **byte == b'\n').count() as u64
            + u64::from(!bytes.is_empty() && bytes.last() != Some(&b'\n')),
    )
}

fn increment(value: &mut u32) -> Result<(), GitParseError> {
    *value = value.checked_add(1).ok_or(GitParseError::CounterOverflow {
        format: "git status",
    })?;
    Ok(())
}

/// `for-each-ref` ends every record with a newline that its fields cannot
/// separate from a newline inside a worktree path, so each format ends in a
/// NUL and records are split on the NUL-newline pair, which no path contains.
pub fn nul_terminated_lines(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = output;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let (record, remainder) = match rest.windows(2).position(|pair| pair == b"\0\n") {
            Some(end) => (&rest[..end], &rest[end + 2..]),
            None => (rest, &[][..]),
        };
        rest = remainder;
        Some(record)
    })
}

pub(super) fn nul_fields<'a>(
    output: &'a [u8],
    format: &'static str,
) -> Result<Vec<&'a [u8]>, GitParseError> {
    if output.is_empty() {
        return Ok(Vec::new());
    }
    if output.last() != Some(&0) {
        return Err(GitParseError::Truncated { format });
    }
    Ok(output[..output.len() - 1]
        .split(|byte| *byte == 0)
        .collect())
}

pub(super) fn split_once_space(field: &[u8]) -> (&[u8], Option<&[u8]>) {
    match field.iter().position(|byte| *byte == b' ') {
        Some(index) => (&field[..index], Some(&field[index + 1..])),
        None => (field, None),
    }
}

fn current_record(
    current: &mut Option<WorktreeRecord>,
    index: usize,
) -> Result<&mut WorktreeRecord, GitParseError> {
    current
        .as_mut()
        .ok_or_else(|| malformed("git worktree list", index, "field appeared before worktree"))
}

fn utf8_value<'a>(
    value: Option<&'a [u8]>,
    format: &'static str,
    index: usize,
    name: &str,
) -> Result<&'a str, GitParseError> {
    let value = value.ok_or_else(|| malformed(format, index, format!("{name} is missing")))?;
    utf8(value, format, index, name)
}

pub(super) fn utf8<'a>(
    value: &'a [u8],
    format: &'static str,
    index: usize,
    name: &str,
) -> Result<&'a str, GitParseError> {
    std::str::from_utf8(value).map_err(|_| malformed(format, index, format!("{name} is not UTF-8")))
}

fn optional_utf8(
    value: Option<&[u8]>,
    format: &'static str,
    index: usize,
) -> Result<Option<String>, GitParseError> {
    value
        .filter(|value| !value.is_empty())
        .map(|value| utf8(value, format, index, "value").map(str::to_owned))
        .transpose()
}

pub(super) fn malformed(
    format: &'static str,
    record: usize,
    reason: impl Into<String>,
) -> GitParseError {
    GitParseError::Malformed {
        format,
        record,
        reason: reason.into(),
    }
}
