//! What a person reads when an update that was interrupted earlier keeps an
//! installation from going on.
//!
//! The version it stopped at can't be relied on to get past it: starting that
//! version can lose a conversation only the update names, and its own command
//! doesn't look for running agents. An installer does, and asks before it sets
//! the update aside, so running one is the only way named here. It is named
//! only while nothing uses the update, as a second agent could start in a chat
//! otherwise.
use super::*;
use crate::{
    terminal_ipc::StartupState,
    upgrade::{
        InstallerAsks, OldService,
        handoff::{CheckpointStatus, Phase, Store},
    },
};
use std::io::{BufRead, BufReader};

const HASNT_FINISHED: &str = "An update of Cagents hasn't finished, and Cagents is running or still updating. Your chats are kept. Wait until it has finished, then try again.";

/// Whether the process that asks holds the launch fence and the update job
/// lease itself. Anyone else's mean that an update is at work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Locks {
    Held,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Use {
    /// Nothing runs that could still finish the update or write to its chats,
    /// except agents it left behind.
    Nobody,
    /// A daemon that couldn't restore the update keeps what it adopted. It
    /// doesn't resolve this by waiting, and refuses to stop. After a restart of
    /// the computer an installer ends it, once the person said yes.
    RecoveryOnly,
    /// A daemon that finished starting, which an installer replaces as usual.
    Serving,
    /// An updater, or a daemon that is still starting or can't be asked.
    AtWork,
    /// Something could use it, as this says why nobody can tell.
    Unclear(String),
}

#[derive(Debug)]
struct Interrupted {
    another_boot: bool,
    /// [`finished_by_new_version`], so an installer asks nothing about it.
    unasked: bool,
    used_by: Use,
    /// Whether an installer put cagents, and so can replace it.
    installed: bool,
}

/// `error` for a person whose update stopped in `phase`, with the steps past
/// it where they are safe. It is `error` alone where the checkpoint is in
/// another phase, as its cause is unknown then, and where `program` isn't in an
/// installation that an installer can replace.
pub(crate) fn explain(
    error: impl std::fmt::Display,
    phase: Phase,
    program: &Path,
    locks: Locks,
) -> String {
    match Interrupted::observe(phase, program, locks) {
        Ok(Some(update)) => match update.way_out() {
            Some(way_out) => format!("{way_out} ({error})"),
            None => error.to_string(),
        },
        Ok(None) => error.to_string(),
        Err(unread) => {
            tracing::warn!(%unread, "cannot tell what an interrupted update left");
            match way_past_an_unreadable_update(program, locks) {
                Some(way_out) => format!("{way_out} ({error})"),
                None => error.to_string(),
            }
        }
    }
}

/// An installer can't ask about a checkpoint that it can't read, but the
/// selected version's own command sets one aside, unless its file is unsafe or
/// too large. `None` before 0.2.20, whose command fails after a restart of the
/// computer and doesn't look for running agents. Also on macOS, where the
/// reservation of an update in this boot needs the checkpoint to be readable.
fn way_past_an_unreadable_update(program: &Path, locks: Locks) -> Option<String> {
    if cfg!(target_os = "macos") {
        return None;
    }
    let store = Store::existing().ok()??;
    store.read_bytes().ok()??;
    let selected = locate(&locate(program).ok()?.prefix.join("current/bin/cagents")).ok()?;
    let version = Version::parse(&selected.version).ok()?;
    if store.checkpoint_status().is_ok()
        || Version::new(version.major, version.minor, version.patch) < Version::new(0, 2, 20)
        || Use::observe(program, locks) != Use::Nobody
    {
        return None;
    }
    Some(format!(
        "Cagents can't read what an earlier update saved, so another one can't be installed yet. First make sure that no other computer that uses this data is running or updating Cagents. Then run `{} daemon abandon-upgrade --yes` in a terminal, which keeps the file under another name, and try again.",
        selected_command(program)
    ))
}

/// Whether the version being installed finishes this update and reopens its
/// chats. A daemon refuses to start without the terminals an update promised
/// to keep, which a restart of the computer ended.
fn finished_by_new_version(checkpoint: &CheckpointStatus, restarted: bool) -> bool {
    checkpoint.phase == Phase::Ready && !(checkpoint.promises_terminals && restarted)
}

