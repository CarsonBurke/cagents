//! Explicit, newly appended provider boundaries. Initial history is a baseline,
//! never an announcement; activity becoming idle is not completion evidence.
use std::{
    collections::BTreeMap,
    fs::File,
    io,
    os::unix::fs::{FileExt, MetadataExt},
    time::{Duration, Instant},
};

use crate::notifications::{Evidence, Kind};

const MAX_FILES: usize = 4096;
/// Codex's boundary records are small; a longer line is content.
const MAX_CODEX_LINE: usize = 256 * 1024;
/// A Claude prompt holds its pasted pictures, so the record that begins a
/// turn can be as large as a request to the model.
const MAX_CLAUDE_LINE: usize = 32 * 1024 * 1024;
const MAX_READ: u64 = 8 * 1024 * 1024;
const SCHEDULE_LOOKBACK: u64 = 256 * 1024;
/// How Claude Code records its menu for a reached usage limit. It asks the
/// model nothing, so it leaves the limit as what ended the turn.
const LIMIT_MENU: &str = "<command-name>/rate-limit-options</command-name>";

#[derive(Clone, Copy)]
pub(super) enum Format {
    Codex,
    Claude,
}

impl Format {
    /// A longer record is skipped unread.
    fn max_line(self) -> usize {
        match self {
            Self::Codex => MAX_CODEX_LINE,
            Self::Claude => MAX_CLAUDE_LINE,
        }
    }
}

#[derive(Default)]
pub(super) struct Edges {
    pub started: bool,
    pub claude_transcript: Option<(u64, u64)>,
    pub claude_baseline: bool,
    /// Whether this read holds a record that begins a Claude turn: what the
    /// person sent, or what Claude Code started a turn with by itself.
    pub claude_input: bool,
    /// Whether this read's completion follows its latest such record.
    /// The live census still decides whether a turn started.
    pub claude_ordered_notice: bool,
    /// Whether Claude went on, or the user stopped it, so that an error read
    /// earlier is not what ended its turn.
    pub claude_went_on: bool,
    pub last_scheduled_at: Option<u64>,
    pub notice: Option<Evidence>,
}

impl Edges {
    #[cfg(test)]
    fn is_none(&self) -> bool {
        !self.started && self.notice.is_none()
    }
}

struct Cursor {
    offset: u64,
    partial: Vec<u8>,
    baseline_partial: bool,
    skipping: bool,
    seen: Instant,
    eligible: Option<bool>,
    claude_session: Option<Box<str>>,
    last_scheduled_at: Option<u64>,
}

#[derive(Default)]
pub(super) struct Tails(BTreeMap<(i32, u64, u64, u64), Cursor>);

impl Tails {
    #[cfg(test)]
    fn read(&mut self, file: &File, format: Format) -> io::Result<Option<Evidence>> {
        self.read_for_process(file, format, (1, 1))
            .map(|edges| edges.notice)
    }

    pub fn read_for_process(
        &mut self,
        file: &File,
        format: Format,
        process: (i32, u64),
    ) -> io::Result<Edges> {
        self.read_tail(file, format, process, false, None)
    }

    pub fn read_claude(
        &mut self,
        file: &File,
        process: (i32, u64),
        previously_absent: bool,
        session: &str,
    ) -> io::Result<Edges> {
        self.read_tail(
            file,
            Format::Claude,
            process,
            previously_absent,
            Some(session),
        )
    }

