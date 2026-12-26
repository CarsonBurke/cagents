//! A provider identity that can be compared with its saved conversation.
use crate::{
    agent::Provider,
    chat::{DeliveryKind, Item, ItemContent, Role, Snapshot, TranscriptPart},
};
use serde::{Deserialize, Serialize};
#[cfg(any(feature = "ui", feature = "host"))]
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read},
    os::unix::fs::{FileExt, OpenOptionsExt},
};

/// How large a Claude transcript is looked through for its turns. It is read
/// a record at a time, so its length costs time rather than memory.
#[cfg(any(feature = "ui", feature = "host"))]
const CLAUDE_HISTORY_BYTES: u64 = 1024 * 1024 * 1024;
/// The longest of its records held.
#[cfg(any(feature = "ui", feature = "host"))]
const CLAUDE_RECORD_BYTES: u64 = 64 * 1024 * 1024;
/// How much of the end of a rollout is read to find its last turns.
#[cfg(any(feature = "ui", feature = "host"))]
const CODEX_TAIL_BYTES: u64 = 4 * 1024 * 1024;

#[cfg(any(feature = "ui", feature = "host"))]
pub(super) fn open_native_history(launch: &crate::chat::Launch) -> Option<(File, u64)> {
    let path = crate::agent::native_history_path(launch)?;
    crate::secure_file::reject_symlink_components(&path).ok()?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    metadata.is_file().then_some((file, metadata.len()))
}

/// The next record of a Claude transcript, with the newline a whole one ends
/// in, or nothing at the end. None for one that can't be read or held.
#[cfg(any(feature = "ui", feature = "host"))]
fn read_record(history: &mut impl BufRead, line: &mut Vec<u8>) -> Option<()> {
    line.clear();
    let read = history
        .by_ref()
        .take(CLAUDE_RECORD_BYTES)
        .read_until(b'\n', line)
        .ok()?;
    (read < CLAUDE_RECORD_BYTES as usize || line.ends_with(b"\n")).then_some(())
}

/// Codex names turns directly. Claude names its root user input, which is
/// stable across the live stream and a reload of the provider's transcript.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumePoint {
    provider: Provider,
    session: String,
    turn: String,
}

/// Shows `found` the whole records at the end of a provider's file of `len`
/// bytes, the latest first, until it returns true.
#[cfg(any(feature = "ui", feature = "host"))]
pub(super) fn latest_records(
    file: &File,
    len: u64,
    found: impl FnMut(&[u8]) -> bool,
) -> Option<()> {
    let start = len.saturating_sub(CODEX_TAIL_BYTES);
    let mut bytes = vec![0; (len - start) as usize];
    file.read_exact_at(&mut bytes, start).ok()?;

    // A writer can be in the middle of appending its next record.
    let end = bytes.iter().rposition(|byte| *byte == b'\n')?;
    let first = if start == 0 {
        0
    } else {
        bytes[..end].iter().position(|byte| *byte == b'\n')? + 1
    };
    bytes[first..end].rsplit(|byte| *byte == b'\n').any(found);
    Some(())
}

impl ResumePoint {
    pub fn capture(provider: Provider, snapshot: &Snapshot) -> Option<Self> {
        let session = snapshot.session_id.as_ref()?;
        let turn = Self::snapshot_turns(provider, snapshot)?.next()?;
        Some(Self {
            provider,
            session: session.clone(),
            turn: turn.to_owned(),
        })
    }

    /// The turn that `item`, a message of the reader's in `snapshot`, began
    /// or was sent into.
    pub fn of_message(provider: Provider, snapshot: &Snapshot, item: &Item) -> Option<Self> {
        Some(Self {
            provider,
            session: snapshot.session_id.clone()?,
            turn: Self::message_id(provider, item)?.to_owned(),
        })
    }

    /// What names the message that `item` is part of, in every process of its
    /// conversation. Codex names the turn it is in.
    pub fn message_id(provider: Provider, item: &Item) -> Option<&str> {
        item.reader_message()
            .then(|| Self::item_turn(provider, item))?
    }

    /// The turn it stands for, as [`Self::message_id`] names it.
    pub fn turn(&self) -> &str {
        &self.turn
    }

    #[cfg(feature = "host")]
    pub(super) fn session(&self) -> &str {
        &self.session
    }

