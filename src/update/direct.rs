//! `cagents update`: one command that asks nothing.

use super::*;

/// How long the background service may take to find a release and start.
pub const START_DEADLINE: Duration = Duration::from_secs(120);

/// What the background service answers when it is asked to update.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Started(Box<UpdateJob>),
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

    pub fn started(self) -> Result<Option<UpdateJob>, UpdateError> {
        match self {
            Self::Started(job) => Ok(Some(*job)),
            Self::Newest => Ok(None),
            Self::Failed(reason) => Err(invalid(reason)),
        }
    }
}

/// Starts the update to `version`, or to the newest release, or joins the one
/// that already runs. A version that is installed but doesn't run yet goes
/// first, without asking the release server. `None` means that there is nothing
/// newer.
pub fn start(version: Option<&str>) -> Result<Option<UpdateJob>, UpdateError> {
    if let Some(job) = running(version)? {
        return Ok(Some(job));
    }
    if installed_waits(version)? {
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
        None => match check(&CancellationToken::for_terminal())? {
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
    start_job(
        &Installation::detect()?,
        &release.version.clone(),
        &UpdateRequest::ReleaseFromTerminal(release),
    )
    .map(Some)
}

/// Runs what `start` starts, here or in the background service, to its end.
pub fn run<E: From<UpdateError>>(
    start: impl FnOnce() -> Result<Option<UpdateJob>, E>,
) -> Result<Option<UpdateJob>, E> {
    let _interrupt = cancellation::Interrupt::install().map_err(UpdateError::from)?;
    let Some(job) = start()? else {
        return Ok(None);
    };
    eprintln!("Updating to cagents {}", job.version);
    Ok(drive_terminal_review(job, true, impact::Policy::Interrupt).map(Some)?)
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

/// Whether the installation serves a version that its background service
/// doesn't run yet, and `version` doesn't ask for another one.
fn installed_waits(version: Option<&str>) -> Result<bool, UpdateError> {
    // Only an installation on Linux goes on to one that is already installed.
    let Some(layout) = locate(&crate::process::current_executable()?)
        .ok()
        .filter(|_| cfg!(target_os = "linux"))
    else {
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
        || installed_daemon_owner(&layout)?.is_some_and(|owner| owner.version_root != served))
}

fn unmanaged(error: UpdateError) -> UpdateError {
    invalid(unmanaged_reason(error))
}

#[cfg(test)]
mod tests {
    use super::*;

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
            Answer::of(Ok(Some(started.clone()))).started().unwrap(),
            Some(started)
        );
        assert_eq!(Answer::of(Ok(None)).started().unwrap(), None);
        assert_eq!(
            Answer::of(Err(invalid("the disk is full")))
                .started()
                .unwrap_err()
                .to_string(),
            invalid("the disk is full").to_string()
        );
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
