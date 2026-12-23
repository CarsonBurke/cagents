use super::*;
use crate::fs_safety;
use serde_json::Value;
use std::{
    io::{self, Read},
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    process::{Child, Command, Stdio},
};

pub(super) fn executable(recipe: &LaunchRecipe) -> ProbeResult<PathBuf> {
    let program = Path::new(&recipe.program);
    if program.components().count() > 1 || program.is_absolute() {
        return absolute(recipe, &recipe.program);
    }
    let path = recipe.environment.get("PATH").ok_or(())?;
    std::env::split_paths(path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(program))
        .find(|path| {
            std::fs::metadata(path).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
        .ok_or(())
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        // Also reaps all error and timeout exits; no detached reader threads.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn nonblocking(pipe: &impl AsRawFd) -> ProbeResult<()> {
    let fd = pipe.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(());
    }
    Ok(())
}

fn drain(
    pipe: &mut impl Read,
    mut collect: impl FnMut(&[u8]) -> ProbeResult<()>,
    deadline: Instant,
) -> ProbeResult<bool> {
    let mut buffer = [0; 8192];
    loop {
        if Instant::now() >= deadline {
            return Err(());
        }
        match pipe.read(&mut buffer) {
            Ok(0) => return Ok(true),
            Ok(count) => collect(&buffer[..count])?,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(()),
        }
    }
}

fn listing(recipe: &LaunchRecipe) -> ProbeResult<Vec<Value>> {
    let deadline = Instant::now() + TIMEOUT;
    let mut command = Command::new(executable(recipe)?);
    if Provider::is_interpreter(&recipe.program) {
        command.arg(recipe.arguments.first().ok_or(())?);
    }
    // Never forward prompts/launch flags or inherit the daemon's account environment.
    command
        .args(["agents", "--json"])
        .env_clear()
        .envs(
            recipe
                .environment
                .iter()
                .filter(|(name, _)| !crate::agent::is_session_variable(name)),
        )
        .current_dir(&recipe.working_directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in crate::account::launch_credential_overrides(recipe) {
        command.env_remove(name);
    }
    let mut child = {
        let _account = crate::account::registry::authorize_command(&command).map_err(|_| ())?;
        ChildGuard(command.spawn().map_err(|_| ())?)
    };
    let mut stdout = child.0.stdout.take().ok_or(())?;
    let mut stderr = child.0.stderr.take().ok_or(())?;
    nonblocking(&stdout)?;
    nonblocking(&stderr)?;
    let mut out = Vec::new();
    let mut error_bytes = 0;
    loop {
        let out_done = drain(
            &mut stdout,
            |bytes| {
                if out.len() + bytes.len() > MAX_BYTES {
                    return Err(());
                }
                out.extend_from_slice(bytes);
                Ok(())
            },
            deadline,
        )?;
        let err_done = drain(
            &mut stderr,
            |bytes| {
                error_bytes += bytes.len();
                if error_bytes > 64 * 1024 {
                    return Err(());
                }
                Ok(())
            },
            deadline,
        )?;
        if let Some(status) = child.0.try_wait().map_err(|_| ())? {
            if !status.success() {
                return Err(());
            }
            if out_done && err_done {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let rows: Vec<Value> = serde_json::from_slice(&out).map_err(|_| ())?;
    (rows.len() <= MAX_ROWS).then_some(rows).ok_or(())
}

pub(super) fn exact_session(recipe: &LaunchRecipe, pid: i32) -> ProbeResult<Option<String>> {
    session_for_process(&listing(recipe)?, pid)
}

fn session_for_process(rows: &[Value], pid: i32) -> ProbeResult<Option<String>> {
    let mut identity = None;
    for row in rows {
        if row["kind"] != "interactive" || row["pid"].as_i64() != Some(i64::from(pid)) {
            continue;
        }
        let id = row["sessionId"]
            .as_str()
            .filter(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
            .ok_or(())?;
        if identity.as_deref().is_some_and(|previous| previous != id) {
            return Err(());
        }
        identity = Some(id.to_owned());
    }
    Ok(identity)
}

pub(super) type ProcessCensus =
    BTreeMap<i32, (PathBuf, ActivityState, Option<String>, Option<String>)>;

pub(super) fn activity(census: &ProcessCensus, pid: i32, cwd: &Path) -> Option<ActivityState> {
    let (observed_cwd, state, _, _) = census.get(&pid)?;
    (observed_cwd == cwd).then_some(*state)
}

pub(super) fn title(census: &ProcessCensus, pid: i32, cwd: &Path) -> Option<String> {
    let (observed_cwd, _, title, _) = census.get(&pid)?;
    (observed_cwd == cwd).then(|| title.clone()).flatten()
}

pub(super) fn session<'a>(census: &'a ProcessCensus, pid: i32, cwd: &Path) -> Option<&'a str> {
    let (observed_cwd, _, _, session) = census.get(&pid)?;
    (observed_cwd == cwd)
        .then_some(session.as_deref())
        .flatten()
}

/// A sessions directory with more entries than this is not compared; the
/// census is then listed again on every check, as it would be without it.
const MAX_SESSION_FILES: usize = 4096;

/// The status files `claude agents --json` reads for an account: the CLI
/// keeps one per interactive process under `<config>/sessions/<pid>.json`,
/// and rewrites it whenever that process's status, name or session changes.
/// While these are unchanged, so is every row the listing would report for a
/// process that is still running, which is all the census is asked about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Inputs(BTreeMap<std::ffi::OsString, FileVersion>);

/// Which version of a file this is: replacing it changes the inode, and
/// writing it in place the change time, whatever the clock's resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileVersion {
    inode: u64,
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Inputs {
    pub(super) fn read(home: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let mut files = BTreeMap::new();
        for (index, entry) in std::fs::read_dir(home.join("sessions")).ok()?.enumerate() {
            if index == MAX_SESSION_FILES {
                return None;
            }
            let entry = entry.ok()?;
            let name = entry.file_name();
            if Path::new(&name)
                .extension()
                .is_none_or(|extension| extension != "json")
            {
                continue;
            }
            // Not followed: a link's target can change without the link.
            let metadata = entry.metadata().ok()?;
            files.insert(
                name,
                FileVersion {
                    inode: metadata.ino(),
                    length: metadata.len(),
                    modified: (metadata.mtime(), metadata.mtime_nsec()),
                    changed: (metadata.ctime(), metadata.ctime_nsec()),
                },
            );
        }
        Some(Self(files))
    }

    /// Whether the CLI keeps a status file for `pid`. This is what shows the
    /// installed CLI still reports through these files; one that does not
    /// would leave them unchanged while its sessions change.
    pub(super) fn tracks(&self, pid: i32) -> bool {
        self.0
            .contains_key(std::ffi::OsStr::new(&format!("{pid}.json")))
    }
}

pub(super) fn census(recipe: &LaunchRecipe, home: &Path) -> ProbeResult<ProcessCensus> {
    let rows = listing(recipe)?;
    let sessions = fs_safety::Root::open(&home.join("sessions")).ok();
    census_rows(&rows, sessions.as_ref())
}

/// `claude agents --json` can omit nameSource. Only use the process record
/// when it still describes the same name and session as the listing. A
/// rename or /resume can replace it between the two reads.
fn derived_name(sessions: Option<&fs_safety::Root>, pid: i32, row: &Value) -> bool {
    if !row["nameSource"].is_null() {
        return row["nameSource"] == "derived";
    }
    if !row["sessionId"].is_string() {
        return false;
    }
    sessions
        .and_then(|sessions| process_record(sessions, pid))
        .is_some_and(|record| {
            record["nameSource"] == "derived"
                && record["pid"] == pid
                && record["kind"] == "interactive"
                && record["sessionId"] == row["sessionId"]
                && record["name"] == row["name"]
        })
}

fn process_record(sessions: &fs_safety::Root, pid: i32) -> Option<Value> {
    const LIMIT: u64 = 16 * 1024;
    let mut file = fs_safety::open_beneath(sessions, Path::new(&format!("{pid}.json"))).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let bytes = fs_safety::read_bounded(&mut file, LIMIT).ok()?;
    if bytes.len() > LIMIT as usize {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
fn parse(bytes: &[u8]) -> ProbeResult<ProcessCensus> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| ())?;
    let rows = value.as_array().ok_or(())?;
    if rows.len() > MAX_ROWS {
        return Err(());
    }
    census_rows(rows, None)
}

fn census_rows(rows: &[Value], sessions: Option<&fs_safety::Root>) -> ProbeResult<ProcessCensus> {
    let mut census = ProcessCensus::new();
    for row in rows {
        // Background jobs have no authority over an unrelated interactive pane,
        // even when they run in the same directory.
        if row["kind"] == "background" {
            continue;
        }
        if row["kind"] != "interactive" {
            return Err(());
        }
        let pid = row["pid"]
            .as_i64()
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|pid| *pid > 0)
            .ok_or(())?;
        let cwd = PathBuf::from(row["cwd"].as_str().ok_or(())?);
        if !cwd.is_absolute() {
            return Err(());
        }
        let state = match row["status"].as_str() {
            Some("busy") => ActivityState::Working,
            Some("waiting") => ActivityState::Waiting,
            Some("idle") => ActivityState::Idle,
            // Its turn ended with a shell command still running.
            Some("shell") => ActivityState::LeftRunning,
            // A status from a later Claude Code says nothing of this row, and
            // leaves the others' as they are.
            Some(_) => ActivityState::Unknown,
            None => return Err(()),
        };
        let title = row["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty() && !derived_name(sessions, pid, row))
            .map(str::to_owned);
        let session = row["sessionId"]
            .as_str()
            .filter(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
            .map(str::to_owned);
        match census.entry(pid) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert((cwd, state, title, session));
            }
            std::collections::btree_map::Entry::Occupied(entry) => {
                if entry.get() != &(cwd, state, title, session) {
                    return Err(());
                }
            }
        }
    }
    Ok(census)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_matching_derived_name_is_omitted_from_the_listing() {
        let home = tempfile::tempdir().unwrap();
        let sessions = fs_safety::Root::open(home.path()).unwrap();
        let path = home.path().join("42.json");
        let row = serde_json::json!({
            "pid": 42, "kind": "interactive", "cwd": "/same", "status": "busy",
            "sessionId": "11111111-1111-4111-8111-111111111111", "name": "cagents-98"
        });
        let read = || census_rows(std::slice::from_ref(&row), Some(&sessions)).unwrap();
        let mut record = row.clone();
        record["nameSource"] = "derived".into();
        std::fs::write(&path, record.to_string()).unwrap();
        let census = read();
        let cwd = Path::new("/same");
        assert_eq!(title(&census, 42, cwd), None);
        assert_eq!(activity(&census, 42, cwd), Some(ActivityState::Working));
        assert_eq!(session(&census, 42, cwd), row["sessionId"].as_str());

        for (field, value) in [
            ("nameSource", Value::from("user")),
            ("name", Value::from("another-98")),
            ("pid", Value::from(43)),
            ("kind", Value::from("background")),
            (
                "sessionId",
                Value::from("22222222-2222-4222-8222-222222222222"),
            ),
        ] {
            let mut other = record.clone();
            other[field] = value;
            std::fs::write(&path, other.to_string()).unwrap();
            assert_eq!(title(&read(), 42, cwd).as_deref(), Some("cagents-98"));
        }
        let mut oversized = record.to_string();
        oversized.push_str(&" ".repeat(16 * 1024));
        std::fs::write(&path, oversized).unwrap();
        assert_eq!(title(&read(), 42, cwd).as_deref(), Some("cagents-98"));
        std::fs::write(&path, "{").unwrap();
        assert_eq!(title(&read(), 42, cwd).as_deref(), Some("cagents-98"));
    }

    #[test]
    fn conversation_names_are_scoped_to_the_exact_interactive_process() {
        let census = parse(
            br#"[
            {"cwd":"/same","kind":"interactive","pid":42,"status":"idle","name":"First task"},
            {"cwd":"/same","kind":"interactive","pid":43,"status":"busy","name":"Second task"},
            {"cwd":"/same","kind":"interactive","pid":44,"status":"idle"},
            {"cwd":"/same","kind":"interactive","pid":46,"status":"idle","name":"random","nameSource":"derived"}
        ]"#,
        )
        .unwrap();
        assert_eq!(
            title(&census, 42, Path::new("/same")).as_deref(),
            Some("First task")
        );
        assert_eq!(
            title(&census, 43, Path::new("/same")).as_deref(),
            Some("Second task")
        );
        assert_eq!(title(&census, 44, Path::new("/same")), None);
        assert_eq!(title(&census, 42, Path::new("/elsewhere")), None);
        assert_eq!(title(&census, 45, Path::new("/same")), None);
        assert_eq!(title(&census, 46, Path::new("/same")), None);
    }

    #[test]
    fn interactive_activity_is_scoped_to_pid_not_background_jobs_or_shared_cwd() {
        let census = parse(
            br#"[
            {"cwd":"/a","kind":"background","state":"blocked"},
            {"cwd":"/a","kind":"interactive","pid":42,"status":"idle"},
            {"cwd":"/a","kind":"interactive","pid":43,"status":"busy"},
            {"cwd":"/a","kind":"interactive","pid":44,"status":"waiting"}
        ]"#,
        )
        .unwrap();
        assert_eq!(
            activity(&census, 42, Path::new("/a")),
            Some(ActivityState::Idle)
        );
        assert_eq!(
            activity(&census, 43, Path::new("/a")),
            Some(ActivityState::Working)
        );
        assert_eq!(
            activity(&census, 44, Path::new("/a")),
            Some(ActivityState::Waiting)
        );
        // A just-launched process absent from the cached account listing cannot
        // inherit another pane's state, nor can a reused PID in another cwd.
        assert_eq!(activity(&census, 45, Path::new("/a")), None);
        assert_eq!(activity(&census, 43, Path::new("/elsewhere")), None);
    }

    #[test]
    fn a_command_left_running_is_not_idle() {
        let census =
            parse(br#"[{"cwd":"/a","kind":"interactive","pid":42,"status":"shell"}]"#).unwrap();
        assert_eq!(
            activity(&census, 42, Path::new("/a")),
            Some(ActivityState::LeftRunning)
        );
    }

    /// A later Claude Code's status leaves only its own row unknown.
    #[test]
    fn an_unsupported_status_leaves_the_other_rows_known() {
        let census = parse(
            br#"[
            {"cwd":"/a","kind":"interactive","pid":42,"status":"busy"},
            {"cwd":"/a","kind":"interactive","pid":43,"status":"new-status"}
        ]"#,
        )
        .unwrap();
        assert_eq!(
            activity(&census, 42, Path::new("/a")),
            Some(ActivityState::Working)
        );
        assert_eq!(
            activity(&census, 43, Path::new("/a")),
            Some(ActivityState::Unknown)
        );
        // One that names no status is no census this can read.
        assert!(parse(br#"[{"cwd":"/a","kind":"interactive","pid":42}]"#).is_err());
    }

    #[test]
    fn exact_identity_requires_matching_interactive_pid_not_directory_or_recency() {
        let rows = vec![
            serde_json::json!({"kind":"interactive","pid":41,"cwd":"/same","sessionId":"11111111-1111-4111-8111-111111111111"}),
            serde_json::json!({"kind":"interactive","pid":42,"cwd":"/same","sessionId":"22222222-2222-4222-8222-222222222222"}),
            serde_json::json!({"kind":"background","pid":42,"sessionId":"33333333-3333-4333-8333-333333333333"}),
        ];
        assert_eq!(
            session_for_process(&rows, 42).unwrap().as_deref(),
            Some("22222222-2222-4222-8222-222222222222")
        );
        assert_eq!(session_for_process(&rows, 43).unwrap(), None);
        let mut ambiguous = rows;
        ambiguous.push(serde_json::json!({"kind":"interactive","pid":42,"sessionId":"44444444-4444-4444-8444-444444444444"}));
        assert!(session_for_process(&ambiguous, 42).is_err());
    }
}
