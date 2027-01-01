//! The processes a conversation's Cagents helper left behind when it died, and
//! ending them for a person who closes that conversation.
//!
//! A helper leads its own session and starts its provider as the leader of a
//! process group inside it. While anything is left in that session or group,
//! the conversation can still run, so Close refuses it
//! (`chat::runtime::retained_actor_abandoned` and
//! `chat::runtime::codex_execution_abandoned` in the daemon's native chat
//! crate look for the same
//! members as [`census`]). The person can then end them here, rather than in
//! a shell. One case differs: for a retained Claude actor whose helper or
//! provider PID another process now holds, Close still counts that process's
//! session or group, which this census leaves out, so ending cannot clear it.
//!
//! Membership is the proof that a process is the conversation's. Linux never
//! hands out a PID while a process still uses it as a process-group or
//! session ID, so while the helper's session or the provider's group has a
//! member, its ID is still theirs. Only once one empties can its ID be reused,
//! by a process that is then alive under that PID with another start time;
//! whatever is in a session or group of that ID is then that process's, and
//! not counted at all. A member is proved only when its ID's original process
//! is still that process or no process has that PID, it started no earlier
//! than that original did, and it runs as this user. Anything else in the
//! session or group is named and still holds the conversation, but is never
//! signalled.
//!
//! The Linux census follows the membership rules above. Darwin census
//! requires the recorded leader still to have its exact start time before
//! authorizing signals. A reaped leader leaves a numeric ID whose generation
//! cannot be checked, and a vanished session does not prove detached work
//! never left that session.
//!
//! Ending signals only the processes the person was shown and chose to end,
//! each as it was when shown: its PID and its start time. It pins each with
//! a pidfd and reads it again before signalling it, so a PID that changed
//! hands since fails that reading, and a pidfd can never signal another
//! process on Linux. Darwin opens the recorded epoch with a kqueue pin and
//! has the check-to-signal interval documented by `PinnedProcess`. A process
//! found since is shown before anything ends it.
use crate::{agent::Provider, daemon::holder_registry::Process, pinned_process::PinnedProcess};
use std::{
    io,
    os::fd::AsRawFd,
    time::{Duration, Instant},
};

/// A process left in a lost helper's session or its provider's group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Survivor {
    pub pid: i32,
    pub start: u64,
    pub group: i32,
    pub session: i32,
    /// It has exited and waits for its parent to collect it: it can't run,
    /// but it still occupies its group until it is collected.
    pub zombie: bool,
    /// The executable's short name, as `ps` shows it.
    pub name: String,
    /// Its command line, if it still shows one.
    pub command: String,
    /// Whether membership proves it is this conversation's, so that ending
    /// it is safe (see the module documentation).
    pub proved: bool,
}

#[cfg(target_os = "macos")]
#[path = "lost_processes/darwin.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "lost_processes/linux.rs"]
mod platform;

#[cfg(all(feature = "host", target_os = "linux"))]
pub use platform::each_ended;
#[cfg(target_os = "macos")]
pub use platform::listener_providers;
pub use platform::{census, listener_census, provider_given, writer_of};

/// Whether a process with this `environment` was started with `authority`, as
/// a provider is and everything that it starts.
fn has_authority<'a>(environment: impl IntoIterator<Item = &'a [u8]>, authority: &str) -> bool {
    let given = format!("{}={authority}", crate::agent_execution::AUTHORITY_ENV);
    environment
        .into_iter()
        .any(|entry| entry == given.as_bytes())
}

/// A saved conversation whose last process left no record of itself.
pub struct Unrecorded<'a> {
    pub provider: Provider,
    pub conversation: uuid::Uuid,
    /// The folder the conversation runs in, which its provider never leaves.
    pub folder: &'a std::path::Path,
    /// What its last provider was given to act for it, where that is known.
    pub authority: Option<&'a str>,
    /// Whether another conversation's provider was given this.
    pub given_elsewhere: &'a dyn Fn(&str) -> bool,
}

/// What one of this user's processes shows of itself. What it hides is `None`.
struct Seen<'a> {
    executable: Option<&'a std::path::Path>,
    /// Its own name first.
    arguments: &'a [&'a [u8]],
    environment: Option<&'a [&'a [u8]]>,
    folder: Option<&'a std::path::Path>,
}