/// The command of the version that is selected when the person runs it.
fn selected_command(program: &Path) -> String {
    locate(program).map_or_else(
        |_| "cagents".into(),
        |layout| {
            crate::process::shell_quote(
                &layout.prefix.join("current/bin/cagents").to_string_lossy(),
            )
        },
    )
}

impl Use {
    /// Creates nothing. A restart of the computer removes the runtime files,
    /// and one that is missing is one that nobody holds.
    fn observe(program: &Path, locks: Locks) -> Self {
        let paths = match crate::daemon::RuntimePaths::discover() {
            Ok(paths) => paths,
            Err(error) => return Self::Unclear(error.to_string()),
        };
        // An installer's own fence is inherited by the command it runs.
        if locks == Locks::Unknown {
            let fenced = crate::instance::validate_stage_guard().is_err().then(|| {
                crate::instance::update_fence_path()
                    .and_then(|fence| crate::instance::private_lock_is_held(&fence))
            });
            match fenced {
                Some(Ok(true)) => return Self::AtWork,
                Some(Err(error)) => return Self::Unclear(error.to_string()),
                Some(Ok(false)) | None if job_runs(program) => return Self::AtWork,
                Some(Ok(false)) | None => (),
            }
        }
        match crate::daemon::HostLease::is_held(&paths) {
            Ok(false) => (),
            Ok(true) => {
                return match recovery::serving_state() {
                    Some(StartupState::Retained { .. }) => Self::RecoveryOnly,
                    Some(StartupState::Ready) => Self::Serving,
                    Some(StartupState::Restoring { .. }) | None => Self::AtWork,
                };
            }
            Err(error) => return Self::Unclear(error.to_string()),
        }
        match crate::instance::state_claim::daemon_served_elsewhere(&paths.lock) {
            Ok(None) => Self::Nobody,
            Ok(Some(user)) if user.served_elsewhere() => Self::AtWork,
            Ok(Some(user)) => Self::Unclear(user.to_string()),
            Err(error) => Self::Unclear(error.to_string()),
        }
    }
}

impl Interrupted {
    fn observe(phase: Phase, program: &Path, locks: Locks) -> Result<Option<Self>, String> {
        let Some(store) = Store::existing()? else {
            return Ok(None);
        };
        let Some(checkpoint) = store
            .checkpoint_status()?
            .filter(|checkpoint| checkpoint.phase == phase)
        else {
            return Ok(None);
        };
        let another_boot = checkpoint.is_from_another_boot()?;
        Ok(Some(Self {
            another_boot,
            unasked: finished_by_new_version(&checkpoint, another_boot),
            used_by: Use::observe(program, locks),
            installed: locate(program).is_ok(),
        }))
    }

    fn way_out(&self) -> Option<String> {
        match &self.used_by {
            Use::Serving | Use::AtWork => return Some(HASNT_FINISHED.into()),
            Use::Unclear(why) => {
                let first = if self.another_boot {
                    "Fix"
                } else {
                    "Restart this computer, then try again. If you read this again, fix"
                };
                return Some(format!(
                    "An update of Cagents was interrupted, and Cagents couldn't check whether anything still uses it. Your chats are kept. {first} what couldn't be checked, then try again: {why}"
                ));
            }
            Use::Nobody | Use::RecoveryOnly => (),
        }
        if !self.installed {
            return None;
        }
        let steps = self.steps();
        let steps = match steps.as_slice() {
            [step] => format!("To go on: {step}"),
            steps => steps.iter().enumerate().fold(
                String::from("To go on, do these steps in order:"),
                |text, (index, step)| format!("{text} {}. {step}", index + 1),
            ),
        };
        Some(format!(
            "An update of Cagents was interrupted, so another one can't be installed yet. Your chats are kept. {steps}"
        ))
    }

