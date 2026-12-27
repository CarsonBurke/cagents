//! A new conversation holding what came before one of the reader's messages.
//!
//! Claude Code makes the copy: a second process resumes the conversation up to
//! that point as a fork and only names it, which asks no model anything. The
//! running conversation and its transcript are left as they are.
use super::*;
use serde::Deserialize;

/// The copy couldn't be made, for a reason that is no help to a person.
pub(in crate::chat) const FAILED: &str =
    "Claude couldn't start a new chat from this message. This chat is unchanged.";
const UNSETTLED: &str =
    "Wait for Claude to finish and for queued messages to send, then edit this message.";
const HELD: &str = "Messages are waiting in this chat and won't send by themselves. Send or remove them, then edit this message.";
const SIGNED_OUT: &str = "Messages are waiting in this chat until Claude is signed in. Sign in or remove them, then edit this message.";
const UNKNOWN: &str =
    "Claude's saved chat doesn't show what came before this message, so no new chat was started.";
const FIRST: &str = "Nothing came before this message. Start a new chat instead.";
/// The longest name the copy is given.
const NAME: usize = 200;

/// A copy to be made, apart from the conversation it is made of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    config: PathBuf,
    cwd: PathBuf,
    session: String,
    /// The message it stops before, by the transcript record that holds it.
    before: String,
    /// The conversation it becomes.
    new: String,
    name: String,
}

/// Where a copy ends.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::chat) struct Point(String);

impl Claude {
    pub(super) fn branch_message(&mut self, item: &str, name: &str) -> Result<Step, String> {
        if self.history_only {
            return Err(UNKNOWN.into());
        }
        if !self.ready || self.activity.is_busy() {
            return Err(UNSETTLED.into());
        }
        if !self.held.is_empty() {
            return Err(match self.held_state {
                BufferedState::ForReader | BufferedState::ForUsageLimit => HELD,
                BufferedState::ForSignIn => SIGNED_OUT,
                BufferedState::NextTurn | BufferedState::ForRestart => UNSETTLED,
            }
            .into());
        }
        // One that Claude Code let go of is kept only in case it starts after
        // all, which can be never.
        let let_go = |submission: &Submission| {
            submission.released || (submission.missing && submission.deferred.is_none())
        };
        if !self.queued.is_empty() || !self.submissions.values().all(let_go) {
            return Err(UNSETTLED.into());
        }
        let (config, cwd) = self.transcripts.clone().ok_or(UNKNOWN)?;
        let session = self.session_id.clone().ok_or(UNKNOWN)?;
        // A message's parts are numbered after its record's ID.
        let before = item.rsplit_once(':').map_or(item, |(record, _)| record);
        uuid::Uuid::parse_str(before).map_err(|_| UNKNOWN)?;
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        self.branch = Some(Branch {
            config,
            cwd,
            session,
            before: before.into(),
            new: uuid::Uuid::new_v4().to_string(),
            name: if name.is_empty() {
                "Edited chat".into()
            } else {
                name[..name.floor_char_boundary(NAME.min(name.len()))]
                    .trim_end()
                    .into()
            },
        });
        Ok(Step::default())
    }
}

/// What a transcript record says of its place in the conversation.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Record {
    uuid: Option<String>,
    parent_uuid: Option<String>,
    r#type: String,
    is_sidechain: bool,
}

