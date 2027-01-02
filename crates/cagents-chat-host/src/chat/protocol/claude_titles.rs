//! Claude's persisted names, including titles appended after a turn ends.
//! Metadata is presentation only, never execution or filesystem ownership proof.
use super::MetadataWake;
use crate::chat::{
    Launch,
    claude_metadata::{Lines, Names},
};
use std::{
    fs::File,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    time::{Duration, Instant},
};

/// An idle chat's transcript is checked on a timer: soon after a turn, when
/// Claude appends the title it generated, then half as often each time until
/// something is appended. A file watch would report it at once, but needs an
/// inotify instance in each chat's process, held for as long as the chat is
/// open, and the user has few of those for all their apps.
const SOON: Duration = Duration::from_secs(1);
/// Longest pause while the chat is on screen. It is also checked as it comes
/// on screen.
const ON_SCREEN: Duration = Duration::from_secs(5);
/// Longest pause out of sight, until the chat has been idle for
/// [`IDLE_SHARE`] times as long. From then on it is that share of the time
/// idle, so that hundreds of chats left open wake rarely.
const LATER: Duration = Duration::from_secs(30);
const IDLE_SHARE: u32 = 60;
const LONGEST: Duration = Duration::from_secs(600);

pub(super) struct ClaudeTitles {
    config: PathBuf,
    cwd: PathBuf,
    previous: Option<(String, String)>,
    transcript: Option<Transcript>,
    check_at: Option<Instant>,
    /// The next check comes within this long of the last.
    pause: Duration,
    /// When a turn last ended or the transcript was last found changed.
    active_at: Instant,
    on_screen: bool,
}

struct Transcript {
    id: String,
    path: PathBuf,
    cwd: PathBuf,
    device: u64,
    inode: u64,
    len: u64,
    changed: (i64, i64, i64, i64),
    lines: Lines,
    names: Names,
}

impl ClaudeTitles {
    pub(super) fn new(launch: &Launch) -> Option<Self> {
        let recipe = &launch.recipe;
        if !recipe.working_directory.is_absolute() {
            return None;
        }
        let config = super::claude::config_dir(launch, &recipe.working_directory)?;
        Some(Self {
            config,
            cwd: recipe.working_directory.clone(),
            previous: None,
            transcript: None,
            check_at: None,
            pause: SOON,
            active_at: Instant::now(),
            on_screen: false,
        })
    }

    pub(super) fn metadata_wake(&self) -> Option<MetadataWake> {
        self.check_at.map(|at| MetadataWake {
            at,
            slack: self.pause / 3,
        })
    }

    /// Whether the transcript, as last read, names the conversation.
    pub(super) fn titled(&self) -> bool {
        self.transcript
            .as_ref()
            .is_some_and(|transcript| transcript.names.title().is_some())
    }

    pub(super) fn reset(&mut self) {
        self.check_at = None;
        self.previous = None;
        self.transcript = None;
    }

    /// Check now as the chat comes on screen, and keep its name current there.
    pub(super) fn set_visible(&mut self, visible: bool) {
        self.on_screen = visible;
        // Until a session is confirmed there is no title to check.
        if visible && self.check_at.is_some() {
            self.check_at = Some(Instant::now());
        }
    }

    fn longest_pause(&self) -> Duration {
        if self.on_screen {
            ON_SCREEN
        } else {
            (self.active_at.elapsed() / IDLE_SHARE).clamp(LATER, LONGEST)
        }
    }

    /// Check again within `pause`, the last third of it as slack.
    fn check_within(&mut self, pause: Duration) {
        self.pause = pause;
        self.check_at = Some(Instant::now() + pause * 2 / 3);
    }

    /// Read what an idle chat's transcript gained since the last check.
    pub(super) fn refresh(&mut self, id: &str) -> Option<String> {
        let seen = |titles: &Self| {
            titles
                .transcript
                .as_ref()
                .map(|saved| (saved.device, saved.inode, saved.len, saved.changed))
        };
        let before = seen(self);
        let title = self.read(id);
        if seen(self) == before {
            self.check_within((self.pause * 2).min(self.longest_pause()));
        } else {
            self.active_at = Instant::now();
            self.check_within(SOON);
        }
        title
    }