    /// None of them starts the version the update stopped at, which can lose a
    /// conversation or bring up a background service that is in the way.
    fn steps(&self) -> Vec<String> {
        let mut steps = Vec::new();
        if self.used_by == Use::RecoveryOnly && !self.another_boot {
            steps.push(
                "Restart this computer, as agents could still be running in your chats.".into(),
            );
        }
        if self.another_boot {
            steps.push(
                "Make sure that no other computer that uses this data is running or updating Cagents."
                    .into(),
            );
        }
        let option = crate::upgrade::SET_ASIDE_INTERRUPTED_UPDATE;
        // After a restart, the service is there again.
        let ends_service = self.used_by == Use::RecoveryOnly && self.another_boot;
        steps.push(if ends_service {
            "Run the installer in a terminal, as cagents.carsonburke.com/docs/installation/ describes, and answer y when it asks whether to end the old background service and set the interrupted update aside. It doesn't ask with --stage-only, so leave that out.".into()
        } else if self.unasked {
            // The new version was to finish it, and that didn't work.
            format!(
                "Run the installer again the same way in a terminal, but with {option} and without --stage-only. If you pipe it to sh, end with: sh -s -- {option}. If you opened an AppImage, cagents.carsonburke.com/docs/installation/ says how to run the installer."
            )
        } else {
            format!(
                "Run the installer in a terminal, as cagents.carsonburke.com/docs/installation/ describes, and answer y if it asks whether to set the interrupted update aside. If it can't ask, add {option}. It doesn't ask with --stage-only, so leave that out."
            )
        });
        steps
    }
}

/// What an installer does, before it closes or changes anything, about an
/// update that keeps the new version from starting. Returns whether the update
/// was set aside; an error ends the installation with nothing changed.
///
/// `prefix` is the installation to replace. `agreed` stands for the person's
/// answer, which answers for nothing that could still be at work, nor for
/// ending the update's background service. It also sets an update aside that
/// the new version would finish, which nobody is asked about, as that version
/// may have failed to. With `ignoring_agents` the person also said, after a
/// restart of the computer, that no program which can't be told is an agent in
/// a chat.
pub fn settle_for_installer(
    prefix: &Path,
    agreed: bool,
    ignoring_agents: bool,
) -> Result<bool, String> {
    settle_for_installer_with(prefix, agreed, ignoring_agents, ask_in_terminal)
}

pub(crate) fn settle_for_installer_with(
    prefix: &Path,
    agreed: bool,
    ignoring_agents: bool,
    ask: impl FnOnce(&str) -> io::Result<Option<String>>,
) -> Result<bool, String> {
    let program = prefix.join("current/bin/cagents");
    let Some(InTheWay {
        digest,
        asks,
        unasked,
        service,
    }) = in_an_installers_way(&program, agreed, ignoring_agents)?
    else {
        return Ok(false);
    };
    // The option says nothing about a service.
    if !agreed || service.is_some() {
        let question = service.as_ref().map_or_else(
            || "An update of Cagents was interrupted. Set it aside and go on installing? Your chats are kept; agents that were cut off can be continued (Codex agents once you open Cagents again). [y/N] ".into(),
            OldService::question,
        );
        let answer = ask(&question).map_err(|error| {
            format!("Nothing was changed, as your answer couldn't be read. ({error})")
        })?;
        let Some(answer) = answer else {
            if service.is_some() {
                return Err(with_option("An update of Cagents was interrupted, and its old background service has to be ended first, so nothing was changed. Your chats are kept, and agents that were cut off can be continued (Codex agents once you open Cagents again). Run the installer again the same way in a terminal, and answer y when it asks.".into(), unasked));
            }
            return Err(format!(
                "An update of Cagents was interrupted, so nothing was changed. Your chats are kept, and agents that were cut off can be continued (Codex agents once you open Cagents again). To set the update aside and go on installing, run the installer again the same way and add {option}. If you pipe it to sh, end with: sh -s -- {option}",
                option = crate::upgrade::SET_ASIDE_INTERRUPTED_UPDATE
            ));
        };
        if !["y", "yes"]
            .iter()
            .any(|yes| answer.trim().eq_ignore_ascii_case(yes))
        {
            return Err(
                "Nothing was changed. Run the installer again when you want to go on.".into(),
            );
        }
    }
    let ends_service = service.is_some();
    service
        .map_or(Ok(()), OldService::end)
        // It checks all of this again, under the locks that keep it so.
        .and_then(|()| {
            crate::upgrade::abandon_for_installer(&digest, &program, asks).map_err(|refusal| {
                if ends_service {
                    crate::upgrade::after_ending(refusal)
                } else {
                    refusal
                }
            })
        })
        .map_err(|refusal| with_option(refusal, unasked))?;
    Ok(true)
}

/// A checkpoint that an installer can set aside, as nothing uses it except a
/// service that the installer can end.
struct InTheWay {
    digest: String,
    /// What to ask about agent programs from before.
    asks: InstallerAsks,
    /// [`finished_by_new_version`].
    unasked: bool,
    service: Option<OldService>,
}