impl Record {
    /// Claude Code resumes a conversation at a message, not at a note beside
    /// one, such as how long a turn took.
    fn is_message(&self) -> bool {
        !self.is_sidechain && matches!(self.r#type.as_str(), "user" | "assistant")
    }
}

/// Hands each whole record of `transcript` to `read`, passing over damaged
/// ones and an unfinished last one.
fn records(transcript: File, mut read: impl FnMut(Record)) -> std::io::Result<()> {
    use std::io::BufRead as _;
    let mut lines = std::io::BufReader::new(transcript);
    let mut line = Vec::new();
    loop {
        line.clear();
        if lines.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if let Ok(record) = serde_json::from_slice(&line) {
            read(record);
        }
    }
}

/// The message that led to the reader's message `before`.
fn point(transcript: File, before: &str) -> Result<Point, String> {
    let mut parents = HashMap::new();
    let mut start = None;
    records(transcript, |record| {
        let Some(uuid) = &record.uuid else { return };
        if uuid == before {
            start = (record.is_message() && record.r#type == "user")
                .then(|| record.parent_uuid.clone());
        }
        // A record written again stands for the earlier one.
        parents.insert(
            uuid.clone(),
            (record.parent_uuid.clone(), record.is_message()),
        );
    })
    .map_err(|error| {
        tracing::warn!(%error, "cannot read a Claude transcript to branch it");
        UNKNOWN
    })?;
    let mut at = start.ok_or(UNKNOWN)?.ok_or(FIRST)?;
    // Each record is passed once at most, so a cycle ends too.
    loop {
        match parents.remove(&at) {
            Some((_, true)) => return Ok(Point(at)),
            Some((Some(parent), false)) => at = parent,
            Some((None, false)) => return Err(FIRST.into()),
            None => return Err(UNKNOWN.into()),
        }
    }
}

impl Branch {
    /// Reads where the copy ends. It reads the whole transcript, so not on
    /// the conversation's own thread.
    pub(in crate::chat) fn point(&self) -> Result<Point, String> {
        let (_, transcript) =
            History::transcript(&self.config, &self.cwd, &self.session).map_err(|_| UNKNOWN)?;
        point(transcript, &self.before)
    }

    /// The options of the process that makes the copy. It runs none of the
    /// person's hooks and starts none of their servers. Their settings still
    /// apply: how long Claude Code keeps old chats is one of them.
    pub(in crate::chat) fn arguments(&self, Point(at): &Point) -> Vec<String> {
        vec![
            "--print".into(),
            "--output-format".into(),
            "json".into(),
            format!("--resume={}", self.session),
            "--fork-session".into(),
            format!("--session-id={}", self.new),
            format!("--resume-session-at={at}"),
            "--settings".into(),
            r#"{"disableAllHooks":true}"#.into(),
            "--strict-mcp-config".into(),
            format!("/rename {}", self.name),
        ]
    }

    /// The new conversation's ID, once `output` says it was made and its
    /// transcript ends where it should: with anything else in it, the reader
    /// would go on from a conversation they didn't ask for.
    pub(in crate::chat) fn made(&self, Point(at): &Point, output: &[u8]) -> Result<String, String> {
        #[derive(Deserialize)]
        struct Outcome {
            subtype: String,
            is_error: bool,
            session_id: String,
        }
        serde_json::from_slice::<Outcome>(output)
            .ok()
            .filter(|outcome| {
                outcome.subtype == "success" && !outcome.is_error && outcome.session_id == self.new
            })
            .ok_or(FAILED)?;
        let (_, transcript) =
            History::transcript(&self.config, &self.cwd, &self.new).map_err(|_| FAILED)?;
        let (mut leads, mut follows) = (false, false);
        records(transcript, |record| {
            leads |= record.uuid.as_ref() == Some(at);
            follows |= record.uuid.as_ref() == Some(&self.before);
        })
        .map_err(|_| FAILED)?;
        if leads && !follows {
            Ok(self.new.clone())
        } else {
            Err(FAILED.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "11111111-1111-4111-8111-111111111111";

    fn id(record: u32) -> String {
        format!("aaaaaaaa-0000-4000-8000-{record:012}")
    }

    fn line(kind: &str, record: u32, parent: Option<u32>) -> String {
        json!({"type": kind, "uuid": id(record), "parentUuid": parent.map(id)}).to_string() + "\n"
    }

    fn found(transcript: &str, before: u32) -> Result<Point, String> {
        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, transcript.as_bytes()).unwrap();
        file.rewind().unwrap();
        point(file, &id(before))
    }

    /// The copy ends at the message before the edited one, past the notes
    /// Claude Code records between them.
    #[test]
    fn a_branch_ends_at_the_message_before() {
        let transcript = [
            line("user", 1, None),
            line("assistant", 2, Some(1)),
            line("system", 3, Some(2)),
            "damaged\n".into(),
            line("user", 4, Some(3)),
            line("assistant", 5, Some(4)),
            line("attachment", 6, Some(5)),
        ]
        .concat();
        assert_eq!(found(&transcript, 4), Ok(Point(id(2))));
        assert_eq!(found(&transcript, 1), Err(FIRST.into()));
        // Not the reader's own message, or not one that began a turn.
        for other in [2, 6, 9] {
            assert_eq!(found(&transcript, other), Err(UNKNOWN.into()), "{other}");
        }
    }

    #[test]
    fn a_branch_before_a_broken_chain_is_refused() {
        assert_eq!(found(&line("user", 4, Some(3)), 4), Err(UNKNOWN.into()));
        let cycle = [
            line("system", 2, Some(3)),
            line("system", 3, Some(2)),
            line("user", 4, Some(3)),
        ]
        .concat();
        assert_eq!(found(&cycle, 4), Err(UNKNOWN.into()));
    }

    /// Only a copy that holds what came before, and nothing from the edited
    /// message on, is handed over.
    #[test]
    fn a_copy_is_handed_over_only_when_it_ends_where_it_should() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().canonicalize().unwrap();
        let config = cwd.join(".claude");
        let branch = Branch {
            config: config.clone(),
            cwd: cwd.clone(),
            session: SESSION.into(),
            before: id(3),
            new: "22222222-2222-4222-8222-222222222222".into(),
            name: "Name".into(),
        };
        let at = Point(id(2));
        let project: String = cwd
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let projects = config.join("projects").join(project);
        std::fs::create_dir_all(&projects).unwrap();
        let copy = projects.join(format!("{}.jsonl", branch.new));
        let output = json!({"type": "result", "subtype": "success", "is_error": false,
            "session_id": branch.new})
        .to_string();
        let whole = [
            line("user", 1, None),
            line("assistant", 2, Some(1)),
            line("user", 3, Some(2)),
        ];
        assert_eq!(
            branch.made(&at, output.as_bytes()),
            Err(FAILED.into()),
            "there is no transcript"
        );
        std::fs::write(&copy, whole.concat()).unwrap();
        assert_eq!(branch.made(&at, output.as_bytes()), Err(FAILED.into()));
        std::fs::write(&copy, &whole[0]).unwrap();
        assert_eq!(branch.made(&at, output.as_bytes()), Err(FAILED.into()));
        std::fs::write(&copy, whole[..2].concat()).unwrap();
        assert_eq!(branch.made(&at, output.as_bytes()), Ok(branch.new.clone()));
        let refused = output.replace("false", "true");
        assert_eq!(branch.made(&at, refused.as_bytes()), Err(FAILED.into()));
        assert_eq!(branch.made(&at, b""), Err(FAILED.into()));
    }
}