    fn read_tail(
        &mut self,
        file: &File,
        format: Format,
        process: (i32, u64),
        previously_absent: bool,
        claude_session: Option<&str>,
    ) -> io::Result<Edges> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Ok(Edges::default());
        }
        let key = (process.0, process.1, metadata.dev(), metadata.ino());
        let size = metadata.len();
        if !self.0.contains_key(&key) && self.0.len() >= MAX_FILES {
            self.0
                .retain(|_, cursor| cursor.seen.elapsed() < Duration::from_secs(600));
            if self.0.len() >= MAX_FILES {
                return Ok(Edges::default());
            }
        }
        let mut edges = Edges {
            claude_transcript: matches!(format, Format::Claude).then_some((key.2, key.3)),
            ..Edges::default()
        };
        if self.0.get(&key).is_none_or(|cursor| {
            cursor.offset > size || cursor.claude_session.as_deref() != claude_session
        }) {
            // Prior exact absence makes the new file's beginning observable.
            // An existing history or a truncated cursor still gets a baseline.
            let read_from_start = previously_absent && !self.0.contains_key(&key);
            let mut last = [b'\n'];
            if !read_from_start && size > 0 {
                file.read_exact_at(&mut last, size - 1)?;
            }
            let eligible = match format {
                Format::Codex => main_codex_rollout(file)?,
                Format::Claude => Some(true),
            };
            // A recently scheduled turn is display metadata. Reading it from
            // the resident transcript on attach must never replay attention.
            let mut partial = Vec::new();
            if !read_from_start && let Some(session) = claude_session {
                (edges.last_scheduled_at, partial) = recent_scheduled_run(file, size, session)?;
            }
            let baseline_partial = !partial.is_empty();
            self.0.insert(
                key,
                Cursor {
                    offset: if read_from_start { 0 } else { size },
                    partial,
                    baseline_partial,
                    skipping: last[0] != b'\n' && !baseline_partial,
                    seen: Instant::now(),
                    eligible,
                    claude_session: claude_session.map(Into::into),
                    last_scheduled_at: edges.last_scheduled_at,
                },
            );
            edges.claude_baseline = edges.claude_transcript.is_some();
            if !read_from_start {
                return Ok(edges);
            }
        }
        let cursor = self.0.get_mut(&key).expect("cursor was initialized");
        cursor.seen = Instant::now();
        if cursor.eligible.is_none() {
            cursor.eligible = main_codex_rollout(file)?;
        }
        if cursor.eligible != Some(true) {
            cursor.offset = size;
            return Ok(Edges::default());
        }
        let end = size.min(cursor.offset.saturating_add(MAX_READ));
        let mut buffer = [0; 64 * 1024];
        while cursor.offset < end {
            let length = (end - cursor.offset).min(buffer.len() as u64) as usize;
            file.read_exact_at(&mut buffer[..length], cursor.offset)?;
            for segment in buffer[..length].split_inclusive(|byte| *byte == b'\n') {
                cursor.offset += segment.len() as u64;
                let complete = segment.last() == Some(&b'\n');
                let content = if complete {
                    &segment[..segment.len() - 1]
                } else {
                    segment
                };
                if !cursor.skipping {
                    if cursor.partial.len() + content.len() > format.max_line() {
                        cursor.partial.clear();
                        cursor.skipping = true;
                    } else {
                        cursor.partial.extend_from_slice(content);
                    }
                }
                if complete {
                    if !cursor.skipping {
                        match boundary(&cursor.partial, format, claude_session) {
                            Some(Boundary::ClaudeInput {
                                scheduled_at: Some(at),
                            }) if cursor.baseline_partial => {
                                cursor.last_scheduled_at = Some(at);
                            }
                            _ if cursor.baseline_partial => {}
                            Some(Boundary::Started) => {
                                edges.started = true;
                                // A completion for the preceding turn should
                                // not come back after the next turn cleared it.
                                edges.notice = None;
                            }
                            Some(Boundary::ClaudeInput { scheduled_at }) => {
                                cursor.last_scheduled_at =
                                    scheduled_at.or(cursor.last_scheduled_at);
                                edges.claude_input = true;
                                edges.claude_ordered_notice = false;
                            }
                            Some(Boundary::ClaudeWentOn) => {
                                edges.claude_went_on = true;
                                if edges
                                    .notice
                                    .as_ref()
                                    .is_some_and(|notice| notice.kind == Kind::Failed)
                                {
                                    edges.notice = None;
                                    edges.claude_ordered_notice = false;
                                }
                            }
                            Some(Boundary::Outcome(kind, identity)) => {
                                edges.claude_ordered_notice = edges.claude_input;
                                edges.notice = Some(Evidence {
                                    key: identity.unwrap_or_else(|| {
                                        format!("log:{}:{}:{}", key.2, key.3, cursor.offset)
                                    }),
                                    kind,
                                });
                            }
                            None => {}
                        }
                    }
                    cursor.partial.clear();
                    cursor.baseline_partial = false;
                    cursor.skipping = false;
                }
            }
        }
        cursor.partial.shrink_to(4096);
        edges.last_scheduled_at = cursor.last_scheduled_at;
        Ok(edges)
    }
}