    pub fn matches_launch(&self, launch: &crate::chat::Launch) -> bool {
        self.provider == launch.provider
            && launch.session_id.as_deref() == Some(self.session.as_str())
    }

    /// A confirmation from a current provider publication. Earlier pages and
    /// metadata-only publications may lack both inputs.
    pub fn advanced_in(&self, provider: Provider, snapshot: &Snapshot) -> bool {
        self.provider == provider
            && snapshot.session_id.as_deref() == Some(self.session.as_str())
            && Self::snapshot_turns(provider, snapshot).is_some_and(|turns| self.advanced(turns))
    }

    /// The last turn somebody began: the person, cagents for them, or another
    /// agent. One the provider began by itself is none, as in its own file.
    pub fn last_sent(provider: Provider, snapshot: &Snapshot) -> Option<Self> {
        let session = snapshot.session_id.as_ref()?;
        let turn = Self::snapshot_items(snapshot)?
            .filter(|item| !Self::begun_by_provider(provider, item))
            .find_map(|item| Self::item_turn(provider, item))?;
        Some(Self {
            provider,
            session: session.clone(),
            turn: turn.to_owned(),
        })
    }

    /// Whether another turn than this is the last that somebody began, or the
    /// snapshot is of another conversation. A turn the provider began by
    /// itself since is no such turn. None where the snapshot doesn't tell.
    pub fn followed_in(&self, provider: Provider, snapshot: &Snapshot) -> Option<bool> {
        if self.provider != provider || snapshot.session_id.as_ref()? != &self.session {
            return Some(true);
        }
        Self::snapshot_items(snapshot)?.find_map(|item| {
            let turn = Self::item_turn(provider, item)?;
            if turn == self.turn {
                Some(false)
            } else {
                (!Self::begun_by_provider(provider, item)).then_some(true)
            }
        })
    }

    /// Whether Claude Code began the turn of `item` by itself, such as to
    /// read what its background work came to. What cagents sends there can
    /// read as a notice too, and is told by its words or its ID.
    fn begun_by_provider(provider: Provider, item: &Item) -> bool {
        provider == Provider::Claude
            && matches!(
                &item.content,
                ItemContent::Delivery {
                    kind: DeliveryKind::Report | DeliveryKind::Notice,
                    body,
                    ..
                } if !body.contains(crate::chat::CARRY_ON)
            )
            && Self::item_turn(provider, item)
                .is_none_or(|turn| crate::chat::schedule::Fired::of_id(turn).is_none())
    }

    /// The items of a snapshot that reaches the end, the latest first.
    fn snapshot_items(snapshot: &Snapshot) -> Option<impl Iterator<Item = &Item>> {
        (!snapshot.has_later && !snapshot.history_loading)
            .then(|| snapshot.items.iter().rev().map(|item| &**item))
    }

    fn snapshot_turns(
        provider: Provider,
        snapshot: &Snapshot,
    ) -> Option<impl Iterator<Item = &str>> {
        Self::snapshot_items(snapshot)
            .map(|items| items.filter_map(move |item| Self::item_turn(provider, item)))
    }

    /// The provider turn a user-slot input began. What cagents or another
    /// agent sent there is drawn as a delivery but began a turn all the
    /// same, such as the prompt that carries on a turn an update stopped.
    fn item_turn(provider: Provider, item: &Item) -> Option<&str> {
        if item.role != Role::User
            || !matches!(
                item.content,
                ItemContent::Text {
                    thinking: false,
                    ..
                } | ItemContent::Image { .. }
                    | ItemContent::Delivery { .. }
            )
        {
            return None;
        }
        let id = TranscriptPart::parse(&item.id).map_or(item.id.as_str(), |part| part.item);
        let turn = match provider {
            Provider::Claude => {
                let (input, block) = id.rsplit_once(':')?;
                block.parse::<usize>().ok()?;
                input
            }
            Provider::Codex => {
                // Only the app-server's input item IDs are scoped to a turn.
                let (item, block) = id.rsplit_once("/input/")?;
                block.parse::<usize>().ok()?;
                let (turn, _) = item.split_once('/')?;
                turn
            }
            _ => return None,
        };
        Self::provider_id(turn)
    }

    fn provider_id(id: &str) -> Option<&str> {
        (id.len() == 36 && uuid::Uuid::parse_str(id).is_ok()).then_some(id)
    }

