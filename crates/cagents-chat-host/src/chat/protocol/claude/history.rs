use super::*;

/// How much of a conversation's end is indexed. Reading a longer one whole
/// would hold up its opening for many seconds.
const INDEXED_BYTES: u64 = 1024 * 1024 * 1024;
/// How far into a longer conversation its opening prompt is looked for.
const OPENING_BYTES: u64 = 16 * 1024 * 1024;
/// How much of the tool calls' and results' IDs an index holds.
const TOOL_REF_BYTES: usize = 32 * 1024 * 1024;
const TOOL_REFS: usize = 200_000;
pub(super) const BEFORE_ENDING: &str =
    "This needs more of the Claude transcript than its indexed end";

/// Why a transcript could not be indexed from where the read began.
enum Unindexed {
    /// The index was full at this position.
    Full(u64),
    Failed(super::super::SetupError),
}

impl<E: Into<super::super::SetupError>> From<E> for Unindexed {
    fn from(error: E) -> Self {
        Self::Failed(error.into())
    }
}

fn stopped_by_updates(saved_root: Option<&Path>) -> HashSet<String> {
    saved_root.map_or_else(HashSet::new, crate::stopped_turns::load)
}

impl History {
    /// About how many items the links not handed over hold, once a page of
    /// `links` of them held `items`: exact when none are left. Links hold
    /// items at different rates, as a tool's result joins its call, so this
    /// is at the rate of every page handed over so far.
    pub(super) fn unfetched(&mut self, links: usize, items: usize) -> u64 {
        self.handed.0 += links;
        self.handed.1 += items;
        let (links, items) = self.handed;
        let left = self.offset + self.ending.as_ref().map_or(0, |ending| ending.links_before);
        if left == 0 {
            0
        } else if links == 0 {
            left as u64
        } else {
            // A link left is history that exists, however few items it is
            // estimated to hold.
            ((left as f64 * items as f64 / links as f64).round() as u64).max(1)
        }
    }
    /// The account configuration and resolved directory whose transcript a
    /// launch resumes. Only a launch that names neither exactly fails here.
    pub(super) fn locate(
        launch: &Launch,
        id: &str,
    ) -> Result<(PathBuf, PathBuf), super::super::SetupError> {
        validate_id(id).map_err(super::super::SetupError::Invalid)?;
        let saved_cwd = &launch.recipe.working_directory;
        let cwd = match saved_cwd.canonicalize() {
            Ok(cwd) => cwd,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && saved_cwd.is_absolute()
                    && saved_cwd.components().all(|part| {
                        matches!(
                            part,
                            std::path::Component::RootDir | std::path::Component::Normal(_)
                        )
                    }) =>
            {
                saved_cwd.clone()
            }
            Err(error) => {
                return Err(super::super::SetupError::Unavailable(format!(
                    "Cannot resolve Claude session directory: {error}"
                )));
            }
        };
        let config = config_dir(launch, &cwd).ok_or("Cannot locate Claude config without HOME")?;
        Ok((config, cwd))
    }

    /// Whether a conversation has a transcript to resume from that can be
    /// opened, without reading any of it.
    pub(super) fn confirm(config: &Path, cwd: &Path, id: &str) -> Result<(), HistoryUnavailable> {
        Self::transcript(config, cwd, id).map(drop)
    }

    pub(super) fn length(config: &Path, cwd: &Path, id: &str) -> Option<u64> {
        let (_, file) = Self::transcript(config, cwd, id).ok()?;
        file.metadata().ok().map(|metadata| metadata.len())
    }

    pub(super) fn transcript(
        config: &Path,
        cwd: &Path,
        id: &str,
    ) -> Result<(PathBuf, File), HistoryUnavailable> {
        let path = crate::agent::claude_transcript_for_start(config, cwd, id).map_err(|error| {
            let error = match error {
                crate::agent::ClaudeTranscriptError::Missing(diagnostic) => {
                    return HistoryUnavailable::Missing(diagnostic);
                }
                crate::agent::ClaudeTranscriptError::Invalid(message) => {
                    super::super::SetupError::Invalid(message)
                }
                crate::agent::ClaudeTranscriptError::Unavailable(message) => {
                    super::super::SetupError::Unavailable(message)
                }
            };
            if crate::agent::claude_transcript_exists(config, cwd, id) {
                HistoryUnavailable::Unreadable(error)
            } else {
                HistoryUnavailable::Unconfirmed(error)
            }
        })?;
        let mut options = std::fs::OpenOptions::new();
        use std::os::unix::fs::OpenOptionsExt as _;
        options
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let file = options.open(&path).map_err(|error| {
            let diagnostic = format!(
                "Cannot open exact Claude transcript at {}: {error}",
                path.display()
            );
            if error.kind() == std::io::ErrorKind::NotFound {
                HistoryUnavailable::Missing(diagnostic)
            } else {
                HistoryUnavailable::Unreadable(super::super::SetupError::Unavailable(diagnostic))
            }
        })?;
        Ok((path, file))
    }

