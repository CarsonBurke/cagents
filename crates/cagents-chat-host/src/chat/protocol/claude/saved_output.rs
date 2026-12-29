//! The whole of a tool's output that Claude Code left out of its result.
//!
//! A successful result past about 30 KB reaches the conversation as a
//! `<persisted-output>` element holding its first 2 KB and the path of the
//! file Claude Code saved it in. That text proves nothing by itself, as any
//! command can print it: the file is read only from the conversation's own
//! results folder, and only when it begins with what the element holds. In
//! every other case the result stays the text Claude Code gave.
use super::*;
use crate::fs_safety::{self, Root};
use std::path::Component;

/// The longest saved output shown whole.
const MAX_OUTPUT: u64 = 4 * 1024 * 1024;
/// How much is read for one message, or for one page of saved history with
/// the subagents that open beside it.
const MAX_READ: u64 = 8 * 1024 * 1024;
/// Claude Code cuts a preview at 2,000 characters, or at the last line break
/// before that when it lies past the middle. A shorter one isn't its own, and
/// would say too little about which file it came from.
const MIN_PREVIEW: usize = 1000;

/// Reads saved outputs ahead of the messages that show them, so that a page
/// of history spends what it may read on its latest results.
#[derive(Default)]
pub(super) struct SavedOutputs {
    /// The account's configuration folder; unknown when the launch names none.
    config: Option<PathBuf>,
    /// How much may still be read for the message or page at hand.
    room: u64,
    /// Outputs read and not shown yet, by their record and tool call.
    texts: HashMap<(String, String), String>,
}

impl SavedOutputs {
    pub(super) fn new(config: Option<PathBuf>) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    /// Starts on another message or page of history.
    pub(super) fn begin(&mut self) {
        self.room = MAX_READ;
        self.texts.clear();
    }

    /// Reads the outputs that the results in `frame` say were saved, where
    /// they belong to the conversation `session`. Claude Code saves a
    /// subagent's in its parent conversation's folder.
    pub(super) fn read(&mut self, frame: &Value, session: Option<&str>) {
        let (Some(config), Some(session)) = (&self.config, session) else {
            return;
        };
        let blocks = frame["message"]["content"].as_array();
        for block in blocks.into_iter().flatten().rev() {
            // A failed call's output is cut in the middle instead.
            if string(block, "type") != "tool_result" || block["is_error"].as_bool() == Some(true) {
                continue;
            }
            let result = content_text(&block["content"]);
            if let Some(text) = SavedOutput::named_by(&result)
                .and_then(|saved| saved.read(config, session, &mut self.room))
            {
                self.texts.insert(
                    (
                        string(frame, "uuid").into(),
                        string(block, "tool_use_id").into(),
                    ),
                    text,
                );
            }
        }
    }

    /// The output read for the call `tool` answered by the record `carrier`.
    pub(super) fn take(&mut self, carrier: &str, tool: &str) -> Option<String> {
        if self.texts.is_empty() {
            return None;
        }
        self.texts.remove(&(carrier.to_owned(), tool.to_owned()))
    }
}

/// What a `<persisted-output>` element says: where the output is, and how it
/// begins.
struct SavedOutput<'a> {
    path: &'a Path,
    preview: &'a str,
}

impl<'a> SavedOutput<'a> {
    fn named_by(result: &'a str) -> Option<Self> {
        let (_, rest) = persisted_output(without_reminders(result))?
            .trim_start()
            .strip_prefix("Output too large (")?
            .split_once("). Full output saved to: ")?;
        let (path, rest) = rest.split_once('\n')?;
        let preview = rest
            .strip_prefix("\nPreview (first 2KB):\n")?
            .strip_suffix("\n...\n")?;
        let preview = without_blank_start(preview);
        (preview.len() >= MIN_PREVIEW).then_some(Self {
            path: Path::new(path),
            preview,
        })
    }

    /// The file's place in a configuration folder, when that is directly in
    /// the results folder of the conversation `session`.
    ///
    /// The folder the path names isn't compared: a conversation moved to
    /// another account takes its results along, and its transcript still names
    /// where they were.
    fn place(&self, session: &str) -> Option<PathBuf> {
        if !self.path.is_absolute() {
            return None;
        }
        let parts = self.path.components().collect::<Vec<_>>();
        let parts = parts.last_chunk::<5>()?;
        // The project's folder can be another than the launch's, as after
        // Claude Code moved to a worktree. The session's ID is what makes the
        // folder this conversation's.
        let [
            Component::Normal(projects),
            Component::Normal(_),
            Component::Normal(owner),
            Component::Normal(results),
            Component::Normal(_),
        ] = parts
        else {
            return None;
        };
        (*projects == "projects" && *owner == session && *results == "tool-results")
            .then(|| parts.iter().collect())
    }