    /// A different ID can be an older publication, or persisted history that
    /// has yet to catch up to the source. Require a later turn in the same
    /// history, with the recorded turn still preceding it.
    fn advanced<'a>(&self, mut newest_first: impl Iterator<Item = &'a str>) -> bool {
        newest_first.next().is_some_and(|id| id != self.turn)
            && newest_first.any(|id| id == self.turn)
    }
}

#[cfg(any(feature = "ui", feature = "host"))]
impl ResumePoint {
    /// Check the provider's own file. A paused pane may still show a frozen
    /// pre-update transcript. Neither this read nor an unavailable file starts
    /// a provider or changes the saved conversation.
    pub fn advanced_on_disk(&self, launch: &crate::chat::Launch) -> bool {
        self.matches_launch(launch) && self.read_history(launch).unwrap_or(false)
    }

    fn read_history(&self, launch: &crate::chat::Launch) -> Option<bool> {
        let (file, len) = open_native_history(launch)?;
        match self.provider {
            Provider::Claude => {
                let history = file.take(len.min(CLAUDE_HISTORY_BYTES));
                self.claude_history_advanced(BufReader::new(history))
            }
            Provider::Codex => self.codex_history_advanced(&file, len),
            _ => None,
        }
    }

    fn claude_history_advanced(&self, history: impl BufRead) -> Option<bool> {
        let mut found_stopped = false;
        Self::new_claude_turns(&self.session, history, |turn| {
            if found_stopped {
                return true;
            }
            found_stopped = turn == self.turn;
            false
        })
    }

    /// Shows `found` each turn of `session`, in the order they first appear,
    /// until it returns true. Returns whether it did.
    fn new_claude_turns(
        session_id: &str,
        mut history: impl BufRead,
        mut found: impl FnMut(&str) -> bool,
    ) -> Option<bool> {
        let mut carriers = HashSet::new();
        let mut turns = HashSet::new();
        let mut line = Vec::new();
        loop {
            read_record(&mut history, &mut line)?;
            // The writer or the read budget may leave a partial record.
            if line.last() != Some(&b'\n') {
                return Some(false);
            }
            let text = std::str::from_utf8(&line).ok()?;
            if !text.contains("\"user\"") {
                continue;
            }
            let row = serde_json::from_str::<serde_json::Value>(text).ok()?;
            let session = row["sessionId"].as_str();
            if row["type"] != "user"
                || session.is_some_and(|id| id != session_id)
                || !crate::agent::claude::root_input(&row)
            {
                continue;
            }
            // Claude can append a new carrier with an old UUID. Starting
            // at byte zero lets us retain first-occurrence order even
            // when the original lies outside the recent tail.
            let carrier = row["uuid"].as_str()?;
            let new_carrier = carriers.insert(carrier.to_owned());
            let turn = row["message"]["id"].as_str().unwrap_or(carrier);
            let Some(turn) = Self::provider_id(turn) else {
                continue;
            };
            let new_turn = turns.insert(turn.to_owned());
            // A legacy record without a session ID can rule out novelty,
            // but only an exact session match can establish advancement.
            if !new_carrier || !new_turn || session.is_none() {
                continue;
            }
            if found(turn) {
                return Some(true);
            }
        }
    }

    /// The last turn the provider's own file holds, where a snapshot doesn't
    /// reach back to its start. None for a file too large to tell from.
    pub fn saved(launch: &crate::chat::Launch) -> Option<Self> {
        let session = launch.session_id.clone()?;
        let (file, len) = open_native_history(launch)?;
        let turn = match launch.provider {
            Provider::Claude if len <= CLAUDE_HISTORY_BYTES => {
                let mut last = None;
                Self::new_claude_turns(&session, BufReader::new(file.take(len)), |turn| {
                    last = Some(turn.to_owned());
                    false
                })?;
                last?
            }
            Provider::Codex => {
                let mut last = None;
                Self::latest_codex_turns(&session, &file, len, |turn| {
                    last = Some(turn.to_owned());
                    true
                })?;
                last?
            }
            _ => return None,
        };
        Some(Self {
            provider: launch.provider,
            session,
            turn,
        })
    }

    /// The turn `turn` of `launch`'s conversation, by the ID a message of it was
    /// sent with.
    #[cfg(feature = "host")]
    pub fn of_turn(launch: &crate::chat::Launch, turn: &str) -> Option<Self> {
        Some(Self {
            provider: launch.provider,
            session: launch.session_id.clone()?,
            turn: Self::provider_id(turn)?.to_owned(),
        })
    }

