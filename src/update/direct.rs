//! `cagents update`: one command that asks nothing.

use super::*;

/// How long the background service may take to find a release and start.
pub const START_DEADLINE: Duration = Duration::from_secs(120);

/// What the background service answers when it is asked to update.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Started(Box<UpdateJob>),
    /// The service goes to this version by itself. [`face::Status`] says how
    /// that goes on, also after the service was replaced.
    Switching(String),
    /// There is nothing newer.
    Newest,
    Failed(String),
}

impl Answer {
    pub fn of(started: Result<Option<UpdateJob>, UpdateError>) -> Self {
        match started {
            Ok(Some(job)) => Self::Started(Box::new(job)),
            Ok(None) => Self::Newest,
            Err(error) => Self::Failed(error.to_string()),
        }
    }
}

/// Starts the update to `version`, or to the newest release this computer takes,
/// or joins the one that already runs. A version that is installed but doesn't run yet goes
/// first, without asking the release server. `None` means that there is nothing
/// newer. Nothing starts any more once `given_up`: finding a release can outlast
/// whoever asked for it.
pub fn start(
    version: Option<&str>,
    given_up: impl Fn() -> bool,
) -> Result<Option<UpdateJob>, UpdateError> {
    let wanted = || {
        if given_up() {
            Err(UpdateError::Cancelled)
        } else {
            Ok(())
        }
    };
    if let Some(job) = running(version)? {
        return Ok(Some(job));
    }
    if installed_waits(version)? {
        wanted()?;
        return apply_installed_from(None).map(Some);
    }
    let release = match version {
        Some(version) => {
            let installation = Installation::detect().map_err(unmanaged)?;
            let installed = installed_version(&installation.version)?;
            match stable_version(version)?.cmp(&installed) {
                std::cmp::Ordering::Less => {
                    return Err(invalid(format!(
                        "cagents {version} is older than {installed}, which is installed"
                    )));
                }
                std::cmp::Ordering::Equal => return Ok(None),
                std::cmp::Ordering::Greater => {}
            }
            selected_upgrade(&installation, version, None)?
        }
        None => match check(nightlies(), &CancellationToken::for_terminal())? {
            UpdateState::Available { release } => *release,
            UpdateState::Current { .. } => return Ok(None),
            UpdateState::Unsupported { reason } => return Err(invalid(reason)),
            UpdateState::InstallerAvailable { release, command } => {
                return Err(invalid(format!(
                    "To update to cagents {}, run: {command}",
                    release.version
                )));
            }
        },
    };
    let installation = Installation::detect()?;
    wanted()?;
    start_job(
        &installation,
        &release.version.clone(),
        &UpdateRequest::ReleaseFromTerminal(release),
    )
    .map(Some)
}

/// Whether this computer takes nightlies. Settings that cannot be read ask for none.
fn nightlies() -> bool {
    crate::instance::settings_path()
        .and_then(|path| crate::settings::load(path).ok())
        .is_some_and(|settings| settings.early_updates)
}

/// Starts the update as [`start`] does and runs it to its end. `silent` keeps
/// standard error empty.
pub fn run(version: Option<&str>, silent: bool) -> Result<Answer, UpdateError> {
    let _interrupt = cancellation::Interrupt::install()?;
    match start(version, cancellation::requested)? {
        Some(job) => drive(job, silent),
        None => Ok(Answer::Newest),
    }
}

/// Runs the job that the background service started, if that is its answer, to
/// its end. Any other answer is the caller's.
pub fn finish(answer: Answer, silent: bool) -> Result<Answer, UpdateError> {
    let Answer::Started(job) = answer else {
        return Ok(answer);
    };
    let _interrupt = cancellation::Interrupt::install()?;
    drive(*job, silent)
}

fn drive(job: UpdateJob, silent: bool) -> Result<Answer, UpdateError> {
    if !silent {
        eprintln!("Updating to cagents {}", job.version);
    }
    let mut terminal = NativeTerminalReview::new(silent);
    let ended = drive_terminal_review_with(job, true, impact::Policy::Interrupt, &mut terminal)?;
    Ok(Answer::Started(Box::new(ended)))
}

/// The update that already runs, unless `version` asks for another one.
fn running(version: Option<&str>) -> Result<Option<UpdateJob>, UpdateError> {
    let Some(job) = status()?.filter(|job| joins(job, version)) else {
        return Ok(None);
    };
    match acquire_lock(&running_installation()?.state_dir()?) {
        // Nothing works on it any more.
        Ok(_unused) => Ok(None),
        Err(UpdateError::Busy) => Ok(Some(job)),
        Err(error) => Err(error),
    }
}