    /// The whole output, taking what is read for it from `room`.
    fn read(&self, config: &Path, session: &str, room: &mut u64) -> Option<String> {
        let place = self.place(session)?;
        let config = config.canonicalize().ok()?;
        // No link below the configuration folder is followed.
        let mut file = fs_safety::open_beneath(&Root::open(&config).ok()?, &place).ok()?;
        let metadata = file.metadata().ok()?;
        let limit = MAX_OUTPUT.min(*room);
        if !metadata.is_file() || metadata.len() > limit {
            return None;
        }
        let bytes = fs_safety::read_bounded(&mut file, limit).ok()?;
        let count = bytes.len() as u64;
        *room = room.saturating_sub(count);
        if count > limit {
            return None;
        }
        // Claude Code replaces what isn't UTF-8 the same way, so its preview
        // still compares.
        let text = String::from_utf8_lossy(&bytes);
        let text = without_blank_start(&text);
        if !text.starts_with(self.preview) {
            return None;
        }
        let blocks = place
            .extension()
            .is_some_and(|extension| extension == "json")
            .then(|| text_blocks(text))
            .flatten();
        Some(blocks.unwrap_or_else(|| text.to_owned()))
    }
}

/// `text` without the blank lines it begins with, which Claude Code leaves
/// out of a command's output and so out of its preview.
fn without_blank_start(text: &str) -> &str {
    let blank = &text[..text.len() - text.trim_start().len()];
    blank.rfind('\n').map_or(text, |end| &text[end + 1..])
}