    /// Whether the provider's own file has this turn, also as a message that
    /// was sent into one already under way. None where the file doesn't tell:
    /// it can't be read, or is too large to look through.
    pub fn is_saved(&self, launch: &crate::chat::Launch) -> Option<bool> {
        if !self.matches_launch(launch) {
            return None;
        }
        let (file, len) = open_native_history(launch)?;
        match self.provider {
            Provider::Claude if len <= CLAUDE_HISTORY_BYTES => {
                self.claude_history_holds(BufReader::new(file.take(len)))
            }
            Provider::Codex => {
                let mut saved = false;
                Self::latest_codex_turns(&self.session, &file, len, |turn| {
                    saved = turn == self.turn;
                    saved
                })?;
                (saved || len <= CODEX_TAIL_BYTES).then_some(saved)
            }
            _ => None,
        }
    }

    fn claude_history_holds(&self, mut history: impl BufRead) -> Option<bool> {
        let mut line = Vec::new();
        loop {
            read_record(&mut history, &mut line)?;
            if line.is_empty() {
                return Some(false);
            }
            let text = std::str::from_utf8(&line).ok()?;
            // Few records name the turn, so only those are parsed. One that
            // is still being written may be the turn's own.
            if !text.contains(&self.turn) {
                if !text.ends_with('\n') {
                    return None;
                }
                continue;
            }
            let row = serde_json::from_str::<serde_json::Value>(text).ok()?;
            if row["sessionId"]
                .as_str()
                .is_some_and(|session| session != self.session)
            {
                continue;
            }
            let attachment = &row["attachment"];
            let turn = if row["type"] == "user" {
                row["message"]["id"].as_str().or(row["uuid"].as_str())
            } else if row["type"] == "attachment" && attachment["type"] == "queued_command" {
                // A message Claude took into a running turn, by the ID it was
                // sent with. It has no record of its own.
                attachment["source_uuid"].as_str()
            } else {
                None
            };
            if turn == Some(self.turn.as_str()) {
                return Some(true);
            }
        }
    }

    fn codex_history_advanced(&self, file: &File, len: u64) -> Option<bool> {
        let mut advanced = None;
        let mut seen_later = false;
        Self::latest_codex_turns(&self.session, file, len, |turn| {
            if turn == self.turn {
                advanced = Some(seen_later);
            }
            seen_later = true;
            advanced.is_some()
        })?;
        advanced
    }

    /// Shows `found` the turns at the end of `session`'s rollout, the latest
    /// first, until it returns true.
    fn latest_codex_turns(
        session: &str,
        file: &File,
        len: u64,
        mut found: impl FnMut(&str) -> bool,
    ) -> Option<()> {
        let mut header = Vec::new();
        BufReader::new(file.take(64 * 1024))
            .read_until(b'\n', &mut header)
            .ok()?;
        let header = serde_json::from_slice::<serde_json::Value>(&header).ok()?;
        if header["type"] != "session_meta" || header["payload"]["id"] != session {
            return None;
        }
        latest_records(file, len, |line| {
            Self::saved_codex_turn(line).is_some_and(|turn| found(&turn))
        })
    }