impl Unrecorded<'_> {
    /// Whether the process `seen` may write to this conversation: it names it,
    /// or it is a provider cagents started that isn't known to be another
    /// conversation's. A conversation can change its ID while it runs, so one
    /// that names another conversation still counts by what it was given, or
    /// where that is unknown by the folder it works in.
    fn may_be_written_by(&self, seen: &Seen<'_>) -> bool {
        let provider = self.provider;
        // One that hides what it runs can still say what it was called.
        let program = seen.executable.or_else(|| {
            let name = seen.arguments.first()?;
            Some(std::path::Path::new(std::str::from_utf8(name).ok()?))
        });
        // Claude Code under Node wrote its name over what it was given.
        let titled = program.is_some_and(|program| {
            crate::upgrade::titled_provider(provider, program, seen.arguments)
        });
        let runs = titled
            || program.is_some_and(|program| {
                crate::upgrade::runs_provider(provider, program, seen.arguments)
            });
        if (runs || seen.executable.is_none())
            && crate::upgrade::opens_conversation(provider, self.conversation, seen.arguments)
        {
            return true;
        }
        if !runs {
            return false;
        }
        let Some(environment) = seen.environment else {
            return true;
        };
        let given = environment.iter().find_map(|entry| {
            entry
                .strip_prefix(crate::agent_execution::AUTHORITY_ENV.as_bytes())?
                .strip_prefix(b"=")
        });
        let here = seen.folder.is_none_or(|folder| folder == self.folder);
        // A person's own, which names no conversation or can't say which.
        let Some(given) = given else {
            return titled && here;
        };
        match std::str::from_utf8(given) {
            Ok(given) if self.authority == Some(given) => true,
            Ok(given) if (self.given_elsewhere)(given) => false,
            _ => here,
        }
    }
}

/// The writer among those `found`, or else that one of the processes `unread`
/// could be it.
fn writer_among(found: Vec<Survivor>, unread: Option<String>) -> Result<Option<Survivor>, String> {
    match (found.into_iter().next(), unread) {
        (None, Some(unread)) => Err(unread),
        (writer, _) => Ok(writer),
    }
}

/// Whether a process with this `environment` is a command that `provider` ran.
fn is_command_of<'a>(environment: impl IntoIterator<Item = &'a [u8]>, provider: Provider) -> bool {
    provider.marks_its_commands_with().is_some_and(|mark| {
        environment
            .into_iter()
            .any(|entry| entry.split(|byte| *byte == b'=').next() == Some(mark.as_bytes()))
    })
}

/// Trim the command line to what can be shown in the close dialog.
fn command_for_display(argv: &[u8]) -> String {
    const COMMAND_CHARS: usize = 160;
    let argv = argv.strip_suffix(b"\0").unwrap_or(argv);
    let line = String::from_utf8_lossy(argv).replace('\0', " ");
    match line.char_indices().nth(COMMAND_CHARS) {
        Some((end, _)) => format!("{}\u{2026}", &line[..end]),
        None => line,
    }
}

/// How long a process asked to stop gets before it is killed.
const TERMINATION_GRACE: Duration = Duration::from_secs(2);
/// How long ending waits, in all, for what it ended to be collected.
const ENDING_LIMIT: Duration = Duration::from_secs(10);