/// `refusal`, which says to run the installer again. Without the option that
/// one wouldn't ask about an `unasked` update and would leave it in place.
fn with_option(refusal: String, unasked: bool) -> String {
    if unasked {
        format!(
            "{refusal} Add {} again when you do, as the installer may not ask.",
            crate::upgrade::SET_ASIDE_INTERRUPTED_UPDATE
        )
    } else {
        refusal
    }
}

/// The checkpoint that keeps the version being installed from starting, or
/// that the person `agreed` to set aside anyway, if nothing uses it.
fn in_an_installers_way(
    program: &Path,
    agreed: bool,
    ignoring_agents: bool,
) -> Result<Option<InTheWay>, String> {
    let checkpoint = Store::observe_existing()
        .and_then(|store| store.map_or(Ok(None), |store| store.checkpoint_status()));
    let checkpoint = match checkpoint {
        Ok(Some(checkpoint)) => checkpoint,
        Ok(None) => return Ok(None),
        // The installation itself refuses one it can't read, and says why.
        Err(unread) => {
            tracing::warn!(%unread, "cannot tell whether an update was interrupted");
            return Ok(None);
        }
    };
    let restarted = checkpoint.is_from_another_boot()?;
    let used_by = Use::observe(program, Locks::Unknown);
    // No new version can finish it while such a service holds it.
    let unasked = finished_by_new_version(&checkpoint, restarted)
        && !(restarted && used_by == Use::RecoveryOnly);
    if unasked && !agreed {
        return Ok(None);
    }
    let asks = match (restarted, ignoring_agents) {
        (false, _) => InstallerAsks::Restart,
        (true, false) => InstallerAsks::Close,
        (true, true) => InstallerAsks::CloseKnown,
    };
    // Without a runtime directory nothing can be installed, for this reason.
    crate::daemon::RuntimePaths::discover().map_err(|error| error.to_string())?;
    let refusal = match used_by {
        Use::Nobody => match crate::upgrade::refuse_left_running(asks) {
            Ok(()) => {
                return Ok(Some(InTheWay {
                    digest: checkpoint.digest,
                    asks,
                    unasked,
                    service: None,
                }));
            }
            Err(refusal) => refusal,
        },
        Use::Serving => return Ok(None),
        Use::AtWork => return Err(HASNT_FINISHED.into()),
        // After a restart, what is in the way is there again.
        Use::RecoveryOnly if restarted => {
            let service = locate(program)
                .map_err(|error| {
                    format!("An update of Cagents was interrupted, and its old background service can't be ended, so nothing was changed. Your chats are kept. ({error})")
                })
                .and_then(|selected| {
                    OldService::find(&selected.version_root.join("bin/cagentsd"), asks)
                });
            match service {
                Ok(service) => {
                    return Ok(Some(InTheWay {
                        digest: checkpoint.digest,
                        asks,
                        unasked,
                        service: Some(service),
                    }));
                }
                Err(refusal) => refusal,
            }
        }
        Use::Unclear(why) if restarted => {
            format!(
                "An update of Cagents was interrupted, and something could still use your chats, so nothing was changed. Your chats are kept. {why} Once that is resolved, run the installer again."
            )
        }
        Use::RecoveryOnly => {
            format!(
                "An update of Cagents was interrupted, and agents could still be running in your chats, so nothing was changed. Your chats are kept. {}",
                crate::upgrade::RESTART_AND_INSTALL
            )
        }
        Use::Unclear(why) => {
            format!(
                "An update of Cagents was interrupted, and something could still use your chats, so nothing was changed. Your chats are kept. {} ({why})",
                crate::upgrade::RESTART_AND_INSTALL
            )
        }
    };
    Err(with_option(refusal, unasked))
}