    fn saved_codex_turn(line: &[u8]) -> Option<String> {
        let key = b"\"turn_id\"";
        if !line.windows(key.len()).any(|part| part == key) {
            return None;
        }
        let row = serde_json::from_slice::<serde_json::Value>(line).ok()?;
        let payload = &row["payload"];
        if row["type"] != "event_msg" || payload["type"] != "task_started" {
            return None;
        }
        let turn = payload["turn_id"].as_str()?;
        if payload["root_turn_id"]
            .as_str()
            .is_some_and(|root| root != turn)
        {
            return None;
        }
        Self::provider_id(turn).map(str::to_owned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const SESSION: &str = "d1ffb0e0-d588-478a-94e4-be7d954d3c5b";
    const BEFORE: &str = "d1ffb0e0-d588-478a-94e4-be7d954d3c5c";
    const AFTER: &str = "d1ffb0e0-d588-478a-94e4-be7d954d3c5d";
    #[cfg(feature = "ui")]
    const OLDER: &str = "d1ffb0e0-d588-478a-94e4-be7d954d3c5e";

    fn snapshot(ids: &[&str]) -> Snapshot {
        Snapshot {
            session_id: Some(SESSION.into()),
            items: ids
                .iter()
                .map(|id| {
                    Arc::new(Item {
                        id: (*id).into(),
                        role: Role::User,
                        content: ItemContent::Text {
                            text: "same words".into(),
                            thinking: false,
                            phase: Default::default(),
                        },
                        started_at: None,
                        at: None,
                    })
                })
                .collect(),
            ..Snapshot::default()
        }
    }

    #[test]
    fn codex_uses_turn_ids_and_ignores_other_parts_of_the_same_turn() {
        let input = |turn: &str, part| format!("{turn}/input-item/input/{part}");
        let initial = snapshot(&[&input(BEFORE, 0)]);
        let point = ResumePoint::capture(Provider::Codex, &initial).unwrap();
        let same = snapshot(&[&input(BEFORE, 1)]);
        let mut newer = snapshot(&[&input(BEFORE, 1), &input(AFTER, 0)]);
        assert!(!point.advanced_in(Provider::Codex, &same));
        assert!(point.advanced_in(Provider::Codex, &newer));
        newer.has_later = true;
        assert!(!point.advanced_in(Provider::Codex, &newer));
        assert!(ResumePoint::capture(Provider::Codex, &snapshot(&["line-45"])).is_none());
    }

    #[test]
    fn claude_requires_a_new_input_after_the_recorded_input_in_its_own_session() {
        let baseline = format!("{BEFORE}:0");
        let after = format!("{AFTER}:0");
        let point = ResumePoint::capture(Provider::Claude, &snapshot(&[&baseline])).unwrap();
        assert!(!point.advanced_in(Provider::Claude, &snapshot(&[&after])));
        let mut newer = snapshot(&[&baseline, &after]);
        assert!(point.advanced_in(Provider::Claude, &newer));
        newer.session_id = Some(AFTER.into());
        assert!(!point.advanced_in(Provider::Claude, &newer));
    }

    /// The prompt the daemon sent to carry on after an update is a later
    /// turn, though it reads as cagents' note rather than the person's
    /// message, so an offer to resume withdraws once it went.
    #[test]
    fn the_prompt_cagents_sent_to_carry_on_is_a_later_turn() {
        let baseline = format!("{BEFORE}:0");
        let after = format!("{AFTER}:0");
        let point = ResumePoint::capture(Provider::Claude, &snapshot(&[&baseline])).unwrap();
        let mut newer = snapshot(&[&baseline, &after]);
        let carried_on = Arc::make_mut(&mut newer.items[1]);
        carried_on.content = ItemContent::Text {
            text: crate::chat::CONTINUE_AFTER_UPDATE.into(),
            thinking: false,
            phase: Default::default(),
        };
        assert!(crate::chat::recognize_internal_prompt(carried_on));
        assert!(point.advanced_in(Provider::Claude, &newer));
    }

    /// Claude Code begins a turn to read how its background work ended, which
    /// is not someone going on with the conversation.
    #[test]
    fn a_turn_begun_by_background_work_does_not_follow_the_stopped_one() {
        let ids = [BEFORE, AFTER, SESSION].map(|id| format!("{id}:0"));
        let [stopped, woken, sent] = ids.each_ref().map(String::as_str);
        let point = ResumePoint::capture(Provider::Claude, &snapshot(&[stopped])).unwrap();
        let followed = |snapshot: &Snapshot| point.followed_in(Provider::Claude, snapshot);
        assert_eq!(followed(&snapshot(&[stopped])), Some(false));
        for kind in [DeliveryKind::Report, DeliveryKind::Notice] {
            let mut shown = snapshot(&[stopped, woken]);
            Arc::make_mut(&mut shown.items[1]).content = ItemContent::Delivery {
                kind,
                from: String::new(),
                sender: "task-1".into(),
                summary: "Agent finished".into(),
                body: "Done".into(),
            };
            assert_eq!(followed(&shown), Some(false));
            let last = |shown: &Snapshot| ResumePoint::last_sent(Provider::Claude, shown).unwrap();
            assert_eq!(last(&shown), point);
            // A stop saved by an earlier version can name that turn itself.
            let own = ResumePoint::capture(Provider::Claude, &shown).unwrap();
            assert_ne!(own, point);
            assert_eq!(own.followed_in(Provider::Claude, &shown), Some(false));
            shown.items.push(snapshot(&[sent]).items.pop().unwrap());
            assert_eq!(followed(&shown), Some(true));
            assert_ne!(last(&shown), point);
        }
        // What cagents ran on schedule reads as a notice as well.
        let fired = crate::chat::schedule::Fired::Job.new_id();
        let mut scheduled = snapshot(&[stopped, &format!("{fired}:0")]);
        Arc::make_mut(&mut scheduled.items[1]).content = ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: "Scheduled".into(),
            body: "Look again".into(),
        };
        assert_eq!(followed(&scheduled), Some(true));
        let mut carried_on = snapshot(&[stopped, sent]);
        let item = Arc::make_mut(&mut carried_on.items[1]);
        item.content = ItemContent::Text {
            text: crate::chat::CONTINUE_PAST_LIMIT.into(),
            thinking: false,
            phase: Default::default(),
        };
        assert!(crate::chat::recognize_internal_prompt(item));
        assert_eq!(followed(&carried_on), Some(true));
        assert_eq!(followed(&snapshot(&[woken])), Some(true));
        assert_eq!(followed(&snapshot(&[])), None);
        let mut other = snapshot(&[stopped]);
        other.session_id = Some(AFTER.into());
        assert_eq!(followed(&other), Some(true));
    }

    #[cfg(feature = "ui")]
    fn launch(provider: Provider, home: &std::path::Path) -> crate::chat::Launch {
        crate::chat::Launch {
            provider,
            session_id: Some(SESSION.into()),
            recipe: crate::model::LaunchRecipe {
                program: provider.executable().into(),
                arguments: Vec::new(),
                working_directory: home.to_owned(),
                environment: [("HOME".into(), home.to_string_lossy().into_owned())].into(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        }
    }

    #[cfg(feature = "ui")]
    fn claude_history(home: &std::path::Path) -> (crate::chat::Launch, std::fs::File, ResumePoint) {
        let launch = launch(Provider::Claude, home);
        let key = home
            .to_str()
            .unwrap()
            .chars()
            .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
            .collect::<String>();
        let project = home.join(".claude/projects").join(key);
        std::fs::create_dir_all(&project).unwrap();
        let file = std::fs::File::create(project.join(format!("{SESSION}.jsonl"))).unwrap();
        let point =
            ResumePoint::capture(Provider::Claude, &snapshot(&[&format!("{BEFORE}:0")])).unwrap();
        (launch, file, point)
    }

    #[cfg(feature = "ui")]
    fn claude_user(turn: &str, text: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "user", "sessionId": SESSION, "uuid": turn,
            "message": {"role": "user", "content": text}
        })
    }

    #[cfg(feature = "ui")]
    #[test]
    fn a_paused_claude_chat_uses_the_newest_complete_root_input_from_its_private_history() {
        use std::io::Write;

        let home = crate::test_fixture::tempdir().unwrap();
        let (launch, mut file, point) = claude_history(&home.path().canonicalize().unwrap());
        let mut copied = claude_user(AFTER, "copied from a different conversation");
        copied["sessionId"] = AFTER.into();
        let mut child = claude_user(AFTER, "from a sidechain");
        child["isSidechain"] = true.into();
        let initial = claude_user(BEFORE, "the interrupted question");
        let interruption = claude_user(AFTER, "[Request interrupted by user]");
        let peer = claude_user(
            AFTER,
            "Another Claude session sent a message:\n<teammate-message teammate_id=\"peer\">\nReport\n</teammate-message>",
        );
        for row in [initial, copied, child, interruption, peer] {
            writeln!(file, "{row}").unwrap();
        }
        assert!(!point.advanced_on_disk(&launch));
        assert_eq!(ResumePoint::saved(&launch).as_ref(), Some(&point));
        let next = claude_user(AFTER, "continued from the CLI");
        write!(file, "{next}").unwrap();
        assert!(!point.advanced_on_disk(&launch));
        writeln!(file).unwrap();
        assert!(point.advanced_on_disk(&launch));
        assert_eq!(ResumePoint::saved(&launch).unwrap().turn, AFTER);
    }

    #[cfg(feature = "ui")]
    #[test]
    fn rewriting_an_older_claude_input_does_not_advance_the_stopped_turn() {
        use std::io::{Read, Write};

        let home = crate::test_fixture::tempdir().unwrap();
        let (launch, mut file, point) = claude_history(&home.path().canonicalize().unwrap());
        let mut older = claude_user(OLDER, "an earlier question");
        writeln!(file, "{older}").unwrap();
        let stopped = claude_user(BEFORE, "the interrupted question");
        older["parentUuid"] = SESSION.into();
        writeln!(file, "{stopped}\n{older}").unwrap();
        assert!(!point.advanced_on_disk(&launch));

        // Put the original carriers outside the 4 MiB tail of the file.
        std::io::copy(&mut std::io::repeat(b' ').take(4 * 1024 * 1024), &mut file).unwrap();
        writeln!(file, "\n{stopped}\n{older}").unwrap();
        assert!(!point.advanced_on_disk(&launch));
        // The same carrier remains old even if its message ID changes.
        older["message"]["id"] = "d1ffb0e0-d588-478a-94e4-be7d954d3c5f".into();
        writeln!(file, "{older}").unwrap();
        assert!(!point.advanced_on_disk(&launch));
        writeln!(file, "{}", claude_user(AFTER, "a new question")).unwrap();
        assert!(point.advanced_on_disk(&launch));
    }

    #[cfg(feature = "ui")]
    #[test]
    fn rewriting_the_stopped_claude_input_does_not_hide_a_later_turn() {
        use std::io::Write;

        let home = crate::test_fixture::tempdir().unwrap();
        let (launch, mut file, point) = claude_history(&home.path().canonicalize().unwrap());
        let mut stopped = claude_user(BEFORE, "the interrupted question");
        let later = claude_user(AFTER, "a new question");
        writeln!(file, "{stopped}\n{later}").unwrap();
        stopped["parentUuid"] = SESSION.into();
        writeln!(file, "{stopped}").unwrap();
        assert!(point.advanced_on_disk(&launch));
    }

    #[cfg(feature = "ui")]
    #[test]
    fn a_claude_offer_survives_when_the_scan_cannot_prove_advancement() {
        use std::io::Write;

        let home = crate::test_fixture::tempdir().unwrap();
        let (launch, mut file, point) = claude_history(&home.path().canonicalize().unwrap());
        let mut older = claude_user(OLDER, "an earlier question");
        older.as_object_mut().unwrap().remove("sessionId");
        let stopped = claude_user(BEFORE, "the interrupted question");
        writeln!(file, "{older}\n{stopped}").unwrap();
        older["sessionId"] = SESSION.into();
        writeln!(file, "{older}").unwrap();
        assert!(!point.advanced_on_disk(&launch));

        // A record too long to hold may be the one that tells.
        std::io::copy(
            &mut std::io::repeat(b' ').take(CLAUDE_RECORD_BYTES),
            &mut file,
        )
        .unwrap();
        let later = claude_user(AFTER, "a new question");
        writeln!(file, "\n{stopped}\n{later}").unwrap();
        assert!(!point.advanced_on_disk(&launch));
        assert_eq!(ResumePoint::saved(&launch), None);
    }

    /// A person can have gone on, in a terminal say, with a conversation far
    /// longer than its first few megabytes.
    #[cfg(feature = "ui")]
    #[test]
    fn a_long_claude_conversation_that_went_on_is_known_to_have() {
        use std::io::Write;

        let home = crate::test_fixture::tempdir().unwrap();
        let (launch, mut file, point) = claude_history(&home.path().canonicalize().unwrap());
        let reply = serde_json::json!({
            "type": "assistant", "sessionId": SESSION, "uuid": OLDER,
            "message": {"role": "assistant", "content": "x".repeat(1024 * 1024)},
        });
        let fill = |file: &mut File| {
            for _ in 0..9 {
                writeln!(file, "{reply}").unwrap();
            }
        };
        fill(&mut file);
        writeln!(file, "{}", claude_user(BEFORE, "the interrupted question")).unwrap();
        fill(&mut file);
        assert!(!point.advanced_on_disk(&launch));
        writeln!(file, "{}", claude_user(AFTER, "continued from the CLI")).unwrap();
        assert!(point.advanced_on_disk(&launch));
        assert_eq!(ResumePoint::saved(&launch).unwrap().turn, AFTER);
        assert_eq!(point.is_saved(&launch), Some(true));
    }

    #[cfg(feature = "ui")]
    #[test]
    fn a_codex_rollout_completion_for_the_same_turn_still_needs_resume() {
        use serde_json::json;
        use std::io::Write;

        let home = crate::test_fixture::tempdir().unwrap();
        let launch = launch(Provider::Codex, home.path());
        let day = home.path().join(".codex/sessions/2026/11/28");
        std::fs::create_dir_all(&day).unwrap();
        let path = day.join(format!("rollout-2026-11-28T00-00-00-{SESSION}.jsonl"));
        let mut file = std::fs::File::create(path).unwrap();
        let event =
            |kind, turn| json!({"type":"event_msg", "payload":{"type":kind, "turn_id":turn}});
        let point = ResumePoint::capture(
            Provider::Codex,
            &snapshot(&[&format!("{BEFORE}/item/input/0")]),
        )
        .unwrap();
        for row in [
            json!({"type":"session_meta", "payload":{"id":SESSION, "source":"cli"}}),
            event("task_started", BEFORE),
            event("turn_aborted", BEFORE),
        ] {
            writeln!(file, "{row}").unwrap();
        }
        assert!(!point.advanced_on_disk(&launch));
        assert_eq!(ResumePoint::saved(&launch).as_ref(), Some(&point));
        writeln!(file, "{}", event("task_started", AFTER)).unwrap();
        assert!(point.advanced_on_disk(&launch));
        assert_eq!(ResumePoint::saved(&launch).unwrap().turn, AFTER);
    }
    /// Claude keeps a message it took into a running turn only as an
    /// attachment to that turn.
    #[cfg(feature = "ui")]
    #[test]
    fn a_claude_message_is_saved_alone_or_within_a_running_turn() {
        use std::io::Write;

        let home = crate::test_fixture::tempdir().unwrap();
        let (launch, mut file, point) = claude_history(&home.path().canonicalize().unwrap());
        writeln!(file, "{}", claude_user(OLDER, "an earlier question")).unwrap();
        let mut reply = claude_user(AFTER, "an answer");
        reply["parentUuid"] = BEFORE.into();
        writeln!(file, "{reply}").unwrap();
        assert_eq!(point.is_saved(&launch), Some(false));
        assert!(!point.advanced_on_disk(&launch));

        let queued = serde_json::json!({
            "type": "attachment", "sessionId": SESSION, "uuid": AFTER,
            "attachment": {
                "type": "queued_command", "prompt": "the question", "source_uuid": BEFORE,
            },
        });
        write!(file, "{}", &queued.to_string()[..40]).unwrap();
        assert_eq!(point.is_saved(&launch), None, "it is being written");
        writeln!(file, "{}", &queued.to_string()[40..]).unwrap();
        assert_eq!(point.is_saved(&launch), Some(true));

        // A file of its own, with the message on its own.
        let (launch, mut file, point) = claude_history(&home.path().canonicalize().unwrap());
        writeln!(file, "{}", claude_user(BEFORE, "the question")).unwrap();
        assert_eq!(point.is_saved(&launch), Some(true));
        let elsewhere = crate::test_fixture::tempdir().unwrap();
        let unread = self::launch(Provider::Claude, elsewhere.path());
        assert_eq!(point.is_saved(&unread), None);
    }

    #[cfg(feature = "ui")]
    #[test]
    fn a_codex_message_is_saved_once_its_turn_has_begun() {
        use serde_json::json;
        use std::io::Write;

        let home = crate::test_fixture::tempdir().unwrap();
        let launch = launch(Provider::Codex, home.path());
        let day = home.path().join(".codex/sessions/2026/11/28");
        std::fs::create_dir_all(&day).unwrap();
        let path = day.join(format!("rollout-2026-11-28T00-00-00-{SESSION}.jsonl"));
        let mut file = std::fs::File::create(path).unwrap();
        let point = ResumePoint::capture(
            Provider::Codex,
            &snapshot(&[&format!("{BEFORE}/item/input/0")]),
        )
        .unwrap();
        let begun =
            |turn| json!({"type":"event_msg", "payload":{"type":"task_started", "turn_id":turn}});
        let header = json!({"type":"session_meta", "payload":{"id":SESSION, "source":"cli"}});
        writeln!(file, "{header}\n{}", begun(OLDER)).unwrap();
        assert_eq!(point.is_saved(&launch), Some(false));
        writeln!(file, "{}\n{}", begun(BEFORE), begun(AFTER)).unwrap();
        assert_eq!(point.is_saved(&launch), Some(true));
    }
}