/// The text of a result saved as its list of text blocks, as an MCP tool's
/// is.
fn text_blocks(saved: &str) -> Option<String> {
    let blocks = serde_json::from_str::<Vec<Value>>(saved).ok()?;
    (!blocks.is_empty()
        && blocks
            .iter()
            .all(|block| string(block, "type") == "text" && block["text"].is_string()))
    .then(|| content_text(&Value::Array(blocks)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "00000000-0000-4000-8000-000000000001";
    const OTHER: &str = "00000000-0000-4000-8000-000000000002";

    /// An account's configuration folder with one conversation's results.
    struct Account {
        root: tempfile::TempDir,
        config: PathBuf,
    }

    impl Account {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let config = root.path().canonicalize().unwrap().join("account");
            std::fs::create_dir_all(results(&config, SESSION)).unwrap();
            Self { root, config }
        }

        fn save(&self, name: &str, output: impl AsRef<[u8]>) -> PathBuf {
            let path = results(&self.config, SESSION).join(name);
            std::fs::write(&path, output).unwrap();
            path
        }

        fn read(&self, path: &Path, preview: &str) -> Option<String> {
            read(&self.config, &element(path, preview))
        }

        fn adapter(&self) -> Claude {
            Claude {
                session_id: Some(SESSION.into()),
                saved_outputs: SavedOutputs::new(Some(self.config.clone())),
                ..Claude::default()
            }
        }
    }

    fn results(config: &Path, session: &str) -> PathBuf {
        config
            .join("projects/-work")
            .join(session)
            .join("tool-results")
    }

    fn read(config: &Path, result: &str) -> Option<String> {
        let mut room = MAX_READ;
        SavedOutput::named_by(result)?.read(config, SESSION, &mut room)
    }

    fn output(name: &str) -> String {
        (0..3000)
            .map(|line| format!("{name} line {line}\n"))
            .collect()
    }

    /// The first lines of `output`, as Claude Code cuts them.
    fn preview(output: &str) -> &str {
        &output[..output[..2000].rfind('\n').unwrap()]
    }

    fn element(path: &Path, preview: &str) -> String {
        format!(
            "<persisted-output>\nOutput too large (41.1KB). Full output saved to: {}\n\nPreview (first 2KB):\n{preview}\n...\n</persisted-output>",
            path.display()
        )
    }

    fn call(parent: Option<&str>, id: &str) -> Value {
        json!({"type":"assistant","uuid":format!("call-{id}"),"parent_tool_use_id":parent,
            "session_id":SESSION,"message":{"id":format!("message-{id}"),"role":"assistant",
            "content":[{"type":"tool_use","id":id,"name":"Bash","input":{"command":"build"}}]}})
    }

    fn answer(parent: Option<&str>, id: &str, failed: bool, content: &str) -> Value {
        json!({"type":"user","uuid":format!("result-{id}"),"parent_tool_use_id":parent,
            "session_id":SESSION,"message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":id,"is_error":failed,"content":content}]}})
    }

    /// The last output `events` give the command `id`.
    fn shown<'a>(events: &'a [Event], id: &str) -> &'a str {
        events
            .iter()
            .flat_map(|event| {
                let rows: &[Item] = match event {
                    Event::Item(item) | Event::SubagentItem { item, .. } => {
                        std::slice::from_ref(item)
                    }
                    Event::History { items, .. } | Event::SubagentHistory { items, .. } => items,
                    _ => &[],
                };
                rows
            })
            .filter(|item| item.id == id)
            .filter_map(|item| match &item.content {
                ItemContent::Command { output, .. } => Some(output.as_str()),
                _ => None,
            })
            .next_back()
            .expect("the command's row")
    }

    #[test]
    fn a_saved_output_is_read_whole() {
        let account = Account::new();
        let whole = output("build");
        let path = account.save("a.txt", &whole);
        assert_eq!(account.read(&path, preview(&whole)), Some(whole.clone()));
        // A reminder can follow any result.
        let reminded = format!(
            "{}\n<system-reminder>\nCheck it.\n</system-reminder>",
            element(&path, preview(&whole))
        );
        assert_eq!(read(&account.config, &reminded), Some(whole.clone()));
        // Claude Code drops the blank lines a command's output begins with.
        let spaced = account.save("b.txt", format!("\n \n{whole}"));
        assert_eq!(account.read(&spaced, preview(&whole)), Some(whole.clone()));
        // Both sides replace what isn't UTF-8.
        let mut bytes = b"\xff\xfe ".to_vec();
        bytes.extend(whole.as_bytes());
        let replaced = String::from_utf8_lossy(&bytes).into_owned();
        let binary = account.save("c.txt", &bytes);
        let start = &replaced[..replaced[..1900].rfind('\n').unwrap()];
        assert_eq!(account.read(&binary, start), Some(replaced.clone()));
        // An MCP tool's result is saved as its list of text blocks.
        let blocks = serde_json::to_string_pretty(&json!([{"type":"text","text":whole}])).unwrap();
        let listed = account.save("d.json", &blocks);
        assert_eq!(account.read(&listed, &blocks[..2000]), Some(whole));
    }

    #[test]
    fn printed_text_cannot_name_another_file() {
        let account = Account::new();
        let whole = output("secret");
        let start = preview(&whole);
        let path = account.save("a.txt", &whole);
        let folder = path.parent().unwrap();
        let refused = |path: &Path, why: &str| {
            assert_eq!(account.read(path, start), None, "{why}");
        };

        let outside = account.root.path().join("secret.txt");
        std::fs::write(&outside, &whole).unwrap();
        refused(&outside, "a file outside the account");
        let other = results(&account.config, OTHER);
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("a.txt"), &whole).unwrap();
        refused(&other.join("a.txt"), "another conversation's output");
        refused(
            &folder.join(format!("../../{OTHER}/tool-results/a.txt")),
            "a path that climbs out",
        );
        let beside = folder.with_file_name("notes.txt");
        std::fs::write(&beside, &whole).unwrap();
        refused(&beside, "a file beside the results folder");
        std::fs::create_dir(folder.join("deeper")).unwrap();
        std::fs::write(folder.join("deeper/a.txt"), &whole).unwrap();
        refused(&folder.join("deeper/a.txt"), "a file below it");
        refused(Path::new("a.txt"), "a relative path");

        let link = folder.join("link.txt");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        refused(&link, "a link to another file");
        let linked = account.config.join("projects/-linked");
        std::fs::create_dir(&linked).unwrap();
        std::os::unix::fs::symlink(
            account.config.join("projects/-work").join(OTHER),
            linked.join(SESSION),
        )
        .unwrap();
        refused(
            &linked.join(SESSION).join("tool-results/a.txt"),
            "a linked folder",
        );
        let fifo = folder.join("fifo.txt");
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        refused(&fifo, "a FIFO, without waiting for a writer");
        refused(folder, "the folder itself");
        refused(&folder.join("gone.txt"), "a file that is gone");

        // The text and the file belong together.
        assert_eq!(account.read(&path, preview(&output("other"))), None);
        assert_eq!(account.read(&path, &whole[..100]), None, "too little text");
        let quoted = format!("The log said:\n{}", element(&path, start));
        assert_eq!(read(&account.config, &quoted), None, "an element quoted");
        assert_eq!(account.read(&path, start), Some(whole.clone()));
    }

    #[test]
    fn an_account_can_be_reached_through_a_link() {
        let account = Account::new();
        let whole = output("build");
        let path = account.save("a.txt", &whole);
        let link = account.root.path().join("linked-account");
        std::os::unix::fs::symlink(&account.config, &link).unwrap();
        let named = results(&link, SESSION).join("a.txt");
        for path in [&named, &path] {
            let result = element(path, preview(&whole));
            assert_eq!(read(&link, &result), Some(whole.clone()), "{path:?}");
        }
    }

    #[test]
    fn a_conversation_moved_to_another_account_keeps_its_outputs() {
        let (before, now) = (Account::new(), Account::new());
        let whole = output("build");
        let named = before.save("a.txt", &whole);
        let result = element(&named, preview(&whole));
        assert_eq!(read(&now.config, &result), None, "it wasn't taken along");
        now.save("a.txt", output("other"));
        assert_eq!(read(&now.config, &result), None, "another output");
        now.save("a.txt", &whole);
        std::fs::remove_file(&named).unwrap();
        assert_eq!(read(&now.config, &result), Some(whole));
    }

    #[test]
    fn what_is_read_is_bounded() {
        let account = Account::new();
        let mut whole = output("build");
        let start = preview(&whole).to_owned();
        whole.push_str(&"x".repeat(MAX_OUTPUT as usize - whole.len()));
        let path = account.save("a.txt", &whole);
        let result = element(&path, &start);
        let saved = SavedOutput::named_by(&result).unwrap();
        let mut room = MAX_OUTPUT + 1;
        assert!(saved.read(&account.config, SESSION, &mut room).is_some());
        assert_eq!(room, 1);
        assert!(saved.read(&account.config, SESSION, &mut room).is_none());
        whole.push('x');
        account.save("a.txt", &whole);
        assert_eq!(account.read(&path, &start), None, "over the cap");
    }

    #[test]
    fn a_long_commands_row_holds_its_real_output() {
        let account = Account::new();
        let whole = format!("{}\u{1b}[32mpassed\u{1b}[0m", output("build"));
        let path = account.save("a.txt", &whole);
        let result = element(&path, preview(&whole));
        let ending = "build line 2999\npassed";

        let mut adapter = account.adapter();
        adapter.receive(call(None, "run")).unwrap();
        let step = adapter
            .receive(answer(None, "run", false, &result))
            .unwrap();
        let output = shown(&step.events, "run");
        assert!(output.starts_with("build line 0\n") && output.ends_with(ending));

        // A subagent's is saved in the same folder.
        adapter.receive(call(Some("agent"), "nested")).unwrap();
        let step = adapter
            .receive(answer(Some("agent"), "nested", false, &result))
            .unwrap();
        assert!(shown(&step.events, "nested").ends_with(ending));

        // A failed command isn't saved, so its text is only what it printed.
        adapter.receive(call(None, "failed")).unwrap();
        let step = adapter
            .receive(answer(None, "failed", true, &result))
            .unwrap();
        assert!(shown(&step.events, "failed").starts_with("Output too large"));

        std::fs::remove_file(&path).unwrap();
        adapter.receive(call(None, "gone")).unwrap();
        let step = adapter
            .receive(answer(None, "gone", false, &result))
            .unwrap();
        assert!(shown(&step.events, "gone").starts_with("Output too large"));
    }

    #[test]
    fn reopened_history_reads_its_latest_saved_outputs_first() {
        let account = Account::new();
        let cwd = account.root.path().canonicalize().unwrap();
        let mut whole = output("build");
        let start = preview(&whole).to_owned();
        whole.push_str(&"x".repeat(MAX_OUTPUT as usize - whole.len() - 4));
        whole.push_str("done");
        let path = account.save("a.txt", &whole);
        let project: String = cwd
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let project = account.config.join("projects").join(project);
        std::fs::create_dir_all(&project).unwrap();
        let mut transcript = String::new();
        let mut parent = Value::Null;
        // One more than a page may read.
        for id in ["first", "second", "third"] {
            let result = element(&path, &start);
            for mut record in [call(None, id), answer(None, id, false, &result)] {
                record["sessionId"] = json!(SESSION);
                record["parentUuid"] = std::mem::replace(&mut parent, record["uuid"].clone());
                transcript.push_str(&format!("{record}\n"));
            }
        }
        std::fs::write(project.join(format!("{SESSION}.jsonl")), transcript).unwrap();
        let launch = Launch {
            provider: Provider::Claude,
            session_id: Some(SESSION.into()),
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: cwd,
                environment: [(
                    "CLAUDE_CONFIG_DIR".into(),
                    account.config.to_string_lossy().into_owned(),
                )]
                .into(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        };
        let (_, mut adapter) = create(&launch).unwrap();
        let step = adapter.initialize().unwrap();
        for id in ["second", "third"] {
            let output = shown(&step.events, id);
            assert!(
                output.len() == whole.len() && output.ends_with("done"),
                "{id}"
            );
        }
        assert!(shown(&step.events, "first").starts_with("Output too large"));
    }
}