/// Asks on the terminal that started this process, as standard input can be
/// the installer's own script. `None` if there is none to read an answer from.
/// Only a whole line is an answer.
fn ask_in_terminal(question: &str) -> io::Result<Option<String>> {
    let Ok(mut terminal) = OpenOptions::new().read(true).write(true).open("/dev/tty") else {
        return Ok(None);
    };
    // Reading from the background would stop this process instead.
    // SAFETY: the descriptor stays open, and getpgrp has no preconditions.
    if unsafe { libc::tcgetpgrp(terminal.as_raw_fd()) != libc::getpgrp() } {
        return Ok(None);
    }
    // What was typed or pasted before the question doesn't answer it.
    cancellation::discard_terminal_input(terminal.as_raw_fd())?;
    terminal.write_all(question.as_bytes())?;
    let mut answer = String::new();
    BufReader::new(&terminal).read_line(&mut answer)?;
    if !answer.ends_with('\n') {
        answer.clear();
        terminal.write_all(b"\n")?;
    }
    Ok(Some(answer))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interrupted(another_boot: bool, used_by: Use) -> Interrupted {
        Interrupted {
            another_boot,
            unasked: false,
            used_by,
            installed: true,
        }
    }

    #[test]
    fn nothing_at_work_is_set_aside() {
        for used_by in [Use::Serving, Use::AtWork] {
            let text = interrupted(true, used_by).way_out();
            assert_eq!(text.as_deref(), Some(HASNT_FINISHED));
        }
    }

    /// Nobody knows of anything to wait for.
    #[test]
    fn what_cannot_be_checked_is_named_with_a_way_on() {
        for (another_boot, way_on) in [
            (false, "Your chats are kept. Restart this computer, then "),
            (true, "Your chats are kept. Fix what couldn't be checked, "),
        ] {
            let text = interrupted(another_boot, Use::Unclear("the reason".into()))
                .way_out()
                .unwrap();
            assert!(text.contains(way_on), "{text}");
            assert!(text.ends_with("then try again: the reason"), "{text}");
            assert!(!text.contains("Wait"), "{text}");
        }
    }

    const ASKING: &str = "CAGENTS_TEST_INSTALLER_QUESTION";

    /// What `test` prints when it runs again in a session of its own, with
    /// [`ASKING`] set and a script as standard input. The session has a
    /// terminal if something is `typed` there, once `test` asked "Go on? ".
    fn answered(test: &str, typed: Option<&[u8]>) -> String {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", test, "--nocapture"])
            .env(ASKING, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        let terminal = typed.map(|typed| (typed, pseudoterminal()));
        let slave = terminal.as_ref().map(|(_, (_, slave))| slave.as_raw_fd());
        // SAFETY: only async-signal-safe calls run between fork and exec,
        // and the parent keeps the descriptor open until after the spawn.
        unsafe {
            child.pre_exec(move || {
                if libc::setsid() == -1
                    || slave.is_some_and(|slave| {
                        // The copy stays open in the child: its session
                        // would lose the terminal with the last one.
                        libc::ioctl(slave, libc::TIOCSCTTY as _, 0) == -1 || libc::dup(slave) == -1
                    })
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = child.spawn().unwrap();
        if let Some((typed, (mut master, slave))) = terminal {
            // The terminal ends with the child from here on.
            drop(slave);
            let mut asked = Vec::new();
            while !asked.ends_with(b"Go on? ") {
                let mut byte = [0];
                master.read_exact(&mut byte).unwrap();
                asked.push(byte[0]);
            }
            master.write_all(typed).unwrap();
            // Read on to the end, as a terminal app does. Left unread and
            // held open here, the child never ended on macOS. Linux ends the
            // reading with an error.
            let _ = io::copy(&mut master, &mut io::sink());
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    }

    /// Its own session has the terminal, while standard input is a script.
    #[test]
    fn only_a_line_typed_at_the_terminal_is_an_answer() {
        if std::env::var_os(ASKING).is_some() {
            print!("answer={:?}", ask_in_terminal("Go on? ").unwrap());
            return;
        }
        let ask = |typed| {
            answered(
                "update::stuck::tests::only_a_line_typed_at_the_terminal_is_an_answer",
                typed,
            )
        };
        assert!(ask(None).contains("answer=None"));
        for (typed, answer) in [
            (&b"yes\n"[..], r#"answer=Some("yes\n")"#),
            (b"\n", r#"answer=Some("\n")"#),
            // End of input, also after part of a line.
            (b"\x04", r#"answer=Some("")"#),
            (b"y\x04\x04", r#"answer=Some("")"#),
        ] {
            let said = ask(Some(typed));
            assert!(said.contains(answer), "{said}");
        }
    }

    /// An installer that came through a pipe hands `/dev/tty` to the update it
    /// starts. Waiting there for an answer has to wait.
    #[test]
    fn an_update_waits_for_an_answer_at_dev_tty() {
        if std::env::var_os(ASKING).is_none() {
            let said = answered(
                "update::stuck::tests::an_update_waits_for_an_answer_at_dev_tty",
                Some(b"yes\n"),
            );
            assert!(said.contains(r#"answer="yes\n""#), "{said}");
            return;
        }
        let mut terminal = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .unwrap();
        // SAFETY: both descriptors are open, and only this test runs here.
        let replaced = unsafe { libc::dup2(terminal.as_raw_fd(), libc::STDIN_FILENO) };
        assert_eq!(replaced, libc::STDIN_FILENO);
        let mut asked = false;
        let mut answer = String::new();
        cancellation::read_line_with(&mut answer, |input| {
            let wait =
                |until| progress::TerminalChanges::wait_with_input(None, Some(input), Some(until));
            if !asked {
                let soon = Instant::now() + Duration::from_millis(50);
                assert_eq!(wait(soon), progress::TerminalWake::Deadline);
                terminal.write_all(b"Go on? ")?;
                asked = true;
            }
            Ok(wait(Instant::now() + Duration::from_secs(10)) == progress::TerminalWake::Input)
        })
        .unwrap();
        print!("answer={answer:?}");
    }

    /// A terminal's two ends, which no program started here inherits.
    fn pseudoterminal() -> (File, File) {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: writable descriptors and optional defaults for a private PTY.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                // Darwin declares these `*mut`; a `*mut` also coerces to the
                // `*const` Linux declares.
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0);
        // SAFETY: successful openpty returned two new owned descriptors.
        unsafe {
            for end in [master, slave] {
                assert_eq!(libc::fcntl(end, libc::F_SETFD, libc::FD_CLOEXEC), 0);
            }
            (File::from_raw_fd(master), File::from_raw_fd(slave))
        }
    }

    #[test]
    fn the_installer_is_the_only_way_past_an_update() {
        for (another_boot, used_by, first) in [
            (false, Use::Nobody, None),
            (true, Use::Nobody, None),
            (false, Use::RecoveryOnly, Some("Restart this computer")),
            // It was restarted, and the service is there again.
            (true, Use::RecoveryOnly, None),
        ] {
            let ends_service = another_boot && used_by == Use::RecoveryOnly;
            let update = interrupted(another_boot, used_by);
            let steps = update.steps();
            if let Some(first) = first {
                assert!(steps[0].starts_with(first), "{update:?}");
            }
            assert_eq!(
                steps.iter().any(|step| step.contains("no other computer")),
                another_boot,
                "{update:?}"
            );
            let last = steps.last().unwrap();
            assert!(
                last.starts_with("Run the installer in a terminal"),
                "{last}"
            );
            // The option doesn't end a service, so it is no way without asking.
            assert_eq!(
                last.contains("--set-aside-interrupted-update"),
                !ends_service,
                "{last}"
            );
            assert_eq!(last.contains("end the old background"), ends_service);
            let text = update.way_out().unwrap();
            assert!(!text.contains("daemon stop"), "{text}");
            assert!(!text.contains("abandon-upgrade"), "{text}");
            assert_eq!(text.contains("1. "), steps.len() > 1, "{text}");
            assert_eq!(
                steps.len(),
                1 + usize::from(first.is_some()) + usize::from(another_boot)
            );
        }
    }

    /// An installer asks nothing about it, also after a restart.
    #[test]
    fn an_update_the_new_version_did_not_finish_needs_the_option() {
        for (another_boot, used_by) in [
            (false, Use::Nobody),
            (true, Use::Nobody),
            (false, Use::RecoveryOnly),
        ] {
            let mut update = interrupted(another_boot, used_by);
            update.unasked = true;
            let steps = update.steps();
            let last = steps.last().unwrap();
            assert!(
                last.contains("but with --set-aside-interrupted-update")
                    && last.contains("sh -s -- --set-aside-interrupted-update"),
                "{last}"
            );
            assert!(!last.contains("answer y"), "{last}");
        }
        // The installer asks about the service, whatever phase it stopped in.
        let mut update = interrupted(true, Use::RecoveryOnly);
        update.unasked = true;
        assert_eq!(update.steps(), interrupted(true, Use::RecoveryOnly).steps());
    }

    #[test]
    fn no_steps_are_named_where_no_installer_can_do_them() {
        let mut update = interrupted(true, Use::Nobody);
        update.installed = false;
        assert_eq!(update.way_out(), None);
        // Waiting needs no installer.
        update.used_by = Use::AtWork;
        assert!(update.way_out().is_some());
    }
}