    pub(super) fn open(
        config: &Path,
        cwd: &Path,
        id: &str,
        saved_root: Option<&Path>,
        ending: Option<u64>,
    ) -> Result<Self, HistoryUnavailable> {
        let (path, file) = Self::transcript(config, cwd, id)?;
        let stops = saved_root
            .map(|root| stop_markers::load(root, id))
            .transpose()
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "Cannot read saved Claude stop markers");
                None
            })
            .unwrap_or_default();
        let stopped_by_updates = stopped_by_updates(saved_root);
        let mut history = match ending {
            Some(bytes) => Self::index_ending(file, id, stops, &stopped_by_updates, bytes),
            None => Self::index_through(
                file,
                id,
                TOOL_REF_BYTES,
                TOOL_REFS,
                stops,
                &stopped_by_updates,
                None,
            ),
        }
        .map_err(HistoryUnavailable::Unreadable)?;
        history.subagent_dir = Some(path.with_extension("").join("subagents"));
        history.blocked_calls = saved_root
            .map(|root| blocked_calls::load(root, id))
            .transpose()
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "Cannot read saved Claude blocked calls");
                None
            })
            .into_iter()
            .flatten()
            .collect();
        if let Some(root) = saved_root {
            saved::remember_claude(
                root,
                id,
                &saved::Source::claude(config.to_owned(), cwd.to_owned()),
            );
        }
        Ok(history)
    }
    #[cfg(test)]
    pub(super) fn index(file: File, id: &str) -> Result<Self, String> {
        Self::index_with_tool_budget(file, id, 32 * 1024 * 1024, 200_000)
    }
    #[cfg(test)]
    pub(super) fn index_with_tool_budget(
        file: File,
        id: &str,
        tool_bytes_limit: usize,
        tool_count_limit: usize,
    ) -> Result<Self, String> {
        Self::index_for_start(file, id, tool_bytes_limit, tool_count_limit, Vec::new())
            .map_err(|error| error.to_string())
    }
    #[cfg(test)]
    pub(super) fn index_for_start(
        file: File,
        id: &str,
        tool_bytes_limit: usize,
        tool_count_limit: usize,
        stops: Vec<StopReceipt>,
    ) -> Result<Self, super::super::SetupError> {
        Self::index_through(
            file,
            id,
            tool_bytes_limit,
            tool_count_limit,
            stops,
            &HashSet::new(),
            None,
        )
    }

    pub(super) fn index_through(
        file: File,
        id: &str,
        tool_bytes_limit: usize,
        tool_count_limit: usize,
        stops: Vec<StopReceipt>,
        stopped_by_updates: &HashSet<String>,
        through: Option<u64>,
    ) -> Result<Self, super::super::SetupError> {
        let unavailable =
            |error: std::io::Error| super::super::SetupError::Unavailable(error.to_string());
        let metadata = file.metadata().map_err(unavailable)?;
        if !metadata.is_file() {
            return Err("Claude transcript must be a regular file".into());
        }
        let end = through.unwrap_or(metadata.len());
        let mut from = end.saturating_sub(INDEXED_BYTES);
        loop {
            match Self::index_from(
                file.try_clone().map_err(unavailable)?,
                id,
                tool_bytes_limit,
                tool_count_limit,
                stops.clone(),
                stopped_by_updates,
                from,
                through,
                false,
            ) {
                Ok(history) => return Ok(history),
                Err(Unindexed::Failed(error)) => return Err(error),
                // Keep the newest history: as much of the end as fits if it
                // is like the part that filled the index.
                Err(Unindexed::Full(at)) => from = end.max(at) - (at - from) * 3 / 4,
            }
        }
    }

    /// Indexes about the last `bytes` of the transcript, for a reader that
    /// wants its newest messages. A page that needs anything earlier fails.
    pub(super) fn index_ending(
        file: File,
        id: &str,
        stops: Vec<StopReceipt>,
        stopped_by_updates: &HashSet<String>,
        bytes: u64,
    ) -> Result<Self, super::super::SetupError> {
        let length = file
            .metadata()
            .map_err(|error| super::super::SetupError::Unavailable(error.to_string()))?
            .len();
        match Self::index_from(
            file,
            id,
            TOOL_REF_BYTES,
            TOOL_REFS,
            stops,
            stopped_by_updates,
            length.saturating_sub(bytes),
            None,
            true,
        ) {
            Ok(history) => Ok(history),
            Err(Unindexed::Failed(error)) => Err(error),
            Err(Unindexed::Full(_)) => Err(BEFORE_ENDING.into()),
        }
    }

    /// Whether `error` refused a page only because the transcript before the
    /// indexed end is to be read first.
    pub(super) fn goes_on_after(&self, error: &str) -> bool {
        error == BEFORE_ENDING && self.ending.as_ref().is_some_and(|ending| ending.goes_on)
    }

    /// The whole transcript, as it was when its end was indexed, and the place
    /// in its chain where the pages handed over so far begin.
    pub(super) fn index_rest(
        &self,
        saved_root: Option<&Path>,
    ) -> Result<(Self, usize), super::super::SetupError> {
        let ending = self
            .ending
            .as_ref()
            .ok_or("The Claude transcript is already indexed whole")?;
        let stops = saved_root
            .and_then(|root| stop_markers::load(root, &self.session_id).ok())
            .unwrap_or_default();
        let mut whole = Self::index_through(
            self.file
                .try_clone()
                .map_err(|error| super::super::SetupError::Unavailable(error.to_string()))?,
            &self.session_id,
            TOOL_REF_BYTES,
            TOOL_REFS,
            stops,
            &stopped_by_updates(saved_root),
            Some(ending.end),
        )?;
        // A record keeps its place in the file, where its ID can be there twice.
        let shown = &self.chain[self.offset..];
        let marks = shown
            .iter()
            .take_while(|link| link.offset().is_none())
            .count();
        // All of the transcript can leave out a record that its end shows, as
        // a queued message that turns out to have been taken before the end.
        // The pages then go on from the next one there is.
        let at = shown.get(marks).and_then(Link::offset).and_then(|shown| {
            let place = |joins: &dyn Fn(u64) -> bool| {
                whole
                    .chain
                    .iter()
                    .position(|link| link.offset().is_some_and(joins))
            };
            place(&|offset| offset == shown).or_else(|| place(&|offset| offset >= shown))
        });
        let Some(at) = at else {
            return Err("Earlier messages can't be joined to the ones shown".into());
        };
        let marked = whole.chain[..at]
            .iter()
            .rev()
            .take(marks)
            .take_while(|link| link.offset().is_none())
            .count();
        whole.subagent_dir.clone_from(&self.subagent_dir);
        let at = at - marked;
        // The rows handed over keep the markers they came with. A message
        // that only all of the transcript places among them has none.
        let lost = |links: &[Link]| {
            links.iter().fold((0, 0), |lost, link| match link {
                Link::Gap(gap) => (lost.0 + gap.damaged, lost.1 + gap.oversized),
                Link::Record(..) => lost,
            })
        };
        let (found, seen) = (lost(&whole.chain[at..]), lost(shown));
        whole.unplaced.damaged += found.0.saturating_sub(seen.0);
        whole.unplaced.oversized += found.1.saturating_sub(seen.1);
        Ok((whole, at))
    }

    /// Whether the record at `offset` is about a tool call made before the
    /// indexed end, or of a message that can have begun there.
    fn reaches_before_ending(&self, offset: u64, frame: &Value) -> bool {
        let Some(ending) = &self.ending else {
            return false;
        };
        let missing = |id: &str| !id.is_empty() && !ending.calls.contains(id);
        let first = ending.first_message.as_deref();
        let blocks = || frame["message"]["content"].as_array().into_iter().flatten();
        first.is_some_and(|first| frame["message"]["id"] == first)
            || missing(string(frame, "sourceToolUseID"))
            || blocks()
                .any(|block| missing(string(block, "tool_use_id")))
            // A result whose call isn't on its own branch: another branch in
            // the indexed end can have a call of the same ID.
            || blocks()
                .filter(|block| string(block, "type") == "tool_result")
                .count()
                > self.result_calls.get(&offset).map_or(0, Vec::len)
            // The same for a skill's instructions, which load into their call.
            || (model_only(frame)
                && frame["sourceToolUseID"].is_string()
                && matches!(
                    injected(&frame["message"]["content"]),
                    Injected::Skill { .. }
                )
                && !self.result_calls.get(&offset).is_some_and(|calls| {
                    calls.iter().any(|(block, _)| *block == SKILL_INSTRUCTIONS)
                }))
            || recorded_notification(frame).is_some_and(|content| {
                notification_heads(&content).iter().any(|head| {
                    notification_field(head, "tool-use-id").is_some_and(|id| missing(&id))
                })
            })
    }

    /// Indexes the transcript from the first record that starts at `from` or
    /// after it. `ending` says the caller wants only what follows `from`.
    #[allow(clippy::too_many_arguments)]
    fn index_from(
        mut file: File,
        id: &str,
        tool_bytes_limit: usize,
        tool_count_limit: usize,
        mut stops: Vec<StopReceipt>,
        stopped_by_updates: &HashSet<String>,
        from: u64,
        through: Option<u64>,
        ending: bool,
    ) -> Result<Self, Unindexed> {
        #[cfg(test)]
        if history_scan::READS.get() == history_scan::Reads::Both {
            use history_scan::{READS, Reads, assert_same};
            let version = |file: &File| {
                file.metadata()
                    .and_then(|now| Ok((now.len(), now.modified()?)))
            };
            let index = |reads| {
                READS.set(reads);
                let index = Self::index_from(
                    file.try_clone().expect("a file open in a test"),
                    id,
                    tool_bytes_limit,
                    tool_count_limit,
                    stops.clone(),
                    stopped_by_updates,
                    from,
                    through,
                    ending,
                );
                READS.set(Reads::Both);
                index
            };
            let before = version(&file).ok();
            let (kept, whole) = (index(Reads::Kept), index(Reads::Whole));
            // Another thread of the test may write to it meanwhile.
            if before.is_some() && before == version(&file).ok() {
                assert_eq!(kept.is_ok(), whole.is_ok(), "one way of reading fails");
                if let (Ok(kept), Ok(whole)) = (&kept, &whole) {
                    assert_same(kept, whole);
                }
            }
            return kept;
        }
        use std::io::BufRead as _;
        let read_started = SystemTime::now();
        let metadata = file
            .metadata()
            .map_err(|e| super::super::SetupError::Unavailable(e.to_string()))?;
        if through.is_some_and(|end| end > metadata.len()) {
            return Err(super::super::SetupError::Unavailable(
                "Claude transcript changed while rereading its final record".into(),
            )
            .into());
        }
        let end = through.unwrap_or(metadata.len());
        // A record that starts at `from` is whole if the byte before it ends
        // the previous one.
        let before = from.saturating_sub(1).min(end);
        file.seek(SeekFrom::Start(before))
            .map_err(|e| super::super::SetupError::Unavailable(e.to_string()))?;
        let mut reader = std::io::BufReader::new((&mut file).take(end - before));
        let mut nodes = HashMap::<String, HistoryNode>::new();
        let mut parents = std::collections::HashSet::new();
        // Where each message began, and how many blocks of it were read.
        let mut message_offsets = HashMap::<String, (u64, usize)>::new();
        let mut first_message = None;
        let mut retracted = std::collections::HashSet::<String>::new();
        let mut queued_sources = HashMap::<String, String>::new();
        let mut task_notices = Vec::new();
        let mut user_prompts = HashSet::new();
        let mut turn_starts = HashMap::new();
        let mut node_plan_calls: HashMap<String, Vec<usize>> = HashMap::new();
        let mut provider_stops = HashMap::new();
        let mut refused_results = HashSet::new();
        let mut main_message: Option<String> = None;
        let mut position = before;
        if from > 0 {
            position += reader
                .skip_until(b'\n')
                .map_err(|e| super::super::SetupError::Unavailable(e.to_string()))?
                as u64;
        }
        let mut line = Vec::new();
        let mut tool_ref_bytes = 0_usize;
        let mut tool_ref_count = 0_usize;
        let mut skipped = Vec::<Skipped>::new();
        let mut tail = None;
        while position < end {
            line.clear();
            let count = std::io::Read::by_ref(&mut reader)
                .take(MAX_PAYLOAD as u64 + 1)
                .read_until(b'\n', &mut line)
                .map_err(|e| super::super::SetupError::Unavailable(e.to_string()))?;
            if count == 0 {
                break;
            }
            if count > MAX_PAYLOAD {
                // An oversized record is a tool's output or an attachment;
                // skip the rest of it and keep the conversation readable.
                let mut record = skipped_record(&line, position as usize, true);
                let mut length = count as u64;
                if record.kind.as_deref() == Some("user")
                    && record.shown()
                    && record.parent.as_ref().and_then(Option::as_ref).is_some()
                    && oversized_result::has_header(&line)
                {
                    let (result, remaining) = oversized_result::read(&line, &mut reader, id)
                        .map_err(|e| super::super::SetupError::Unavailable(e.to_string()))?;
                    if let Some(result) = result {
                        record.uuid = Some(result.carrier);
                        record.parent = Some(Some(result.parent));
                        record.oversized_tool_result = Some(result.tool);
                    }
                    length += remaining;
                } else {
                    while line.last() != Some(&b'\n') {
                        line.clear();
                        let more = std::io::Read::by_ref(&mut reader)
                            .take(MAX_PAYLOAD as u64)
                            .read_until(b'\n', &mut line)
                            .map_err(|e| super::super::SetupError::Unavailable(e.to_string()))?;
                        if more == 0 {
                            break;
                        }
                        length += more as u64;
                    }
                }
                skipped.push(record);
                position += length;
                continue;
            }
            let mut record_offset = position;
            position += count as u64;
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let (value, count) = match history_scan::record(&line) {
                Ok(value) => (value, count),
                Err(_) => {
                    if line.last() != Some(&b'\n') && through.is_none() {
                        tail = Some((
                            skipped_record(&line, record_offset as usize, false),
                            position,
                        ));
                        break;
                    }
                    // A record a crash cut short holds nothing that can be
                    // shown. Claude Code appends its next record to the same
                    // line, and that one is whole.
                    let trailing = trailing_record(&line);
                    let end = trailing.as_ref().map_or(line.len(), |(start, _)| *start);
                    skipped.push(skipped_record(&line[..end], record_offset as usize, false));
                    let Some((start, value)) = trailing else {
                        continue;
                    };
                    record_offset += start as u64;
                    (value, count - start)
                }
            };
            if value["sessionId"].as_str().is_some_and(|value| value != id) {
                return Err("Claude transcript contains another session identity".into());
            }
            let main = value["isSidechain"].as_bool() != Some(true)
                && value["teamName"].as_str().is_none_or(str::is_empty);
            let top_level = main && string(&value, "parent_tool_use_id").is_empty();
            let recorded_notice = recorded_notification(&value).is_some();
            let task_notice = recorded_notice
                || (string(&value, "type") == "system"
                    && matches!(
                        string(&value, "subtype"),
                        "task_started" | "task_progress" | "task_notification" | "task_updated"
                    ));
            let user_prompt = main && !task_notice && actual_user_prompt(&value);
            if user_prompt {
                user_prompts.insert(record_offset);
            }
            if main && task_notice {
                if task_notices.len() >= 200_000 {
                    return Err(Unindexed::Full(position));
                }
                task_notices.push((record_offset, count as u64, 0));
            }
            for field in ["supersedes", "retracted_message_uuids"] {
                if let Some(ids) = value[field].as_array() {
                    retracted.extend(ids.iter().filter_map(Value::as_str).map(str::to_owned));
                }
            }
            if !matches!(
                string(&value, "type"),
                "user" | "assistant" | "progress" | "system" | "attachment"
            ) {
                continue;
            }
            let Some(uuid) = value["uuid"].as_str() else {
                continue;
            };
            let mut asks = (main && opens_turn(&value)).then(|| {
                turn_starts.insert(uuid.to_owned(), record_offset);
                user_prompt
                    && !delivered_by_cagents(&value["message"]["content"])
                    && crate::chat::schedule::Fired::of_id(uuid).is_none()
            });
            let mut tool_result_carrier = false;
            let mut turn_boundary = top_level && user_prompt;
            if top_level && value["type"] == "user" {
                let content = &value["message"]["content"];
                let results = content.as_array().filter(|blocks| {
                    !blocks.is_empty() && blocks.iter().all(|block| block["type"] == "tool_result")
                });
                tool_result_carrier = results.is_some();
                if stop_record(&value["message"]) {
                    provider_stops.insert(record_offset, uuid.to_owned());
                    turn_boundary = true;
                    asks = Some(false);
                } else if !stops.is_empty()
                    && results
                        .is_some_and(|blocks| blocks.iter().all(|block| block["is_error"] == true))
                {
                    refused_results.insert(record_offset);
                }
                turn_boundary |= value["turnOrigin"] == "scheduled";
            }
            if nodes.len() >= 200_000 {
                return Err(Unindexed::Full(position));
            }
            let message = matches!(string(&value, "type"), "user" | "assistant");
            // Legacy messages omitted parentUuid and followed file order.
            // An explicit null is a branch root, never an omitted link. A
            // rewritten legacy carrier keeps its already established parent.
            let parent = match value.get("parentUuid") {
                Some(parent) => parent.as_str().map(str::to_owned),
                None if main && message => nodes.get(uuid).map_or_else(
                    || main_message.clone().filter(|parent| parent != uuid),
                    |node| node.parent.clone(),
                ),
                None => None,
            };
            if let Some(parent) = &parent {
                parents.insert(parent.clone());
            }
            // A manual compaction's output repeats the summary shown above it.
            let queued_peer = top_level && has_queued_peer_delivery(&value);
            let queued_reader = top_level && crate::agent::claude::queued_prompt(&value).is_some();
            let queued_notice = top_level
                && value["type"] == "attachment"
                && (recorded_notice || queued_peer || queued_reader);
            let visible = queued_notice
                || (message
                    && (!model_only(&value)
                        || saved_context_shown(&value)
                        || schedule::recorded_run(&value))
                    && main
                    && value["repeatsCompactSummary"].as_bool() != Some(true));
            let queued_source = if queued_peer {
                queued_peer_source(&value)
            } else if queued_reader {
                queued_reader_source(&value)
            } else {
                None
            };
            if let Some(source) = queued_source {
                queued_sources.insert(uuid.into(), source.into());
            } else {
                queued_sources.remove(uuid);
            }
            // A rewritten record keeps what it first said: where it was, the
            // parent it had, and the boundary it was.
            let previous = nodes.get_mut(uuid);
            let first_order = previous
                .as_ref()
                .map_or(record_offset as usize, |node| node.first_order);
            let first_parent = previous.as_ref().and_then(|node| {
                node.first_parent
                    .clone()
                    .or_else(|| (node.parent != parent).then(|| node.parent.clone()))
            });
            let compaction = previous
                .and_then(|node| node.compaction.take())
                .or_else(|| {
                    (parent.is_none()
                        && string(&value, "type") == "system"
                        && string(&value, "subtype") == "compact_boundary")
                        .then(|| Compaction {
                            logical_parent: value["logicalParentUuid"].as_str().map(str::to_owned),
                            preceding: main_message.clone(),
                        })
                });
            if message && main {
                main_message = Some(uuid.to_owned());
            }
            let compact_record = if !visible {
                None
            } else if value["isCompactSummary"].as_bool() == Some(true) {
                Some(CompactRecord::Summary)
            } else {
                value["message"]["content"]
                    .as_str()
                    .and_then(slash_command_prompt)
                    .is_some_and(|command| {
                        command
                            .split_once(' ')
                            .map_or(command.as_str(), |(name, _)| name)
                            == "/compact"
                    })
                    .then_some(CompactRecord::Command)
            };
            if first_message.is_none() && main && value["type"] == "assistant" {
                first_message = value["message"]["id"].as_str().map(str::to_owned);
            }
            let message_id = value["message"]["id"].as_str().unwrap_or(uuid);
            let (message_start, read) = message_offsets
                .get(message_id)
                .copied()
                .unwrap_or((record_offset, 0));
            let base = nodes.get(uuid).map_or(read, |node| node.range.2);
            message_offsets.insert(
                message_id.into(),
                (
                    message_start,
                    base + value["message"]["content"].as_array().map_or(1, Vec::len),
                ),
            );
            let range = (record_offset, count as u64, base);
            let order = record_offset as usize;
            // Rewritten UUID carriers replace their index entry. Charge the
            // references actually retained, not all prior serialized carriers.
            if let Some(previous) = nodes.get(uuid) {
                tool_ref_count -= previous.tool_refs.len();
                tool_ref_bytes -=
                    history_branches::details_bytes(&previous.agents, &previous.result);
                tool_ref_bytes -= previous
                    .tool_refs
                    .iter()
                    .map(|(id, _, _)| id.len() + 64)
                    .sum::<usize>();
            }
            let mut tool_refs = Vec::new();
            let mut plan_blocks = Vec::new();
            if message
                && main
                && let Some(blocks) = value["message"]["content"].as_array()
            {
                for (index, block) in blocks.iter().enumerate() {
                    let result = string(block, "type") == "tool_result";
                    let tool = if result {
                        block["tool_use_id"].as_str()
                    } else if visible
                        && matches!(string(block, "type"), "tool_use" | "server_tool_use")
                    {
                        block["id"].as_str()
                    } else {
                        None
                    };
                    if let Some(tool) = tool {
                        tool_ref_bytes = tool_ref_bytes.saturating_add(tool.len() + 64);
                        tool_ref_count += 1;
                        if tool_ref_bytes > tool_bytes_limit || tool_ref_count > tool_count_limit {
                            return Err(Unindexed::Full(position));
                        }
                        tool_refs.push((tool.to_owned(), index, result));
                        if visible
                            && top_level
                            && !result
                            && string(block, "type") == "tool_use"
                            && is_plan_tool(string(block, "name"))
                        {
                            plan_blocks.push(index);
                        }
                    }
                }
            }
            if plan_blocks.is_empty() {
                node_plan_calls.remove(uuid);
            } else {
                node_plan_calls.insert(uuid.into(), plan_blocks);
            }
            // A skill's instructions need their call, as a result does.
            if visible
                && main
                && model_only(&value)
                && let Some(call) = value["sourceToolUseID"].as_str()
                && matches!(
                    injected(&value["message"]["content"]),
                    Injected::Skill { .. }
                )
            {
                tool_ref_bytes = tool_ref_bytes.saturating_add(call.len() + 64);
                tool_ref_count += 1;
                if tool_ref_bytes > tool_bytes_limit || tool_ref_count > tool_count_limit {
                    return Err(Unindexed::Full(position));
                }
                tool_refs.push((call.to_owned(), SKILL_INSTRUCTIONS, true));
            }

            let (mut agents, result) = if message && main {
                history_branches::details(&value)
            } else {
                Default::default()
            };
            if !visible {
                agents.clear();
            }
            tool_ref_bytes =
                tool_ref_bytes.saturating_add(history_branches::details_bytes(&agents, &result));
            if tool_ref_bytes > tool_bytes_limit {
                return Err(Unindexed::Full(position));
            }
            nodes.insert(
                uuid.into(),
                HistoryNode {
                    parent,
                    main,
                    first_parent,
                    first_order,
                    compaction,
                    compact_record,
                    visible,
                    message,
                    assistant: value["type"] == "assistant",
                    queued_reader: queued_reader
                        && !delivered_by_cagents(&value["attachment"]["prompt"]),
                    task_notice,
                    top_level,
                    turn_boundary,
                    asks,
                    tool_result_carrier,
                    range,
                    message_start,
                    order,
                    tool_refs,
                    agents,
                    result,
                },
            );
        }
        for id in &retracted {
            node_plan_calls.remove(id);
            if let Some(node) = nodes.get_mut(id) {
                node.visible = false;
                node.tool_refs.clear();
                node.agents.clear();
                node.result = Default::default();
            }
        }
        // When a transcript also recorded a matching visible `user` frame,
        // retracted its source, or repeated the same `source_uuid` across
        // multiple attachments, keep only the first surviving one.
        let mut queued_sources: Vec<(usize, String, String)> = queued_sources
            .into_iter()
            .filter_map(|(attachment_uuid, source_uuid)| {
                let order = nodes.get(&attachment_uuid)?.order;
                Some((order, attachment_uuid, source_uuid))
            })
            .collect();
        queued_sources.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        // The attachment showing each source's message.
        let mut shown_sources = HashMap::new();
        for (_, attachment_uuid, source_uuid) in queued_sources {
            let duplicate_of_message = retracted.contains(&source_uuid)
                || nodes
                    .get(&source_uuid)
                    .is_some_and(|node| node.visible && node.message);
            if let Some(node) = nodes.get_mut(&attachment_uuid)
                && !node.message
                && node.visible
            {
                if duplicate_of_message || shown_sources.contains_key(&source_uuid) {
                    node.visible = false;
                } else {
                    shown_sources.insert(source_uuid, attachment_uuid);
                }
            }
        }
        // A stop is anchored to messages by the UUIDs they had live, which
        // for one Claude Code queued is its source's.
        for anchor in stops.iter_mut().flat_map(|stop| &mut stop.anchors) {
            if let Some(attachment) = shown_sources.get(anchor) {
                anchor.clone_from(attachment);
            }
        }
        let mut leaf: Option<&str> = None;
        let mut fallback: Option<&str> = None;
        for terminal in nodes.keys().filter(|key| !parents.contains(*key)) {
            let mut current = Some(terminal.as_str());
            let mut seen = std::collections::HashSet::new();
            while let Some(id) = current {
                if !seen.insert(id) {
                    break;
                }
                let Some(node) = nodes.get(id) else {
                    break;
                };
                if node.message {
                    if fallback.is_none_or(|leaf| nodes[leaf].order < node.order) {
                        fallback = Some(id);
                    }
                    if node.visible && leaf.is_none_or(|leaf| nodes[leaf].order < node.order) {
                        leaf = Some(id);
                    }
                    break;
                }
                current = node.parent.as_deref();
            }
        }
        leaf = leaf.or(fallback);
        // A skipped record whose later copy was read lost nothing.
        skipped.retain_mut(|record| {
            let Some(uuid) = &record.uuid else {
                return true;
            };
            if retracted.contains(uuid) {
                record.oversized_tool_result = None;
            }
            !nodes.contains_key(uuid)
        });
        // The main conversation's messages in file order, to find the one a
        // skipped record followed when its parent could not be read.
        let written = if skipped.is_empty() {
            Vec::new()
        } else {
            let mut written = nodes
                .iter()
                .filter(|(_, node)| node.message && node.main)
                .map(|(id, node)| (node.first_order, id.as_str()))
                .collect::<Vec<_>>();
            written.sort_unstable();
            written
        };
        let preceding = |at: usize, seen: &HashSet<&str>| {
            written[..written.partition_point(|(order, _)| *order < at)]
                .iter()
                .rev()
                .map(|(_, id)| *id)
                .find(|id| !seen.contains(id))
        };
        let mut crossed = vec![false; skipped.len()];
        let mut chain = Vec::new();

        let mut seen = std::collections::HashSet::new();
        let mut compacted = false;
        let mut newer_record = None;
        while let Some(id) = leaf {
            if !seen.insert(id) {
                // Turns already found before a compaction boundary that led
                // back into them stay readable; only the current chain
                // looping on itself is malformed.
                if compacted {
                    break;
                }
                return Err("Claude transcript contains a cyclic parent chain".into());
            }
            let Some(node) = nodes.get(id) else {
                break;
            };
            if node.visible {
                // The chain is built newest first: put a summary after the
                // `/compact` recorded just after it, where the user saw it.
                let position = if node.compact_record == Some(CompactRecord::Summary)
                    && newer_record == Some(CompactRecord::Command)
                {
                    chain.len() - 1
                } else {
                    chain.len()
                };
                let (offset, len, base) = node.range;
                // Gaps hold no tools, so the tools list counts from its end.
                chain.insert(position, Link::Record(offset, len, base));
                newer_record = node.compact_record;
            }
            leaf = match node.parent.as_deref() {
                // The parent was skipped. The conversation goes on across it,
                // and any skipped records it followed, from where they did,
                // rather than ending there and hiding everything earlier.
                Some(parent) if !nodes.contains_key(parent) && !skipped.is_empty() => {
                    let mut gap = Gap::default();
                    let mut missing = parent;
                    let mut before = node.first_order;
                    let next = loop {
                        let Some(index) =
                            skipped_parent(&skipped, &crossed, &written, missing, before)
                        else {
                            break None;
                        };
                        crossed[index] = true;
                        let record = &skipped[index];
                        if record.shown() {
                            gap.add(record);
                            gap.at = record.at as u64;
                        }
                        if record.compaction() {
                            compacted = true;
                            break record
                                .logical_parent
                                .as_deref()
                                .filter(|previous| {
                                    nodes
                                        .get(*previous)
                                        .is_some_and(|previous| previous.first_order < record.at)
                                })
                                .or_else(|| preceding(record.at, &seen));
                        }
                        match &record.parent {
                            Some(Some(parent)) if nodes.contains_key(parent) => {
                                break Some(parent.as_str());
                            }
                            Some(Some(parent)) => {
                                missing = parent;
                                before = record.at;
                            }
                            Some(None) => break None,
                            // Cut before it named its parent: it followed the
                            // message written before it.
                            None => break preceding(record.at, &seen),
                        }
                    };
                    if !gap.is_empty() {
                        chain.push(Link::Gap(gap));
                        newer_record = None;
                    }
                    next
                }
                Some(parent) => Some(parent),
                // A compaction boundary has no parent: the turns it summarised
                // continue through its logical parent, when that was recorded
                // before it, and otherwise from the message that preceded it.
                // Messages the compaction kept may already have been read after
                // the summary; the summarised turns continue before them.
                None => node.compaction.as_ref().and_then(|compaction| {
                    compacted = true;
                    // The end alone can't tell where the turns before it are.
                    if ending
                        && from > 0
                        && let Some(parent) = &compaction.logical_parent
                        && !nodes.contains_key(parent)
                    {
                        return None;
                    }
                    let mut previous = compaction
                        .logical_parent
                        .as_deref()
                        .filter(|previous| {
                            nodes
                                .get(*previous)
                                .is_some_and(|previous| previous.first_order < node.first_order)
                        })
                        .or(compaction.preceding.as_deref())?;
                    let mut kept = HashSet::new();
                    while seen.contains(previous) {
                        if !kept.insert(previous) {
                            return None;
                        }
                        let node = nodes.get(previous)?;
                        previous = node.original_parent()?;
                    }
                    Some(previous)
                }),
            };
        }
        chain.reverse();

        // Keep each admitted skipped message at its own file position. Branch
        // records may fall between skipped ancestors from the active chain.
        let mut unplaced = Gap::default();
        let mut gaps = Vec::new();
        let mut parents = history_branches::Parents::new(&nodes, &skipped, &written);
        let tail = tail.as_ref().map(|(record, end)| {
            let end = *end;
            let visible = record.shown()
                && record
                    .parent
                    .as_ref()
                    .and_then(Option::as_ref)
                    .is_none_or(|parent| parents.resolve(parent, record.at).is_some());
            let mut tail = PendingTail {
                at: record.at as u64,
                end,
                after: None,
                message: record
                    .message_id
                    .as_ref()
                    .and_then(|id| Some((id.clone(), message_offsets.get(id)?.1))),
                visible,
                shown: false,
                retry_at: None,
                retry_delay: TRANSCRIPT_WRITE_GRACE,
            };
            let now = Instant::now();
            if file.metadata().is_ok_and(|metadata| metadata.len() != end) {
                tail.retry_at = Some(now);
            } else if old_unterminated_tail(&file, end, read_started) {
                tail.shown = visible;
                tail.retry_with_backoff();
            } else {
                tail.retry_at = Some(now + TRANSCRIPT_WRITE_GRACE);
            }
            tail
        });
        for (record, crossed) in skipped
            .iter()
            .zip(&crossed)
            .filter(|(record, _)| record.shown())
        {
            if !crossed {
                match &record.parent {
                    Some(Some(parent)) if parents.resolve(parent, record.at).is_none() => continue,
                    Some(_) => {}
                    None => {
                        unplaced.add(record);
                        continue;
                    }
                }
            }
            let mut gap = Gap {
                at: record.at as u64,
                ..Gap::default()
            };
            gap.add(record);
            gaps.push(gap);
        }
        let history_branches::Index {
            chain: records,
            result_calls,
            unavailable_results,
            tool_identities,
            ambiguous,
        } = history_branches::index(&nodes, &seen, &mut parents)
            .map_err(super::super::SetupError::Invalid)?;
        gaps.sort_unstable_by_key(|gap| gap.at);
        let mut gaps = gaps.into_iter().peekable();
        let mut chain = Vec::with_capacity(records.len() + gaps.len());
        let append_gap = |chain: &mut Vec<Link>, gap: Gap| {
            if let Some(Link::Gap(previous)) = chain.last_mut() {
                previous.damaged += gap.damaged;
                previous.oversized += gap.oversized;
            } else {
                chain.push(Link::Gap(gap));
            }
        };
        for (offset, len, base) in records {
            while gaps.peek().is_some_and(|gap| gap.at < offset) {
                append_gap(&mut chain, gaps.next().unwrap());
            }
            chain.push(Link::Record(offset, len, base));
        }
        for gap in gaps {
            append_gap(&mut chain, gap);
        }
        if from > 0 {
            chain.insert(
                0,
                Link::Gap(Gap {
                    earlier: true,
                    ..Gap::default()
                }),
            );
        }
        let latest_prompt = chain
            .iter()
            .filter_map(Link::offset)
            .filter(|offset| user_prompts.contains(offset))
            .max();
        let steers = index_steers(&nodes, &seen, &chain);
        // Some turns start on a record that is never shown, as a scheduled
        // one's prompt, so the branch is searched rather than its chain.
        let latest_turn = turn_starts
            .iter()
            .filter(|(uuid, _)| seen.contains(uuid.as_str()))
            .map(|(_, offset)| *offset)
            .max();
        let made_way: HashSet<&str> = stops
            .iter()
            .filter(|stop| stop.made_way)
            .map(|stop| stop.id.as_str())
            .collect();
        let stop_notices = provider_stops
            .iter()
            .filter_map(|(offset, uuid)| {
                let notice = if made_way.contains(uuid.as_str()) {
                    chat::CUT_SHORT_NOTICE
                } else if stopped_by_updates.contains(uuid) {
                    chat::STOPPED_BY_UPDATE_NOTICE
                } else {
                    return None;
                };
                Some((*offset, notice))
            })
            .collect();
        let stop_markers =
            index_stop_markers(stops, &nodes, &chain, &provider_stops, &refused_results);
        let stopped_tools =
            index_stopped_tools(&nodes, &stop_markers, &provider_stops, &result_calls);
        // Of the calls made together, only some lead to the newest record, and
        // so do only some of their results. All are the branch's.
        let active_messages: HashSet<u64> = seen
            .iter()
            .filter_map(|uuid| nodes.get(*uuid))
            .filter(|node| node.assistant)
            .map(|node| node.message_start)
            .collect();
        let mut plan_call_sites = HashSet::new();
        for (uuid, blocks) in node_plan_calls {
            if let Some(node) = nodes.get(&uuid)
                && active_messages.contains(&node.message_start)
                && node.visible
                && node.top_level
            {
                for block in blocks {
                    plan_call_sites.insert((node.range.0, block));
                }
            }
        }
        let mut plan_result_records = HashSet::new();
        if !plan_call_sites.is_empty() {
            for (&result_offset, deps) in &result_calls {
                if deps.iter().any(|&(_, (call_offset, _, _, call_block))| {
                    plan_call_sites.contains(&(call_offset, call_block))
                }) {
                    plan_result_records.insert(result_offset);
                }
            }
        }
        let offset = chain.len();
        let mut history = Self {
            file,
            tail,
            recovered_tail: None,
            chain,
            offset,
            session_id: id.into(),
            subagent_dir: None,
            blocked_calls: HashSet::new(),
            ending: None,
            agent_tools: HashMap::new(),
            agent_raw_tools: HashMap::new(),
            agent_ids: HashMap::new(),
            agent_addresses: HashMap::new(),
            agent_labels: HashMap::new(),
            agent_status: HashMap::new(),
            failed_launches: HashMap::new(),
            latest_prompt,
            latest_turn,
            opening_title: None,
            plan_call_sites,
            plan_result_records,
            background_agent_tools: HashSet::new(),
            call_outcomes: HashMap::new(),
            result_calls,
            steers,
            stop_markers,
            stop_notices,
            stopped_tools,
            unavailable_results,
            tool_identities,
            unplaced,
            handed: (0, 0),
        };
        if ending && from > 0 {
            let end = history.tail.as_ref().map_or(end, |tail| tail.at);
            let indexed = end.saturating_sub(from).max(1);
            let links_before = history.chain.len() as f64 * from as f64 / indexed as f64;
            history.ending = Some(Ending {
                end,
                links_before: links_before as usize,
                goes_on: false,
                calls: nodes
                    .values()
                    .flat_map(|node| &node.tool_refs)
                    .filter(|(_, _, result)| !result)
                    .map(|(id, ..)| id.clone())
                    .collect(),
                first_message,
            });
        }
        history.opening_title = if history.ending.is_some() {
            None
        } else if from > 0 {
            history.read_opening_title()
        } else {
            history.find_opening_title(&user_prompts)
        };
        history_branches::index_activity(&mut history, &nodes, &ambiguous, &task_notices)?;
        Ok(history)
    }

    /// The first prompt of a conversation too long to index from its start.
    fn read_opening_title(&mut self) -> Option<crate::chat::OpeningTitle> {
        use std::io::BufRead as _;
        self.file.rewind().ok()?;
        let mut reader = std::io::BufReader::new((&mut self.file).take(OPENING_BYTES));
        let mut line = Vec::new();
        let mut fallback = None;
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line).ok()? == 0 {
                return fallback;
            }
            let Ok(record) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            let main = record["isSidechain"].as_bool() != Some(true)
                && record["teamName"].as_str().is_none_or(str::is_empty);
            if !main
                || record["sessionId"].as_str() != Some(&self.session_id)
                || recorded_notification(&record).is_some()
                || !actual_user_prompt(&record)
            {
                continue;
            }
            if let Some(title) = opening_title(&record) {
                if !title.provisional() {
                    return Some(title);
                }
                fallback.get_or_insert(title);
            }
        }
    }

    /// The earliest readable prompt on this conversation's displayed branch,
    /// including prompts older than the page loaded at startup.
    pub(super) fn find_opening_title(
        &mut self,
        prompts: &HashSet<u64>,
    ) -> Option<crate::chat::OpeningTitle> {
        let mut fallback = None;
        for index in 0..self.chain.len() {
            let Link::Record(offset, len, base) = self.chain[index] else {
                continue;
            };
            if !prompts.contains(&offset) {
                continue;
            }
            let Ok(frame) = self.read_record_for_start(offset, len, base) else {
                continue;
            };
            if let Some(title) = opening_title(&frame) {
                if !title.provisional() {
                    return Some(title);
                }
                fallback.get_or_insert(title);
            }
        }
        fallback
    }

    /// Replays settled top-level plan tool results on the active branch before
    /// `limit` so tasks created before the newest history page survive reopen
    /// and later `TaskUpdate` calls still find them. Uses `result_calls` for
    /// branch-local, rewrite-safe correlation without injecting unsettled
    /// calls from abandoned branches.
    pub(super) fn seed_plan_before(
        &mut self,
        limit: usize,
    ) -> Result<(PlanTasks, SavedPlan), super::super::SetupError> {
        const PLAN_SCAN_BYTES: u64 = 16 * 1024 * 1024;
        const PLAN_RECORD_CHARGE_CAP: u64 = 256 * 1024;
        const MAX_PLAN_RESULT_RECORDS: usize = 1024;
        let plan_call_sites = std::mem::take(&mut self.plan_call_sites);
        let plan_result_records = std::mem::take(&mut self.plan_result_records);
        if plan_result_records.is_empty() || limit == 0 {
            return Ok((PlanTasks::default(), SavedPlan::default()));
        }
        let matching: Vec<(u64, u64, usize)> = self.chain[..limit.min(self.chain.len())]
            .iter()
            .filter_map(|link| match *link {
                Link::Record(offset, len, base) if plan_result_records.contains(&offset) => {
                    Some((offset, len, base))
                }
                _ => None,
            })
            .collect();
        if matching.is_empty() {
            return Ok((PlanTasks::default(), SavedPlan::default()));
        }
        // Keep the newest bounded window of plan results; cap per-record byte
        // charge so one large unrelated multi-block record cannot starve
        // earlier TaskCreate records, and never split a call/result pair since
        // each result resolves its paired call directly through `result_calls`.
        let mut start = matching.len();
        let mut scanned = 0_u64;
        let mut count = 0_usize;
        while start > 0 && count < MAX_PLAN_RESULT_RECORDS {
            let charge = matching[start - 1].1.min(PLAN_RECORD_CHARGE_CAP);
            if scanned.saturating_add(charge) > PLAN_SCAN_BYTES && count > 0 {
                break;
            }
            scanned = scanned.saturating_add(charge);
            count += 1;
            start -= 1;
        }
        let mut tasks = PlanTasks::default();
        let mut plan = SavedPlan::default();
        let mut last_turn = self.latest_turn;
        let mut call_cache: HashMap<u64, Value> = HashMap::new();
        for (offset, len, base) in matching.into_iter().skip(start) {
            if last_turn.take_if(|turn| offset > *turn).is_some() {
                plan.turn_started();
            }
            let Some(deps) = self.result_calls.get(&offset) else {
                continue;
            };
            let plan_deps: Vec<(usize, (u64, u64, usize, usize))> = deps
                .iter()
                .copied()
                .filter(|&(_, (call_offset, _, _, call_block))| {
                    plan_call_sites.contains(&(call_offset, call_block))
                })
                .collect();
            if plan_deps.is_empty() {
                continue;
            }
            let frame = self.read_record_for_start(offset, len, base)?;
            if !string(&frame, "parent_tool_use_id").is_empty() {
                continue;
            }
            let Some(content) = frame["message"]["content"].as_array() else {
                continue;
            };
            let structured = if content.len() == 1 {
                structured_result(&frame)
            } else {
                &Value::Null
            };
            for (result_block, (call_offset, call_len, call_base, call_block)) in plan_deps {
                let Some(block) = content.get(result_block) else {
                    continue;
                };
                if string(block, "type") != "tool_result"
                    || block["is_error"].as_bool() == Some(true)
                {
                    continue;
                }
                if !call_cache.contains_key(&call_offset) {
                    let call_frame =
                        self.read_record_for_start(call_offset, call_len, call_base)?;
                    if call_cache.len() >= 256 {
                        call_cache.clear();
                    }
                    call_cache.insert(call_offset, call_frame);
                }
                let Some(call_frame) = call_cache.get(&call_offset) else {
                    continue;
                };
                if !string(call_frame, "parent_tool_use_id").is_empty() {
                    continue;
                }
                let Some(call_entry) = call_frame["message"]["content"]
                    .as_array()
                    .and_then(|blocks| blocks.get(call_block))
                else {
                    continue;
                };
                let Some(plan_call) =
                    PlanCall::of(string(call_entry, "name"), &call_entry["input"])
                else {
                    continue;
                };
                if let Some(steps) =
                    tasks.apply(plan_call, structured, &content_text(&block["content"]))
                {
                    plan.publish(steps);
                }
            }
        }
        if last_turn.is_some() {
            plan.turn_started();
        }
        Ok((tasks, plan))
    }

    /// Which of the records shown from the chain's place `from` on is the
    /// first of the last turn, `None` where that turn started before them.
    pub(super) fn last_turn_since(&self, from: usize) -> Option<usize> {
        let turn = self.latest_turn?;
        let mut offsets = self.chain[from..].iter().map(Link::offset);
        let first = offsets
            .clone()
            .position(|offset| offset.is_some_and(|offset| offset >= turn));
        (offsets.find_map(|offset| offset)? <= turn)
            .then(|| first.unwrap_or(self.chain.len() - from))
    }
    /// A transcript records what ran, not proof of a process still running.
    /// Keep confirmed terminal outcomes; unresolved runs have ended for the
    /// newly attached process until live frames say
    /// otherwise. Explicit cancellation remains distinct.
    pub(super) fn settle_stopped(&mut self) {
        for tool in self.agent_tools.keys() {
            let status = self
                .agent_status
                .entry(tool.clone())
                .or_insert(ToolStatus::Ended);
            if !status.is_live() {
                continue;
            }
            let stopped = self
                .subagent_dir
                .as_ref()
                .and_then(|dir| {
                    self.agent_ids
                        .get(tool)
                        .filter(|agent| names_a_sidecar(agent))
                        .and_then(|agent| {
                            sidecar_meta(&dir.join(format!("agent-{agent}.meta.json")))
                        })
                })
                .is_some_and(|meta| meta["stoppedByUser"].as_bool() == Some(true));
            *status = if stopped {
                ToolStatus::Stopped
            } else {
                ToolStatus::Ended
            };
        }
    }
    /// The Agent calls Claude Code refused, whose agents never ran.
    ///
    /// Claude Code writes a file for each agent it starts, naming the call,
    /// so where those files are whole a failed call none of them names
    /// started nothing. Where they are gone, only the refusal's own words
    /// tell it from an agent that ran and failed. A stop has no such words,
    /// but a conversation that never had such a file started no agent.
    pub(super) fn refused_launches(&self) -> HashSet<String> {
        if self.failed_launches.is_empty() {
            return HashSet::new();
        }
        let (named, files) = self.sidecar_calls();
        self.failed_launches
            .iter()
            .filter(|(tool, failed)| {
                let raw = self.agent_raw_tools.get(*tool).unwrap_or(tool);
                !named.contains(raw)
                    && match failed {
                        FailedLaunch::Refused => true,
                        FailedLaunch::Unclear => files == AgentFiles::Whole,
                        FailedLaunch::Stopped => files != AgentFiles::Partial,
                    }
            })
            .map(|(tool, _)| tool.clone())
            .collect()
    }
    /// The Agent calls this conversation's sidecar files name, and how much
    /// those files can be relied on to name every agent that ran.
    fn sidecar_calls(&self) -> (HashSet<String>, AgentFiles) {
        let mut calls = HashSet::new();
        if self.agent_addresses.is_empty()
            && self.subagent_dir.as_ref().is_some_and(|dir| {
                std::fs::symlink_metadata(dir)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            })
        {
            return (calls, AgentFiles::Never);
        }
        // As [`Self::subagent_frames`], never through a link.
        let entries = self
            .subagent_dir
            .as_ref()
            .filter(|dir| {
                std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.file_type().is_dir())
            })
            .and_then(|dir| std::fs::read_dir(dir).ok());
        let Some(entries) = entries else {
            return (calls, AgentFiles::Partial);
        };
        let mut agents = HashSet::new();
        let mut whole = true;
        for entry in entries {
            let Ok(entry) = entry else {
                whole = false;
                continue;
            };
            let name = entry.file_name();
            let Some(agent) = name
                .to_str()
                .and_then(|name| name.strip_prefix("agent-")?.strip_suffix(".meta.json"))
            else {
                continue;
            };
            let meta = sidecar_meta(&entry.path());
            match meta.as_ref().and_then(|meta| meta["toolUseId"].as_str()) {
                Some(call) => {
                    calls.insert(call.to_owned());
                    agents.insert(agent.to_owned());
                }
                None => whole = false,
            }
        }
        whole &= !agents.is_empty()
            && self
                .agent_addresses
                .values()
                .all(|agent| agents.contains(agent));
        let files = if whole {
            AgentFiles::Whole
        } else {
            AgentFiles::Partial
        };
        (calls, files)
    }
    /// Load only children linked by a tool-use ID in this exact parent session.
    /// A bounded tail keeps reopening a long-running session cheap.
    ///
    /// Each child also carries how the background tasks it started ended, by
    /// the call that launched them, from every notification its tail
    /// recorded, in any of the forms Claude Code records one.
    #[allow(clippy::type_complexity)]
    pub(super) fn subagent_frames(
        &self,
    ) -> Result<
        Vec<(
            String,
            String,
            String,
            Vec<Value>,
            Vec<(String, TaskOutcome)>,
        )>,
        String,
    > {
        use std::io::BufRead as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let Some(dir) = &self.subagent_dir else {
            return Ok(Vec::new());
        };
        match std::fs::symlink_metadata(dir) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Ok(_) => return Ok(Vec::new()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("Cannot inspect Claude subagents: {error}")),
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Ok(Vec::new());
        };
        let mut paths = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("agent-") && name.ends_with(".meta.json"))
            })
            .collect::<Vec<_>>();
        paths.sort_by_key(|path| {
            std::cmp::Reverse(
                std::fs::symlink_metadata(path)
                    .ok()
                    .and_then(|meta| meta.modified().ok()),
            )
        });
        let mut children = Vec::new();
        for meta_path in paths.into_iter().take(32) {
            let Some(stem) = meta_path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".meta.json"))
            else {
                continue;
            };
            let agent_id = stem.strip_prefix("agent-").unwrap_or("");
            if !names_a_sidecar(agent_id) {
                continue;
            }
            let Some(meta) = sidecar_meta(&meta_path) else {
                continue;
            };
            let Some(raw_parent) = meta["toolUseId"].as_str() else {
                continue;
            };
            let parent = if !self.agent_raw_tools.contains_key(raw_parent) {
                self.agent_tools
                    .get_key_value(raw_parent)
                    .map(|(tool, _)| tool.as_str())
            } else {
                let mut scoped = self
                    .agent_ids
                    .iter()
                    .filter(|(tool, agent)| {
                        agent.as_str() == agent_id
                            && self
                                .agent_raw_tools
                                .get(*tool)
                                .map_or(tool.as_str(), String::as_str)
                                == raw_parent
                    })
                    .map(|(tool, _)| tool.as_str());
                let first = scoped.next();
                if scoped.next().is_none() { first } else { None }
            };
            let Some(parent) = parent else {
                continue;
            };
            let path = dir.join(format!("{stem}.jsonl"));
            let Ok(mut file) = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
            else {
                continue;
            };
            let Ok(info) = file.metadata() else { continue };
            if !info.is_file() {
                continue;
            }
            let offset = info.len().saturating_sub(256 * 1024);
            if file.seek(SeekFrom::Start(offset)).is_err() {
                continue;
            }
            let mut reader = std::io::BufReader::new(file);
            let mut line = Vec::new();
            if offset > 0 && reader.read_until(b'\n', &mut line).is_err() {
                continue;
            }
            let mut frames = VecDeque::new();
            let mut outcomes = Vec::new();
            let mut retained_bytes = 0;
            let mut user_uuids = HashSet::new();
            let mut sidecar_retracted = HashSet::new();
            loop {
                line.clear();
                let Ok(count) = reader
                    .by_ref()
                    .take(MAX_PAYLOAD as u64 + 1)
                    .read_until(b'\n', &mut line)
                else {
                    break;
                };
                if count == 0 {
                    break;
                }
                if count > MAX_PAYLOAD {
                    break;
                }
                let large = count > 48 * 1024;
                if large
                    && !line
                        .windows(NOTIFICATION_OPEN.len())
                        .any(|window| window == NOTIFICATION_OPEN.as_bytes())
                {
                    continue;
                }
                let Ok(mut frame) = serde_json::from_slice::<Value>(&line) else {
                    continue;
                };
                if frame["sessionId"].as_str() != Some(&self.session_id)
                    || frame["agentId"].as_str().is_some_and(|id| id != agent_id)
                {
                    continue;
                }
                for field in ["supersedes", "retracted_message_uuids"] {
                    if let Some(ids) = frame[field].as_array() {
                        sidecar_retracted
                            .extend(ids.iter().filter_map(Value::as_str).map(str::to_owned));
                    }
                }
                if let Some(content) = recorded_notification(&frame) {
                    outcomes.extend(
                        notified_calls(&content)
                            .into_iter()
                            .map(|(tool, outcome)| (tool, outcome.recorded())),
                    );
                }
                if large
                    || frame["agentId"].as_str() != Some(agent_id)
                    || frame["isSidechain"].as_bool() != Some(true)
                {
                    continue;
                }
                let mut source_uuid = None;
                match string(&frame, "type") {
                    "user" => {
                        if !model_only(&frame)
                            && let Some(uuid) = frame["uuid"].as_str()
                        {
                            user_uuids.insert(uuid.to_owned());
                        }
                    }
                    "assistant" => {}
                    "attachment" => {
                        source_uuid = queued_peer_source(&frame).map(str::to_owned);
                        if !promote_queued_peer_attachment(&mut frame) {
                            continue;
                        }
                    }
                    _ => continue,
                }
                retained_bytes += count;
                frames.push_back((frame, count, source_uuid));
                while frames.len() > 64 || retained_bytes > 48 * 1024 {
                    if let Some((_, bytes, _)) = frames.pop_front() {
                        retained_bytes -= bytes;
                    }
                }
            }
            let indexed = self.agent_labels.get(parent);
            let description = Some(string(&meta, "description"))
                .filter(|description| !description.trim().is_empty())
                .or(indexed.map(|label| label.description.as_str()))
                .unwrap_or_default();
            let mut seen_peer_sources = HashSet::new();
            children.push((
                parent.to_owned(),
                agent_label(
                    indexed.map_or("", |label| label.kind.as_str()),
                    description,
                    string(&meta, "agentType"),
                )
                .into(),
                description.into(),
                frames
                    .into_iter()
                    .filter(|(frame, _, source)| {
                        let retracted_carrier = frame["uuid"]
                            .as_str()
                            .is_some_and(|id| sidecar_retracted.contains(id));
                        if retracted_carrier {
                            return false;
                        }
                        match source {
                            Some(id) => {
                                !user_uuids.contains(id)
                                    && !sidecar_retracted.contains(id)
                                    && seen_peer_sources.insert(id.clone())
                            }
                            None => true,
                        }
                    })
                    .map(|(frame, _, _)| frame)
                    .collect(),
                outcomes,
            ));
        }
        Ok(children)
    }
    pub(super) fn read_record_for_start(
        &mut self,
        offset: u64,
        len: u64,
        base: usize,
    ) -> Result<Value, super::super::SetupError> {
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|e| super::super::SetupError::Unavailable(e.to_string()))?;
        let mut bytes = vec![0; len as usize];
        self.file
            .read_exact(&mut bytes)
            .map_err(|e| super::super::SetupError::Unavailable(e.to_string()))?;
        let mut frame: Value = serde_json::from_slice(&bytes).map_err(|e| {
            super::super::SetupError::Unavailable(format!(
                "Claude history changed while reading: {e}"
            ))
        })?;
        // The provider can rewrite this inode after indexing. Revalidate the
        // record being published, including off-page tool-call dependencies.
        // A mismatch here invalidates this read, not the immutable launch:
        // another attempt can reindex the repaired or newly settled file.
        if frame["sessionId"]
            .as_str()
            .is_some_and(|id| id != self.session_id)
        {
            return Err(super::super::SetupError::Unavailable(
                "Claude history changed session identity while reading".into(),
            ));
        }
        let object = frame.as_object_mut().ok_or_else(|| {
            super::super::SetupError::Unavailable("Claude history message is not an object".into())
        })?;
        object.insert("_cagents_block_base".into(), json!(base));
        object.remove("supersedes");
        Ok(frame)
    }

    pub(super) fn refresh_tail(
        &mut self,
        saved_root: Option<&Path>,
        step: &mut Step,
        append: &mut super::super::HistoryAppend,
    ) -> Result<Option<HistoryRecord>, super::super::SetupError> {
        use super::super::SetupError;
        use std::io::BufRead as _;

        let Some(tail) = &mut self.tail else {
            return Ok(None);
        };
        let unavailable = |error: std::io::Error| SetupError::Unavailable(error.to_string());
        let retry_at = tail.retry_at.take();
        let read_started = SystemTime::now();
        let len = self.file.metadata().map_err(unavailable)?.len();
        let mut line = Vec::new();
        if len != tail.end && len > tail.at {
            self.file
                .seek(SeekFrom::Start(tail.at))
                .map_err(unavailable)?;
            std::io::BufReader::new(&mut self.file)
                .take(MAX_PAYLOAD as u64 + 1)
                .read_until(b'\n', &mut line)
                .map_err(unavailable)?;
        }
        let recovered_at = if line.is_empty() || line.len() > MAX_PAYLOAD {
            None
        } else if serde_json::from_slice::<Value>(&line).is_ok_and(|value| value.is_object()) {
            Some(tail.at)
        } else if line.last() == Some(&b'\n') {
            trailing_record(&line).map(|(at, _)| tail.at + at as u64)
        } else {
            None
        };
        if recovered_at.is_none() && len > tail.at {
            if !line.is_empty() {
                tail.end = tail.at + line.len() as u64;
                tail.retry_delay = TRANSCRIPT_WRITE_GRACE;
            }
            let damaged = line.len() > MAX_PAYLOAD || line.last() == Some(&b'\n');
            if tail.visible
                && !tail.shown
                && (damaged || old_unterminated_tail(&self.file, tail.end, read_started))
            {
                append.items.push(tail.item());
                tail.shown = true;
            }
            if damaged {
                self.tail = None;
            } else if tail.visible && !tail.shown {
                let now = Instant::now();
                tail.retry_at = Some(
                    retry_at
                        .filter(|at| line.is_empty() && *at > now)
                        .unwrap_or(now + TRANSCRIPT_WRITE_GRACE),
                );
            } else if let Some(at) = retry_at.filter(|at| *at > Instant::now()) {
                tail.retry_at = Some(at);
            } else {
                tail.retry_with_backoff();
            }
            return Ok(None);
        }

        let record = if let Some(recovered_at) = recovered_at {
            // Use the normal index for this record's block identities and
            // tool dependencies. Stop at this line and leave earlier pages
            // on their original index.
            let mut file = self.file.try_clone().map_err(unavailable)?;
            file.rewind().map_err(unavailable)?;
            let stops = saved_root
                .and_then(|root| stop_markers::load(root, &self.session_id).ok())
                .unwrap_or_default();
            let mut indexed = Self::index_through(
                file,
                &self.session_id,
                32 * 1024 * 1024,
                200_000,
                stops,
                &stopped_by_updates(saved_root),
                Some(tail.at + line.len() as u64),
            )?;
            if let Some(at) = indexed
                .chain
                .iter()
                .position(|link| link.offset() == Some(recovered_at))
            {
                indexed.offset = at + 1;
                indexed.page_for_start()?.pop()
            } else {
                None
            }
        } else {
            None
        };
        if recovered_at.is_some_and(|at| at != tail.at) {
            // Claude can recover after a crash by appending a new record to
            // the broken line. The earlier record is still unreadable.
            if !tail.shown && tail.visible {
                append.items.push(tail.item());
            }
        } else if tail.shown {
            step.events.push(Event::ItemsRemoved {
                ids: vec![tail.item().id],
            });
        }
        self.tail = None;
        Ok(record)
    }

    pub(super) fn page(&mut self) -> Result<Vec<HistoryRecord>, String> {
        self.page_for_start().map_err(|error| error.to_string())
    }
    pub(super) fn page_for_start(
        &mut self,
    ) -> Result<Vec<HistoryRecord>, super::super::SetupError> {
        let mut start = self.offset;
        let mut total = 0;
        let mut charged = HashSet::new();
        // A marker for messages that could not be shown takes no space, so
        // the first record a page holds is counted, not its first link.
        let mut holds_record = false;
        while start > 0 && self.offset - start < 100 {
            let Link::Record(offset, len, _) = self.chain[start - 1] else {
                start -= 1;
                continue;
            };
            let mut records = HashMap::new();
            if !charged.contains(&offset) {
                records.insert(offset, len);
            }
            if let Some(calls) = self.result_calls.get(&offset) {
                for &(_, (call, len, _, _)) in calls {
                    if !charged.contains(&call) {
                        records.entry(call).or_insert(len);
                    }
                }
            }
            let bytes: u64 = records.values().sum();
            // A normal oversized call/result pair remains readable, but a
            // pathological multi-result group cannot hydrate the entire log.
            if bytes > (MAX_PAYLOAD as u64) * 2 {
                return Err(
                    "Claude history tool dependency group exceeds the bounded page limit".into(),
                );
            }
            // Original records and required call dependencies share the page
            // byte budget. One oversized record/dependency group remains
            // loadable under the existing individual MAX_PAYLOAD limit.
            if total + bytes > HISTORY_PAGE && holds_record {
                break;
            }
            total += bytes;
            charged.extend(records.into_keys());
            holds_record = true;
            start -= 1;
        }
        if self.ending.is_some() && start == 0 {
            return Err(BEFORE_ENDING.into());
        }
        let mut result = Vec::new();
        let mut positions = HashMap::new();
        for index in start..self.offset {
            let record = match self.chain[index] {
                Link::Record(offset, len, base) => {
                    positions.insert(offset, result.len());
                    let mut frame = self.read_record_for_start(offset, len, base)?;
                    if self.reaches_before_ending(offset, &frame) {
                        return Err(BEFORE_ENDING.into());
                    }
                    // An attached queued command carrying a task notification,
                    // a peer delivery or the reader's own message reached the
                    // model as a user-role frame.
                    // Enqueues never enter this page.
                    promote_queued_attachment(&mut frame);
                    HistoryRecord {
                        frame,
                        steered: self.steers.contains(&offset),
                        stop_markers: self.stop_markers.get(&offset).cloned().unwrap_or_default(),
                        stop_notice: self.stop_notices.get(&offset).copied(),
                        stopped_tools: self
                            .stopped_tools
                            .get(&offset)
                            .map_or_else(HashSet::new, |blocks| blocks.keys().copied().collect()),
                        unavailable_results: self
                            .unavailable_results
                            .get(&offset)
                            .cloned()
                            .unwrap_or_default(),
                        tool_calls: HashMap::new(),
                        gap: None,
                    }
                }
                Link::Gap(gap) => HistoryRecord {
                    frame: Value::Null,
                    steered: false,
                    stop_markers: Vec::new(),
                    stop_notice: None,
                    stopped_tools: HashSet::new(),
                    unavailable_results: HashSet::new(),
                    tool_calls: HashMap::new(),
                    gap: Some(gap),
                },
            };
            result.push(record);
        }
        let mut dependencies = std::collections::BTreeMap::<
            u64,
            (u64, usize, std::collections::BTreeSet<usize>),
        >::new();
        for offset in self.chain[start..self.offset]
            .iter()
            .filter_map(Link::offset)
        {
            if let Some(calls) = self.result_calls.get(&offset) {
                for &(_, (call, len, base, index)) in calls {
                    dependencies
                        .entry(call)
                        .or_insert_with(|| (len, base, Default::default()))
                        .2
                        .insert(index);
                }
            }
        }
        let mut call_blocks = HashMap::new();
        for (offset, (len, base, indices)) in dependencies {
            let mut original = if positions.contains_key(&offset) {
                None
            } else {
                Some(self.read_record_for_start(offset, len, base)?)
            };
            for index in indices {
                let block = if let Some(position) = positions.get(&offset) {
                    result[*position].frame["message"]["content"]
                        .as_array()
                        .and_then(|blocks| blocks.get(index))
                        .cloned()
                        .ok_or_else(|| {
                            super::super::SetupError::Unavailable(
                                "Claude indexed tool block changed while reading".into(),
                            )
                        })?
                } else {
                    let blocks = original.as_mut().unwrap()["message"]["content"]
                        .as_array_mut()
                        .ok_or_else(|| {
                            super::super::SetupError::Unavailable(
                                "Claude indexed tool call changed while reading".into(),
                            )
                        })?;
                    std::mem::take(blocks.get_mut(index).ok_or_else(|| {
                        super::super::SetupError::Unavailable(
                            "Claude indexed tool block changed while reading".into(),
                        )
                    })?)
                };
                if !matches!(string(&block, "type"), "tool_use" | "server_tool_use") {
                    return Err(super::super::SetupError::Unavailable(
                        "Claude indexed tool call changed while reading".into(),
                    ));
                }
                required(&block, "name").map_err(super::super::SetupError::Unavailable)?;
                call_blocks.insert((offset, index), std::sync::Arc::new(block));
            }
        }
        let mut aliased_calls = HashMap::new();
        for offset in self.chain[start..self.offset]
            .iter()
            .filter_map(Link::offset)
        {
            if let Some(calls) = self.result_calls.get(&offset) {
                let record = &mut result[positions[&offset]];
                for &(result_index, (call, _, _, call_index)) in calls {
                    if result_index == SKILL_INSTRUCTIONS {
                        let mut context = (*call_blocks[&(call, call_index)]).clone();
                        if record.frame["sourceToolUseID"] != context["id"] {
                            return Err(super::super::SetupError::Unavailable(
                                "Claude indexed skill instructions changed while reading".into(),
                            ));
                        }
                        if let Some(identity) = self.tool_identities.get(&(call, call_index)) {
                            context["id"] = json!(identity);
                            record.frame["sourceToolUseID"] = json!(identity);
                        }
                        record.frame[SKILL_CALL] = context;
                        continue;
                    }
                    let block = record.frame["message"]["content"]
                        .as_array()
                        .and_then(|blocks| blocks.get(result_index))
                        .ok_or_else(|| {
                            super::super::SetupError::Unavailable(
                                "Claude indexed tool result changed while reading".into(),
                            )
                        })?;
                    let context = call_blocks[&(call, call_index)].clone();
                    if string(block, "type") != "tool_result"
                        || required(block, "tool_use_id")
                            .map_err(super::super::SetupError::Unavailable)?
                            != required(&context, "id")
                                .map_err(super::super::SetupError::Unavailable)?
                    {
                        return Err(super::super::SetupError::Unavailable(
                            "Claude indexed tool result identity changed while reading".into(),
                        ));
                    }
                    let context =
                        if let Some(identity) = self.tool_identities.get(&(call, call_index)) {
                            aliased_calls
                                .entry((call, call_index))
                                .or_insert_with(|| {
                                    let mut block = (*context).clone();
                                    block["id"] = json!(identity);
                                    std::sync::Arc::new(block)
                                })
                                .clone()
                        } else {
                            context
                        };
                    record.tool_calls.insert(result_index, context);
                }
            }
        }
        for (&offset, &position) in &positions {
            if let Some(blocks) = result[position].frame["message"]["content"].as_array_mut() {
                for (index, block) in blocks.iter_mut().enumerate() {
                    if let Some(identity) = self.tool_identities.get(&(offset, index)) {
                        let field = if string(block, "type") == "tool_result" {
                            "tool_use_id"
                        } else {
                            "id"
                        };
                        block[field] = json!(identity);
                    }
                }
            }
        }
        self.offset = start;
        Ok(result)
    }
}