    /// Read the title as a turn ends, and check again soon.
    pub(super) fn update(&mut self, id: &str) -> Option<String> {
        self.active_at = Instant::now();
        self.check_within(SOON);
        self.read(id)
    }

    fn read(&mut self, id: &str) -> Option<String> {
        let cwd = self.cwd.canonicalize().unwrap_or_else(|_| self.cwd.clone());
        if !cwd.is_absolute() {
            return None;
        }
        let path = crate::agent::claude_transcript(&self.config, &cwd, id).ok()?;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }
        let changed = (
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        );
        if self.transcript.as_ref().is_none_or(|saved| {
            saved.id != id
                || saved.path != path
                || saved.cwd != cwd
                || saved.device != metadata.dev()
                || saved.inode != metadata.ino()
                || metadata.len() < saved.lines.offset
                || metadata.len() < saved.len
                || (metadata.len() == saved.len && changed != saved.changed)
        }) {
            self.transcript = Some(Transcript {
                id: id.to_owned(),
                path,
                cwd: cwd.clone(),
                device: metadata.dev(),
                inode: metadata.ino(),
                len: 0,
                changed,
                lines: Lines::default(),
                names: Names::default(),
            });
        }
        let saved = self.transcript.as_mut()?;
        let names = &mut saved.names;
        let complete = saved
            .lines
            .scan(
                &mut file,
                metadata.len(),
                || false,
                |line| names.note(line, id, &cwd),
            )
            .ok()?;
        saved.len = metadata.len();
        saved.changed = changed;
        // Do not publish an inferior partial first-pass result on an IO error
        // or interrupted coverage. Subsequent results only read new bytes.
        let title = complete.then(|| saved.names.title()).flatten()?.to_owned();
        if self
            .previous
            .as_ref()
            .is_some_and(|(session, previous)| session == id && previous == &title)
        {
            return None;
        }
        self.previous = Some((id.to_owned(), title.clone()));
        Some(title)
    }
}