/// Ends each survivor `scan` finds that is proved and `chosen`, by its PID
/// and start time, then returns everything still left.
///
/// Each is asked to stop with SIGTERM, then killed if it is still running
/// after a short grace. The scan is repeated until none of them is left or
/// the limit passes. Unproved survivors, and any not chosen, are never
/// signalled; they stay in what is returned, for the person to see.
pub fn end(
    mut scan: impl FnMut() -> Result<Vec<Survivor>, String>,
    chosen: &[(i32, u64)],
) -> Result<Vec<Survivor>, String> {
    let deadline = Instant::now() + ENDING_LIMIT;
    let ends =
        |survivor: &&Survivor| survivor.proved && chosen.contains(&(survivor.pid, survivor.start));
    loop {
        let found = scan()?;
        let running: Vec<&Survivor> = found
            .iter()
            .filter(ends)
            .filter(|survivor| !survivor.zombie)
            .collect();
        let collecting = found.iter().filter(ends).any(|survivor| survivor.zombie);
        if (running.is_empty() && !collecting) || Instant::now() >= deadline {
            return Ok(found);
        }
        if running.is_empty() {
            // Its parent, or init once that has gone, collects it shortly.
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        let mut pinned = Vec::with_capacity(running.len());
        for survivor in running {
            if let Some(process) = Pinned::open(survivor)? {
                pinned.push(process);
            }
        }
        if pinned.is_empty() {
            // Each exited or changed between the scan and the pin; the next
            // scan says which, without spinning on /proc meanwhile.
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        for process in &pinned {
            process.signal(libc::SIGTERM)?;
        }
        let left = wait_for_exit(pinned, TERMINATION_GRACE)?;
        for process in &left {
            process.signal(libc::SIGKILL)?;
        }
        wait_for_exit(left, TERMINATION_GRACE)?;
    }
}

/// A survivor held by a pin for its recorded start time.
struct Pinned {
    process: PinnedProcess,
    pid: i32,
}

impl Pinned {
    /// Pins `survivor` if it is still the process the scan found, in the same
    /// group and session. `None` once it has gone or changed.
    fn open(survivor: &Survivor) -> Result<Option<Self>, String> {
        Ok(platform::pin_matching(survivor)?.map(|process| Self {
            process,
            pid: survivor.pid,
        }))
    }

    fn signal(&self, signal: i32) -> Result<(), String> {
        // `Ok(false)`: it has already exited.
        self.process
            .signal(signal)
            .map(drop)
            .map_err(|error| format!("Cannot end process {}: {error}", self.pid))
    }
}

/// Waits up to `limit` for every pinned process to exit, and returns those
/// still running.
fn wait_for_exit(mut pinned: Vec<Pinned>, limit: Duration) -> Result<Vec<Pinned>, String> {
    let deadline = Instant::now() + limit;
    while !pinned.is_empty() {
        let mut polled: Vec<libc::pollfd> = pinned
            .iter()
            .map(|process| libc::pollfd {
                fd: process.process.exit_readiness().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        // SAFETY: `polled` holds initialized pollfds for descriptors that
        // `pinned` keeps open for the duration of the call.
        let ready = unsafe {
            libc::poll(
                polled.as_mut_ptr(),
                polled.len() as libc::nfds_t,
                remaining.as_millis().min(i32::MAX as u128) as i32,
            )
        };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("Cannot wait for ended processes: {error}"));
        }
        let mut remaining = Vec::with_capacity(pinned.len());
        for (process, polled) in pinned.into_iter().zip(&polled) {
            // Only a readiness that reports an exit removes a process; an
            // invalid or failed descriptor proves nothing.
            if polled.revents == 0
                || !process
                    .process
                    .exited()
                    .map_err(|error| format!("Cannot wait for ended processes: {error}"))?
            {
                remaining.push(process);
            }
        }
        pinned = remaining;
    }
    Ok(pinned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const CONVERSATION: &str = "2f0c4a52-7a5e-4b0e-9a53-0d5c0ac5b3a1";
    const ANOTHER: &str = "9b2f6a10-1c3d-4e5f-8a7b-6c5d4e3f2a1b";

    /// Whether a process may write to the conversation, by what it shows.
    fn may_write(
        executable: Option<&str>,
        arguments: &[&str],
        environment: Option<&[&str]>,
        folder: Option<&str>,
    ) -> bool {
        may_be(Provider::Claude, executable, arguments, environment, folder)
    }

    fn may_be(
        provider: Provider,
        executable: Option<&str>,
        arguments: &[&str],
        environment: Option<&[&str]>,
        folder: Option<&str>,
    ) -> bool {
        let arguments: Vec<&[u8]> = arguments.iter().map(|it| it.as_bytes()).collect();
        let environment: Option<Vec<&[u8]>> =
            environment.map(|it| it.iter().map(|it| it.as_bytes()).collect());
        Unrecorded {
            provider,
            conversation: CONVERSATION.parse().unwrap(),
            folder: Path::new("/project"),
            authority: Some("ours"),
            given_elsewhere: &|given| given == "theirs",
        }
        .may_be_written_by(&Seen {
            executable: executable.map(Path::new),
            arguments: &arguments,
            environment: environment.as_deref(),
            folder: folder.map(Path::new),
        })
    }

    #[test]
    fn only_a_provider_that_may_be_the_conversations_writes_to_it() {
        let claude = Some("/usr/bin/claude");
        let given = |by: &str| format!("{}={by}", crate::agent_execution::AUTHORITY_ENV);
        let (ours, theirs, unknown) = (given("ours"), given("theirs"), given("unknown"));
        let (ours, theirs, unknown) = ([ours.as_str()], [theirs.as_str()], [unknown.as_str()]);
        let (here, elsewhere) = (Some("/project"), Some("/elsewhere"));
        let resumes = ["claude", "--print", "--resume", CONVERSATION];
        let another = ["claude", "--print", "--resume", ANOTHER];

        // It names the conversation, whoever started it and wherever it is.
        for environment in [&ours, &theirs, &unknown] {
            assert!(may_write(claude, &resumes, Some(environment), elsewhere));
        }
        assert!(may_write(claude, &resumes, Some(&[]), here));
        assert!(may_write(None, &resumes, None, None));
        // It names another, which the conversation may have been called.
        assert!(may_write(claude, &another, Some(&ours), here));
        assert!(!may_write(claude, &another, Some(&theirs), here));
        assert!(may_write(claude, &another, Some(&unknown), here));
        assert!(may_write(claude, &another, Some(&unknown), None));
        assert!(!may_write(claude, &another, Some(&unknown), elsewhere));
        // A provider that hides what it was given.
        assert!(may_write(claude, &["claude"], None, elsewhere));
        assert!(may_write(None, &["claude"], None, None));
        // A person's own, and what an agent left running.
        assert!(!may_write(claude, &["claude"], Some(&["HOME=/home"]), here));
        let server = ["python3", "-m", "http.server"];
        assert!(!may_write(
            Some("/usr/bin/python3"),
            &server,
            Some(&ours),
            here
        ));
        let search = ["grep", "--resume", CONVERSATION];
        assert!(!may_write(Some("/usr/bin/grep"), &search, Some(&[]), here));
        assert!(!may_write(None, &["ssh", "host"], None, None));
    }

    /// What each provider's process is called while it runs, which its
    /// launcher and its own update decide.
    #[test]
    fn a_provider_is_known_by_the_program_it_really_runs() {
        let ours = format!("{}=ours", crate::agent_execution::AUTHORITY_ENV);
        let (ours, here) = ([ours.as_str()], Some("/project"));
        for (provider, program) in [
            (Provider::Muse, "/home/u/.local/bin/muse-bin-1.5.5"),
            (
                Provider::Muse,
                "/home/u/.local/bin/muse-bin-1.5.5 (deleted)",
            ),
            (Provider::Antigravity, "/home/u/.local/bin/agy"),
            (
                Provider::Antigravity,
                "/home/u/.local/bin/agy.1796805072752607272.old (deleted)",
            ),
            (Provider::Omp, "/home/u/.local/bin/omp"),
            (Provider::Omp, "/home/u/.local/bin/omp.77.0a1b2c.bak"),
            (
                Provider::Claude,
                "/home/u/.local/share/claude/versions/2.1.354",
            ),
        ] {
            let runs = |arguments: &[&str], environment: &[&str]| {
                may_be(provider, Some(program), arguments, Some(environment), here)
            };
            assert!(runs(&[program, "acp"], &ours), "{program}");
            assert!(!runs(&[program], &[]), "{program}");
        }
        let muse = Some("/home/u/.local/bin/muse-bin-1.5.5");
        let resumes = ["muse", "resume", CONVERSATION];
        assert!(may_be(Provider::Muse, muse, &resumes, Some(&[]), None));

        // Python runs the script Mistral Vibe's package installs.
        let (python, vibe) = (Some("/usr/bin/python3.13"), "/home/u/.local/bin/vibe-acp");
        let serves = ["python3", vibe];
        assert!(may_be(Provider::Vibe, python, &serves, Some(&ours), here));
        assert!(!may_be(Provider::Vibe, python, &serves, Some(&[]), here));
        let other = ["python3", "/home/u/.local/bin/other"];
        assert!(!may_be(Provider::Vibe, python, &other, Some(&ours), here));

        // Under Node, Claude Code wrote its name over what it was given.
        let (node, titled) = (Some("/usr/bin/node"), ["claude", "", ""]);
        assert!(may_write(node, &titled, Some(&ours), here));
        assert!(may_write(node, &titled, Some(&[]), here));
        assert!(!may_write(node, &titled, Some(&[]), Some("/elsewhere")));
        assert!(!may_write(node, &["node", "server.js"], Some(&ours), here));
    }
}