fn main_codex_rollout(file: &File) -> io::Result<Option<bool>> {
    let mut bytes = vec![0; MAX_CODEX_LINE];
    let read = file.read_at(&mut bytes, 0)?;
    let Some(end) = bytes[..read].iter().position(|byte| *byte == b'\n') else {
        return Ok((read == MAX_CODEX_LINE).then_some(false));
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes[..end]) else {
        return Ok(Some(false));
    };
    Ok(Some(
        value["type"] == "session_meta"
            && matches!(value["payload"]["source"].as_str(), Some("cli" | "exec")),
    ))
}

enum Boundary {
    Started,
    ClaudeInput { scheduled_at: Option<u64> },
    ClaudeWentOn,
    Outcome(Kind, Option<String>),
}

fn boundary(line: &[u8], format: Format, claude_session: Option<&str>) -> Option<Boundary> {
    let markers: &[&[u8]] = match format {
        Format::Codex => &[
            b"\"task_started\"",
            b"\"task_complete\"",
            b"\"turn_aborted\"",
        ],
        Format::Claude => &[b"\"assistant\"", b"\"user\""],
    };
    if !markers
        .iter()
        .any(|marker| memchr::memmem::find(line, marker).is_some())
    {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(line).ok()?;
    match format {
        Format::Codex if value["type"] == "event_msg" => {
            let kind = match value["payload"]["type"].as_str()? {
                "task_started" => return Some(Boundary::Started),
                // Codex ends a turn that failed the same way, with what failed it.
                "task_complete" if value["payload"]["error"].is_object() => Kind::Failed,
                "task_complete" => Kind::Succeeded,
                "turn_aborted" => Kind::Cancelled,
                _ => return None,
            };
            // File identity + offset is stable across observer reconnects and
            // distinguishes repeated provider turn IDs in imported history.
            Some(Boundary::Outcome(kind, None))
        }
        Format::Claude if value["type"] == "user" => {
            use crate::agent::claude::{begins_turn, root_input, stop_record};
            let message = &value["message"];
            if value["isSidechain"] != true && stop_record(message) {
                Some(Boundary::ClaudeWentOn)
            } else if message["content"]
                .as_str()
                .is_some_and(|text| text.starts_with("<command-") && text.contains(LIMIT_MENU))
            {
                None
            } else {
                let scheduled_at =
                    claude_session.and_then(|session| scheduled_run(&value, session));
                (scheduled_at.is_some() || root_input(&value) || begins_turn(&value))
                    .then_some(Boundary::ClaudeInput { scheduled_at })
            }
        }
        Format::Claude if value["type"] == "assistant" && value["isSidechain"] != true => {
            // Claude writes what kept it from answering, such as a reached
            // usage limit, as a reply of its own.
            let kind = if value["isApiErrorMessage"] == true {
                Kind::Failed
            } else if value["message"]["stop_reason"] == "end_turn" {
                Kind::Succeeded
            } else {
                return Some(Boundary::ClaudeWentOn);
            };
            let identity = value["uuid"]
                .as_str()
                .filter(|id| id.len() <= 128)
                .map(|id| format!("claude:{id}"));
            Some(Boundary::Outcome(kind, identity))
        }
        _ => None,
    }
}

fn scheduled_run(value: &serde_json::Value, session: &str) -> Option<u64> {
    if value["type"] != "user"
        || value["isMeta"] != true
        || value["isSidechain"] == true
        || value["isReplay"] == true
        || value["turnOrigin"] != "scheduled"
        || value["sessionId"] != session
        || !matches!(
            value["wakeupSource"].as_str(),
            Some("schedule_wakeup" | "loop_wakeup")
        )
    {
        return None;
    }
    let at: jiff::Timestamp = value["timestamp"].as_str()?.parse().ok()?;
    u64::try_from(at.as_millisecond()).ok()
}

fn recent_scheduled_run(
    file: &File,
    size: u64,
    session: &str,
) -> io::Result<(Option<u64>, Vec<u8>)> {
    let start = size.saturating_sub(SCHEDULE_LOOKBACK);
    let mut bytes = vec![0; (size - start) as usize];
    file.read_exact_at(&mut bytes, start)?;
    // Keep the split final record to finish on the next poll. It can
    // contribute scheduled metadata once complete, but never attention.
    let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') else {
        return Ok((None, if start == 0 { bytes } else { Vec::new() }));
    };
    let partial = bytes[end + 1..].to_owned();
    let start = if start == 0 {
        0
    } else {
        bytes.iter().position(|byte| *byte == b'\n').unwrap_or(end) + 1
    };
    let at = bytes[start.min(end)..end]
        .rsplit(|byte| *byte == b'\n')
        .filter(|line| {
            line.windows(b"\"wakeupSource\"".len())
                .any(|bytes| bytes == b"\"wakeupSource\"")
        })
        .filter_map(|line| serde_json::from_slice(line).ok())
        .find_map(|value| scheduled_run(&value, session));
    Ok((at, partial))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn claude_scheduled_turns_are_recovered_without_replaying_attention() {
        let mut file = tempfile::tempfile().unwrap();
        let mut tails = Tails::default();
        let session = "00000000-0000-4000-8000-000000000001";
        let mut event = serde_json::json!({
            "type": "user", "isMeta": true, "isSidechain": false,
            "turnOrigin": "scheduled", "wakeupSource": "schedule_wakeup",
            "timestamp": "2026-12-09T04:38:00.887Z", "sessionId": session,
            "message": {"role":"user","content":"Check the build"}
        });
        let recorded = Some(1_796_791_080_887);
        writeln!(file, "{event}").unwrap();
        let baseline = tails.read_claude(&file, (1, 1), false, session).unwrap();
        assert!(baseline.is_none());
        assert!(!baseline.claude_input);
        assert_eq!(baseline.last_scheduled_at, recorded);
        event["timestamp"] = serde_json::json!("2026-12-09T04:39:00.910Z");
        event["isSidechain"] = serde_json::json!(true);
        writeln!(file, "{event}").unwrap();
        event["isSidechain"] = serde_json::json!(false);
        event["sessionId"] = serde_json::json!("00000000-0000-4000-8000-000000000002");
        writeln!(file, "{event}").unwrap();
        let unrelated = tails.read_claude(&file, (1, 1), false, session).unwrap();
        assert_eq!(unrelated.last_scheduled_at, recorded);
        event["sessionId"] = serde_json::json!(session);
        write!(file, "{event}").unwrap();
        assert_eq!(
            tails
                .read_claude(&file, (1, 1), false, session)
                .unwrap()
                .last_scheduled_at,
            recorded
        );
        let mut reconnect = Tails::default();
        let baseline = reconnect
            .read_claude(&file, (1, 1), false, session)
            .unwrap();
        assert_eq!(baseline.last_scheduled_at, recorded);
        writeln!(file).unwrap();
        let resumed = reconnect
            .read_claude(&file, (1, 1), false, session)
            .unwrap();
        assert_eq!(resumed.last_scheduled_at, Some(1_796_791_140_910));
        assert!(resumed.is_none());
        assert!(!resumed.claude_input);
        let update = tails.read_claude(&file, (1, 1), false, session).unwrap();
        assert!(update.is_none());
        assert!(update.claude_input);
        assert_eq!(update.last_scheduled_at, Some(1_796_791_140_910));

        write!(
            file,
            r#"{{"type":"assistant","message":{{"stop_reason":"end_turn"}}}}"#
        )
        .unwrap();
        let mut reconnect = Tails::default();
        reconnect
            .read_claude(&file, (1, 1), false, session)
            .unwrap();
        writeln!(file).unwrap();
        assert!(
            reconnect
                .read_claude(&file, (1, 1), false, session)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn claude_prompts_with_pasted_pictures_order_the_result_that_follows() {
        // The larger one takes more than one read to reach its end.
        for (picture, reads) in [(300 * 1024, 1), (MAX_READ as usize, 2)] {
            let file = tempfile::tempfile().unwrap();
            let mut tails = Tails::default();
            let mut read = || tails.read_claude(&file, (1, 1), false, "session").unwrap();
            assert!(read().is_none());
            let prompt = serde_json::json!({
                "type": "user", "uuid": "prompt", "message": {"role": "user", "content": [
                    {"type": "image", "source": {
                        "type": "base64", "media_type": "image/png", "data": "A".repeat(picture)
                    }},
                    {"type": "text", "text": "What is wrong here?"}
                ]}
            });
            let result = serde_json::json!({
                "type": "assistant", "uuid": "result", "message": {"stop_reason": "end_turn"}
            });
            (&file)
                .write_all(format!("{prompt}\n{result}\n").as_bytes())
                .unwrap();
            for _ in 1..reads {
                let partial = read();
                assert!(!partial.claude_input);
                assert!(partial.is_none());
            }
            let edges = read();
            assert!(edges.claude_input);
            assert!(edges.claude_ordered_notice);
            assert_eq!(edges.notice.unwrap().key, "claude:result");
        }
    }

    #[test]
    fn codex_baselines_history_then_reports_only_complete_new_boundaries_once() {
        let mut file = tempfile::tempfile().unwrap();
        writeln!(
            file,
            r#"{{"type":"session_meta","payload":{{"source":"cli"}}}}"#
        )
        .unwrap();
        let complete = r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#;
        writeln!(file, "{complete}").unwrap();
        let mut tails = Tails::default();
        assert!(tails.read(&file, Format::Codex).unwrap().is_none());
        write!(file, "{complete}").unwrap();
        assert!(tails.read(&file, Format::Codex).unwrap().is_none());
        writeln!(file).unwrap();
        let first = tails.read(&file, Format::Codex).unwrap().unwrap();
        assert_eq!(first.kind, Kind::Succeeded);
        assert!(tails.read(&file, Format::Codex).unwrap().is_none());
        writeln!(
            file,
            r#"{{"type":"event_msg","payload":{{"type":"turn_aborted"}}}}"#
        )
        .unwrap();
        let cancelled = tails.read(&file, Format::Codex).unwrap().unwrap();
        assert_eq!(cancelled.kind, Kind::Cancelled);
        assert_ne!(first.key, cancelled.key);
        writeln!(
            file,
            r#"{{"type":"event_msg","payload":{{"type":"task_complete","error":{{"message":"stream disconnected"}}}}}}"#
        )
        .unwrap();
        let failed = tails.read(&file, Format::Codex).unwrap().unwrap();
        assert_eq!(failed.kind, Kind::Failed);
        // Restart is another census baseline, never replay of old backlog.
        assert!(
            Tails::default()
                .read(&file, Format::Codex)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn codex_reports_just_appended_main_turn_starts_without_replaying_old_outcomes() {
        let mut file = tempfile::tempfile().unwrap();
        writeln!(
            file,
            r#"{{"type":"session_meta","payload":{{"source":"cli"}}}}"#
        )
        .unwrap();
        let start = r#"{"type":"event_msg","payload":{"type":"task_started"}}"#;
        let finish = r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#;
        writeln!(file, "{start}").unwrap();
        let mut tails = Tails::default();
        assert!(
            tails
                .read_for_process(&file, Format::Codex, (1, 1))
                .unwrap()
                .is_none()
        );
        writeln!(file, "{finish}\n{start}").unwrap();
        let edges = tails
            .read_for_process(&file, Format::Codex, (1, 1))
            .unwrap();
        assert!(edges.started);
        assert!(edges.notice.is_none());
        writeln!(file, "{start}\n{finish}").unwrap();
        let edges = tails
            .read_for_process(&file, Format::Codex, (1, 1))
            .unwrap();
        assert!(edges.started);
        assert_eq!(edges.notice.unwrap().kind, Kind::Succeeded);
        assert!(
            tails
                .read_for_process(&file, Format::Codex, (1, 1))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn subagent_rollouts_and_unknown_sources_never_announce_parent_completion() {
        for source in [
            r#"{"subagent":{"thread_spawn":{}}}"#,
            r#""future-provider""#,
        ] {
            let mut file = tempfile::tempfile().unwrap();
            writeln!(
                file,
                "{{\"type\":\"session_meta\",\"payload\":{{\"source\":{source}}}}}"
            )
            .unwrap();
            let mut tails = Tails::default();
            assert!(tails.read(&file, Format::Codex).unwrap().is_none());
            writeln!(
                file,
                r#"{{"type":"event_msg","payload":{{"type":"task_complete"}}}}"#
            )
            .unwrap();
            assert!(tails.read(&file, Format::Codex).unwrap().is_none());
        }
    }

    #[test]
    fn codex_file_opened_before_metadata_recovers_without_replaying_rewrites() {
        use std::io::{Seek, SeekFrom};
        let mut file = tempfile::tempfile().unwrap();
        let mut tails = Tails::default();
        assert!(tails.read(&file, Format::Codex).unwrap().is_none());
        writeln!(
            file,
            r#"{{"type":"session_meta","payload":{{"source":"cli"}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"event_msg","payload":{{"type":"task_complete"}}}}"#
        )
        .unwrap();
        assert_eq!(
            tails.read(&file, Format::Codex).unwrap().unwrap().kind,
            Kind::Succeeded
        );
        file.set_len(0).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        writeln!(
            file,
            r#"{{"type":"session_meta","payload":{{"source":"cli"}}}}"#
        )
        .unwrap();
        assert!(tails.read(&file, Format::Codex).unwrap().is_none());
        writeln!(
            file,
            r#"{{"type":"event_msg","payload":{{"type":"turn_aborted"}}}}"#
        )
        .unwrap();
        assert_eq!(
            tails.read(&file, Format::Codex).unwrap().unwrap().kind,
            Kind::Cancelled
        );
    }

    #[test]
    fn replacement_process_baselines_the_same_inode_before_announcing_new_work() {
        let mut file = tempfile::tempfile().unwrap();
        let mut tails = Tails::default();
        assert!(
            tails
                .read_for_process(&file, Format::Claude, (7, 10))
                .unwrap()
                .is_none()
        );
        writeln!(
            file,
            r#"{{"type":"assistant","message":{{"stop_reason":"end_turn"}}}}"#
        )
        .unwrap();
        // This boundary predates the replacement process's initial census.
        assert!(
            tails
                .read_for_process(&file, Format::Claude, (7, 11))
                .unwrap()
                .is_none()
        );
        writeln!(
            file,
            r#"{{"type":"assistant","message":{{"stop_reason":"end_turn"}}}}"#
        )
        .unwrap();
        assert!(
            tails
                .read_for_process(&file, Format::Claude, (7, 11))
                .unwrap()
                .notice
                .is_some()
        );
    }

    #[test]
    fn claude_ignores_tools_sidechains_and_initial_partial_history() {
        let mut file = tempfile::tempfile().unwrap();
        write!(
            file,
            r#"{{"type":"assistant","message":{{"stop_reason":"end_turn"}}"#
        )
        .unwrap();
        let mut tails = Tails::default();
        assert!(tails.read(&file, Format::Claude).unwrap().is_none());
        writeln!(file, "}}").unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","isSidechain":true,"message":{{"stop_reason":"end_turn"}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"assistant","message":{{"stop_reason":"tool_use"}}}}"#
        )
        .unwrap();
        assert!(tails.read(&file, Format::Claude).unwrap().is_none());
        writeln!(
            file,
            r#"{{"type":"assistant","uuid":"settled","message":{{"stop_reason":"end_turn"}}}}"#
        )
        .unwrap();
        let evidence = tails.read(&file, Format::Claude).unwrap().unwrap();
        assert_eq!(evidence.kind, Kind::Succeeded);
        assert_eq!(evidence.key, "claude:settled");
    }

    #[test]
    fn an_error_claude_wrote_down_is_a_failure() {
        let mut file = tempfile::tempfile().unwrap();
        let mut tails = Tails::default();
        assert!(tails.read(&file, Format::Claude).unwrap().is_none());
        let mut error = serde_json::json!({
            "type": "assistant", "uuid": "limit", "isSidechain": true,
            "isApiErrorMessage": true, "error": "rate_limit",
            "message": {"model": "<synthetic>", "stop_reason": "stop_sequence"}
        });
        writeln!(file, "{error}").unwrap();
        assert!(tails.read(&file, Format::Claude).unwrap().is_none());
        error["isSidechain"] = false.into();
        writeln!(file, "{error}").unwrap();
        let mut command = serde_json::json!({
            "type": "user", "uuid": "menu", "message": {
                "role": "user",
                "content": format!("{LIMIT_MENU}\n<command-args></command-args>")
            }
        });
        writeln!(file, "{command}").unwrap();
        let edges = tails
            .read_for_process(&file, Format::Claude, (1, 1))
            .unwrap();
        assert!(!edges.claude_input);
        let evidence = edges.notice.unwrap();
        assert_eq!(evidence.kind, Kind::Failed);
        assert_eq!(evidence.key, "claude:limit");

        // The user stops Claude after it went on.
        error["uuid"] = "stopped".into();
        command["message"]["content"] = "[Request interrupted by user]".into();
        writeln!(file, "{error}\n{command}").unwrap();
        assert!(tails.read(&file, Format::Claude).unwrap().is_none());
    }
}