#[cfg(test)]
fn named_title(file: &mut File, id: &str, cwd: &std::path::Path) -> Option<String> {
    let mut lines = Lines::default();
    let mut names = Names::default();
    let len = file.metadata().ok()?.len();
    lines
        .scan(file, len, || false, |line| names.note(line, id, cwd))
        .ok()?;
    names.title().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::io::Write;
    use std::{
        io::{Seek, SeekFrom},
        path::Path,
    };

    fn append(file: &mut File, value: Value) {
        writeln!(file, "{value}").unwrap();
        file.flush().unwrap();
        file.rewind().unwrap();
    }

    #[test]
    fn exact_session_prefers_custom_name_then_latest_summary() {
        let mut file = tempfile::tempfile().unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let cwd = Path::new("/work");
        append(
            &mut file,
            json!({"sessionId":id,"cwd":cwd,"type":"user","message":{}}),
        );
        file.seek(SeekFrom::End(0)).unwrap();
        append(
            &mut file,
            json!({"type":"summary","summary":"Bundle encryption review"}),
        );
        assert_eq!(
            named_title(&mut file, &id, cwd).as_deref(),
            Some("Bundle encryption review")
        );
        file.seek(SeekFrom::End(0)).unwrap();
        append(
            &mut file,
            json!({"type":"ai-title","sessionId":id,"aiTitle":"Generated bundle audit"}),
        );
        assert_eq!(
            named_title(&mut file, &id, cwd).as_deref(),
            Some("Generated bundle audit")
        );
        file.seek(SeekFrom::End(0)).unwrap();
        append(
            &mut file,
            json!({"type":"custom-title","sessionId":id,"customTitle":"Encryption and throughput"}),
        );
        assert_eq!(
            named_title(&mut file, &id, cwd).as_deref(),
            Some("Encryption and throughput")
        );
    }

    #[test]
    fn configured_titles_resolve_explicit_and_default_homes_from_launch_directory() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let cwd = directory.path().join("work");
        std::fs::create_dir(&cwd).unwrap();
        let home = cwd.join("home");
        let config = cwd.join("config");
        let id = "00000000-0000-4000-8000-000000000001";
        let project: String = cwd
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        for (root, title) in [
            (home.join(".claude"), "Home title"),
            (config.clone(), "Configured title"),
        ] {
            let project = root.join("projects").join(&project);
            std::fs::create_dir_all(&project).unwrap();
            std::fs::write(
                project.join(format!("{id}.jsonl")),
                format!(
                    "{}\n{}\n",
                    json!({"type":"user","sessionId":id,"cwd":cwd,"message":{}}),
                    json!({"type":"custom-title","sessionId":id,"customTitle":title})
                ),
            )
            .unwrap();
        }
        let mut launch = Launch {
            provider: crate::agent::Provider::Claude,
            session_id: Some(id.into()),
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: vec![],
                working_directory: cwd,
                environment: [("CLAUDE_CONFIG_DIR".into(), config.to_str().unwrap().into())].into(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        };
        // An explicit config requires no HOME and resolves relative paths in
        // the launch directory, just like the existing exact history reader.
        assert_eq!(
            ClaudeTitles::new(&launch).unwrap().update(id).as_deref(),
            Some("Configured title")
        );
        launch
            .recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "config".into());
        launch
            .recipe
            .environment
            .insert("HOME".into(), "home".into());
        assert_eq!(
            ClaudeTitles::new(&launch).unwrap().update(id).as_deref(),
            Some("Configured title")
        );
        launch.recipe.environment.remove("CLAUDE_CONFIG_DIR");
        assert_eq!(
            ClaudeTitles::new(&launch).unwrap().update(id).as_deref(),
            Some("Home title")
        );
        launch
            .recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), String::new());
        assert_eq!(
            ClaudeTitles::new(&launch).unwrap().update(id).as_deref(),
            Some("Home title")
        );
        launch
            .recipe
            .environment
            .insert("HOME".into(), home.to_str().unwrap().into());
        assert_eq!(
            ClaudeTitles::new(&launch).unwrap().update(id).as_deref(),
            Some("Home title")
        );
        launch
            .recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), config.to_str().unwrap().into());
        launch
            .recipe
            .unset_environment
            .insert("CLAUDE_CONFIG_DIR".into());
        assert_eq!(
            ClaudeTitles::new(&launch).unwrap().update(id).as_deref(),
            Some("Home title")
        );
        launch.recipe.unset_environment.insert("HOME".into());
        assert!(ClaudeTitles::new(&launch).is_none());
        launch.recipe.unset_environment.remove("CLAUDE_CONFIG_DIR");
        assert_eq!(
            ClaudeTitles::new(&launch).unwrap().update(id).as_deref(),
            Some("Configured title")
        );
        launch.recipe.working_directory = "relative-work".into();
        assert!(ClaudeTitles::new(&launch).is_none());
    }

    #[test]
    fn authoritative_custom_names_can_be_numeric_or_emoji() {
        let id = uuid::Uuid::new_v4().to_string();
        let cwd = Path::new("/work");
        for name in ["1341", "🔐", "🧑‍💻"] {
            let mut file = tempfile::tempfile().unwrap();
            append(
                &mut file,
                json!({"type":"user","sessionId":id,"cwd":cwd,"message":{}}),
            );
            file.seek(SeekFrom::End(0)).unwrap();
            append(
                &mut file,
                json!({"type":"custom-title","sessionId":id,"customTitle":name}),
            );
            assert_eq!(named_title(&mut file, &id, cwd).as_deref(), Some(name));
        }
    }

    #[test]
    fn wrong_session_directory_and_sidechain_cannot_name_parent() {
        let mut file = tempfile::tempfile().unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        append(
            &mut file,
            json!({"sessionId":id,"cwd":"/other","type":"user","message":{}}),
        );
        file.seek(SeekFrom::End(0)).unwrap();
        append(
            &mut file,
            json!({"type":"summary","summary":"Foreign work"}),
        );
        assert!(named_title(&mut file, &id, Path::new("/work")).is_none());
        file.rewind().unwrap();
        assert!(
            named_title(
                &mut file,
                &uuid::Uuid::new_v4().to_string(),
                Path::new("/other")
            )
            .is_none()
        );
        file.set_len(0).unwrap();
        file.rewind().unwrap();
        append(
            &mut file,
            json!({"sessionId":id,"cwd":"/work","isSidechain":true,"type":"summary","summary":"Child work"}),
        );
        assert!(named_title(&mut file, &id, Path::new("/work")).is_none());
    }

    fn live_fixture() -> (tempfile::TempDir, Launch, String, PathBuf) {
        let directory = crate::test_fixture::tempdir().unwrap();
        let cwd = directory.path().join("work");
        std::fs::create_dir(&cwd).unwrap();
        let config = directory.path().join("config");
        let project: String = cwd
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let id = "00000000-0000-4000-8000-000000000001".to_owned();
        let parent = config.join("projects").join(project);
        std::fs::create_dir_all(&parent).unwrap();
        let path = parent.join(format!("{id}.jsonl"));
        let launch = Launch {
            provider: crate::agent::Provider::Claude,
            session_id: Some(id.clone()),
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: vec![],
                working_directory: cwd,
                environment: [("CLAUDE_CONFIG_DIR".into(), config.to_str().unwrap().into())].into(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        };
        (directory, launch, id, path)
    }

    fn history(path: &Path, id: &str, cwd: &Path, name: &str) {
        std::fs::write(path, format!("{}\n{}\n", json!({"type":"user","sessionId":id,"cwd":cwd,"message":{"content":"First prompt"}}), json!({"type":"custom-title","sessionId":id,"customTitle":name}))).unwrap();
    }

    #[test]
    fn middle_custom_name_survives_append_and_fresh_live_resume() {
        let (_directory, launch, id, path) = live_fixture();
        let mut file = File::create(&path).unwrap();
        writeln!(file, "{}", json!({"type":"user","sessionId":id,"cwd":launch.recipe.working_directory,"message":{"content":"First prompt"}})).unwrap();
        writeln!(
            file,
            "{}",
            json!({"type":"ai-title","sessionId":id,"aiTitle":"Early generated"})
        )
        .unwrap();
        let ordinary = json!({"type":"assistant","sessionId":id,"cwd":launch.recipe.working_directory,"message":{"content":"x".repeat(4096)}});
        for _ in 0..70 {
            writeln!(file, "{ordinary}").unwrap();
        }
        writeln!(
            file,
            "{}",
            json!({"type":"custom-title","sessionId":id,"customTitle":"Middle custom"})
        )
        .unwrap();
        file.flush().unwrap();
        let mut live = ClaudeTitles::new(&launch).unwrap();
        assert_eq!(live.update(&id).as_deref(), Some("Middle custom"));
        for _ in 0..30 {
            writeln!(file, "{ordinary}").unwrap();
        }
        writeln!(
            file,
            "{}",
            json!({"type":"ai-title","sessionId":id,"aiTitle":"Later generated"})
        )
        .unwrap();
        file.flush().unwrap();
        assert_eq!(
            live.update(&id),
            None,
            "Appending ordinary/generated rows must not revert custom"
        );
        assert_eq!(
            ClaudeTitles::new(&launch).unwrap().update(&id).as_deref(),
            Some("Middle custom"),
            "A fresh live resume must find the middle too"
        );
        writeln!(
            file,
            "{}",
            json!({"type":"custom-title","sessionId":id,"customTitle":"Newest custom"})
        )
        .unwrap();
        file.flush().unwrap();
        assert_eq!(live.update(&id).as_deref(), Some("Newest custom"));
        assert_eq!(
            live.transcript.as_ref().unwrap().lines.offset,
            file.metadata().unwrap().len()
        );
    }

    #[test]
    fn an_idle_title_is_checked_less_often_until_something_is_appended() {
        let (_directory, launch, id, path) = live_fixture();
        history(&path, &id, &launch.recipe.working_directory, "First");
        let mut live = ClaudeTitles::new(&launch).unwrap();
        live.set_visible(true);
        assert!(live.metadata_wake().is_none(), "nothing is known to check");
        live.set_visible(false);
        assert_eq!(live.update(&id).as_deref(), Some("First"));
        let mut pauses = vec![live.pause];
        for _ in 0..7 {
            assert_eq!(live.refresh(&id), None);
            pauses.push(live.pause);
        }
        assert_eq!(
            pauses,
            [1, 2, 4, 8, 16, 30, 30, 30].map(Duration::from_secs)
        );
        let wake = live.metadata_wake().unwrap();
        assert!(wake.at > Instant::now() + LATER / 2);
        assert!(wake.at + wake.slack <= Instant::now() + LATER);
        // One left for hours is checked less often still, up to a limit.
        for (idle, longest) in [(20, 30), (60, 60), (300, 300), (6000, 600)] {
            let Some(active_at) = Instant::now().checked_sub(Duration::from_secs(idle * 60)) else {
                continue; // The machine started since.
            };
            live.active_at = active_at;
            live.pause = LONGEST;
            live.refresh(&id);
            assert_eq!(live.pause.as_secs(), longest, "idle for {idle} minutes");
        }
        // On screen it is checked at once, and stays current.
        live.set_visible(true);
        assert!(live.metadata_wake().unwrap().at <= Instant::now());
        live.refresh(&id);
        assert_eq!(live.pause, ON_SCREEN);
        live.set_visible(false);
        live.active_at = Instant::now();
        let mut file = File::options().append(true).open(&path).unwrap();
        let named = json!({"type":"custom-title","sessionId":id,"customTitle":"Second"});
        writeln!(file, "{named}").unwrap();
        assert_eq!(live.refresh(&id).as_deref(), Some("Second"));
        assert_eq!(live.pause, SOON, "more may follow");
        live.refresh(&id);
        assert_eq!(live.pause, SOON * 2);
        live.update(&id);
        assert_eq!(live.pause, SOON, "a turn ended");
        // A transcript that is gone is looked for less often too.
        std::fs::remove_file(&path).unwrap();
        live.refresh(&id);
        assert_eq!(live.pause, SOON * 2);
    }

    #[test]
    fn replaced_truncated_and_different_session_files_reset_live_cursor() {
        let (_directory, launch, id, path) = live_fixture();
        let cwd = &launch.recipe.working_directory;
        history(&path, &id, cwd, "Original custom");
        let mut live = ClaudeTitles::new(&launch).unwrap();
        assert_eq!(live.update(&id).as_deref(), Some("Original custom"));
        let replacement = path.with_extension("replacement");
        history(&replacement, &id, cwd, "Replaced custom");
        std::fs::rename(replacement, &path).unwrap();
        assert_eq!(live.update(&id).as_deref(), Some("Replaced custom"));
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(0)
            .unwrap();
        assert_eq!(live.update(&id), None);
        history(&path, &id, cwd, "Reset custom");
        assert_eq!(live.update(&id).as_deref(), Some("Reset custom"));
        history(&path, &id, cwd, "Fresh custom");
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(123))
            .unwrap();
        assert_eq!(
            live.update(&id).as_deref(),
            Some("Fresh custom"),
            "Same-size rewrite resets ranked names too"
        );
        let other = "00000000-0000-4000-8000-000000000002";
        let other_path = path.with_file_name(format!("{other}.jsonl"));
        history(&other_path, other, cwd, "Other session");
        assert_eq!(live.update(other).as_deref(), Some("Other session"));
        let mut file = File::options().append(true).open(&other_path).unwrap();
        writeln!(
            file,
            "{}",
            json!({"type":"custom-title","sessionId":id,"customTitle":"Wrong session"})
        )
        .unwrap();
        assert_eq!(live.update(other), None);
        assert_eq!(live.update(&id).as_deref(), Some("Fresh custom"));
    }

    #[test]
    fn incomplete_live_title_is_retained_until_its_line_finishes() {
        let (_directory, launch, id, path) = live_fixture();
        history(
            &path,
            &id,
            &launch.recipe.working_directory,
            "Existing custom",
        );
        let mut live = ClaudeTitles::new(&launch).unwrap();
        assert_eq!(live.update(&id).as_deref(), Some("Existing custom"));
        let record = format!(
            "{}\n",
            json!({"type":"custom-title","sessionId":id,"customTitle":"Completed custom"})
        );
        let cut = record.len() / 2;
        let mut file = File::options().append(true).open(&path).unwrap();
        file.write_all(&record.as_bytes()[..cut]).unwrap();
        file.flush().unwrap();
        assert_eq!(live.update(&id), None);
        file.write_all(&record.as_bytes()[cut..]).unwrap();
        file.flush().unwrap();
        assert_eq!(live.update(&id).as_deref(), Some("Completed custom"));
    }
}