fn joins(job: &UpdateJob, version: Option<&str>) -> bool {
    !job.phase.is_terminal() && version.is_none_or(|version| version == job.version)
}

/// Whether this command comes from a version that was installed beside the
/// served one, to be switched to by this command. No service knows of it.
pub fn brings_its_version() -> Result<bool, UpdateError> {
    match own_installation()? {
        Some(layout) => installed_beside(&layout, &served_version_root(&layout)?),
        None => Ok(false),
    }
}

/// Only an installation on Linux goes on to a version that is already
/// installed.
fn own_installation() -> Result<Option<InstallLayout>, UpdateError> {
    let layout = locate(&crate::process::current_executable()?).ok();
    Ok(layout.filter(|_| cfg!(target_os = "linux")))
}

/// Whether the installation serves a version that its background service
/// doesn't run yet, and `version` doesn't ask for another one.
fn installed_waits(version: Option<&str>) -> Result<bool, UpdateError> {
    let Some(layout) = own_installation()? else {
        return Ok(false);
    };
    let served = served_version_root(&layout)?;
    let candidate = installed_terminal_candidate(&layout, &served)?;
    if let Some(version) = version
        && locate(&candidate.join("bin/cagents"))?.version != version
    {
        return Ok(false);
    }
    // A build installed for its own command to switch to isn't served yet.
    Ok(candidate != served
        || installed_daemon_owner(&layout)?
            .is_some_and(|owner| waits(&served, &owner.version_root, version.is_some())))
}

/// Whether the `served` version waits for the one `running` to go. An earlier
/// one than that is meant only by its name.
fn waits(served: &Path, running: &Path, named: bool) -> bool {
    running != served && (named || !is_newer(running, served))
}

/// Whether the service of the version in `running` went ahead of `served`: a
/// new version is served only once it has proven itself. One that can't be
/// compared didn't.
fn is_newer(running: &Path, served: &Path) -> bool {
    let version = |root: &Path| {
        let (_, tree) = crate::install::Install::of(&root.join("bin/cagentsd")).ok()?;
        installed_version(tree.version()).ok()
    };
    version(running)
        .zip(version(served))
        .is_some_and(|(running, served)| running > served)
}

fn unmanaged(error: UpdateError) -> UpdateError {
    invalid(unmanaged_reason(error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn job(phase: UpdatePhase) -> UpdateJob {
        UpdateJob {
            id: "job".into(),
            version: "0.2.21".into(),
            phase,
            message: String::new(),
            log_path: "/nonexistent/update.log".into(),
            confirmation: None,
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        }
    }

    #[test]
    fn an_answer_tells_what_was_started_and_what_was_not() {
        let started = job(UpdatePhase::Starting);
        assert_eq!(
            Answer::of(Ok(Some(started.clone()))),
            Answer::Started(Box::new(started))
        );
        assert_eq!(Answer::of(Ok(None)), Answer::Newest);
        assert_eq!(
            Answer::of(Err(invalid("the disk is full"))),
            Answer::Failed("the disk is full".into())
        );
    }

    #[test]
    fn a_service_that_is_ahead_of_the_served_version_does_not_wait_for_it() {
        let root = tempfile::tempdir().unwrap();
        let private = fs::Permissions::from_mode(0o755);
        fs::write(
            root.path().join(".cagents-install-root"),
            "cagents install root",
        )
        .unwrap();
        let versions = root.path().join("versions");
        let trees = ["0.2.9", "0.2.10", "0.2.10+local.abc", "elsewhere"].map(|version| {
            let tree = versions.join(version);
            fs::create_dir_all(tree.join("bin")).unwrap();
            fs::write(tree.join("bin/cagentsd"), "").unwrap();
            tree
        });
        fs::set_permissions(root.path(), private.clone()).unwrap();
        fs::set_permissions(&versions, private).unwrap();
        let [old, new, rebuilt, unknown] = &trees;
        assert!(is_newer(new, old));
        assert!(!is_newer(old, new));
        // Which of two builds of a version came later doesn't show.
        assert!(!is_newer(rebuilt, new));
        assert!(!is_newer(unknown, old));
        assert!(!is_newer(new, unknown));

        assert!(waits(new, old, false));
        assert!(!waits(old, old, true));
        assert!(!waits(old, new, false));
        assert!(waits(old, new, true));
    }

    #[test]
    fn a_second_command_joins_the_same_update_only() {
        let installing = job(UpdatePhase::Installing);
        assert!(joins(&installing, None));
        assert!(joins(&installing, Some("0.2.21")));
        assert!(!joins(&installing, Some("0.2.22")));
        assert!(!joins(&job(UpdatePhase::Complete), None));
    }
}
