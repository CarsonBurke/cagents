//! Interactive terminal review and wait loop for `cagents update`.

use super::*;

pub(super) fn drive_terminal_review(
    initial: UpdateJob,
    yes: bool,
    policy: impact::Policy,
) -> Result<UpdateJob, UpdateError> {
    let mut terminal = NativeTerminalReview {
        progress: progress::TerminalChanges::watch().ok(),
    };
    drive_terminal_review_with(initial, yes, policy, &mut terminal)
}

pub(super) trait TerminalReview: Write {
    fn status(&mut self) -> Result<Option<UpdateJob>, UpdateError>;
    fn decide(&mut self, job: &str, nonce: &str, choice: UpdateChoice) -> Result<(), UpdateError>;
    fn cancel(&mut self, job: &str) -> Result<bool, UpdateError>;
    fn read_line(&mut self, answer: &mut String) -> io::Result<usize>;
    fn read_review_line(
        &mut self,
        answer: &mut String,
        _review: &UpdateJob,
        _deadline: Instant,
    ) -> io::Result<usize> {
        self.read_line(answer)
    }
    fn is_terminal(&self) -> bool;
    fn interrupted(&self) -> bool;
    fn worker_running(&mut self) -> Result<bool, UpdateError> {
        Ok(false)
    }
    #[cfg(target_os = "macos")]
    fn resume_interrupted_installation(&mut self, _job: &UpdateJob) -> Result<(), UpdateError> {
        Ok(())
    }
    fn pause(&mut self, _deadline: Instant) {
        thread::sleep(Duration::from_millis(250));
    }
}

pub(super) struct NativeTerminalReview {
    progress: Option<progress::TerminalChanges>,
}

#[derive(Debug, Error)]
#[error("The update review moved on")]
pub(super) struct PromptChanged;

pub(super) fn prompt_changed(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|reason| reason.is::<PromptChanged>())
}

pub(super) fn same_terminal_prompt(shown: &UpdateJob, current: &UpdateJob) -> bool {
    shown.id == current.id
        && shown.phase == current.phase
        && shown.active_confirmation().is_some_and(|shown| {
            current.active_confirmation().is_some_and(|current| {
                shown.nonce == current.nonce && confirmation::now_ms() < current.expires_at_unix_ms
            })
        })
}
impl Write for NativeTerminalReview {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        io::stderr().lock().write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        io::stderr().lock().flush()
    }
}
impl TerminalReview for NativeTerminalReview {
    fn status(&mut self) -> Result<Option<UpdateJob>, UpdateError> {
        status()
    }
    fn decide(&mut self, job: &str, nonce: &str, choice: UpdateChoice) -> Result<(), UpdateError> {
        confirmation::answer_prompt(job, nonce, choice)
    }
    fn cancel(&mut self, job: &str) -> Result<bool, UpdateError> {
        confirmation::cancel(job)
    }
    fn read_line(&mut self, answer: &mut String) -> io::Result<usize> {
        cancellation::read_line(answer)
    }
    fn read_review_line(
        &mut self,
        answer: &mut String,
        shown: &UpdateJob,
        deadline: Instant,
    ) -> io::Result<usize> {
        use progress::TerminalWake;
        let expires = shown.active_confirmation().map(|confirmation| {
            Duration::from_millis(
                confirmation
                    .expires_at_unix_ms
                    .saturating_sub(confirmation::now_ms()),
            )
        });
        let deadline = expires
            .and_then(|expires| Instant::now().checked_add(expires))
            .map_or(deadline, |expires| deadline.min(expires));
        cancellation::read_line_with(answer, |input| {
            let changed = || io::Error::other(PromptChanged);
            let current = || -> io::Result<bool> {
                Ok(Instant::now() < deadline
                    && status()
                        .map_err(io::Error::other)?
                        .as_ref()
                        .is_some_and(|current| same_terminal_prompt(shown, current)))
            };
            let wake_at = self.progress.as_ref().map_or_else(
                || deadline.min(Instant::now() + Duration::from_millis(250)),
                |_| deadline,
            );
            let ready = match progress::TerminalChanges::wait_with_input(
                self.progress.as_ref(),
                Some(input),
                Some(wake_at),
            ) {
                TerminalWake::Input => true,
                TerminalWake::Unavailable => {
                    self.progress = None;
                    false
                }
                TerminalWake::Changed | TerminalWake::Deadline => false,
            };
            if cancellation::requested() {
                return Err(changed());
            }
            if !current()? {
                cancellation::discard_terminal_input(input)?;
                return Err(changed());
            }
            Ok(ready)
        })
    }
    fn is_terminal(&self) -> bool {
        use std::io::IsTerminal;
        io::stdin().is_terminal()
    }
    fn interrupted(&self) -> bool {
        cancellation::requested()
    }
    fn worker_running(&mut self) -> Result<bool, UpdateError> {
        let state = running_installation()?.state_dir()?;
        match acquire_lock(&state) {
            Ok(_lease) => Ok(false),
            Err(UpdateError::Busy) => {
                // Its release is the next change worth waking for.
                if let Some(progress) = &self.progress {
                    progress.follow_lease();
                }
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }
    #[cfg(target_os = "macos")]
    fn resume_interrupted_installation(&mut self, job: &UpdateJob) -> Result<(), UpdateError> {
        if !crate::install_guard::allows_darwin_update_resume()
            || crate::daemon::lease_handoff::has_inherited_lease()?
        {
            return Ok(());
        }
        let state = running_installation()?.state_dir()?;
        let mut report = |message: &str| {
            let _ = writeln!(io::stderr().lock(), "{message}");
        };
        let launch = crate::install_guard::ReadyLaunch::Terminal(&mut report);
        let result = ready_plan::resume_verified_preselection(&state, job, launch);
        if result.is_err()
            && status()?.is_some_and(|current| current.id == job.id && current.phase.is_terminal())
        {
            return Ok(());
        }
        result
    }
    fn pause(&mut self, deadline: Instant) {
        if let Some(progress) = &self.progress {
            if progress.wait(deadline) == progress::TerminalWake::Unavailable {
                self.progress = None;
            }
        } else {
            thread::sleep(Duration::from_millis(250));
        }
    }
}

/// What a terminal says as a confirmed update drains: the turns it waits
/// for when it starts, then each one as it finishes and what remains, so a
/// long wait shows it is still moving and on what.
pub(super) fn idle_wait_progress(
    previous: Option<&Vec<impact::Waiting>>,
    current: &[impact::Waiting],
) -> Option<String> {
    let names = |items: &[&impact::Waiting]| {
        items
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    };
    let Some(previous) = previous.filter(|previous| !previous.is_empty()) else {
        if current.is_empty() {
            return None;
        }
        let (terminals, turns): (Vec<_>, Vec<_>) = current.iter().partition(|item| item.terminal);
        let mut started = String::new();
        if !turns.is_empty() {
            started.push_str(&format!(
                "The update installs once these chats finish their current turn:\n  {}\nNew messages to them wait and are sent after the update.",
                names(&turns)
            ));
        }
        if !terminals.is_empty() {
            if !turns.is_empty() {
                started.push('\n');
            }
            let (lead, what) = match (turns.is_empty(), terminals.len()) {
                (true, 1) => (
                    "The update installs once",
                    "input sent to this terminal reaches its program",
                ),
                (true, _) => (
                    "The update installs once",
                    "input sent to these terminals reaches their programs",
                ),
                (false, 1) => (
                    "It also waits until",
                    "input sent to this terminal reaches its program",
                ),
                (false, _) => (
                    "It also waits until",
                    "input sent to these terminals reaches their programs",
                ),
            };
            started.push_str(&format!("{lead} {what}:\n  {}\n", names(&terminals)));
        }
        // A wait for terminals alone may follow interruptions already made.
        started.push_str(match (turns.is_empty(), terminals.is_empty()) {
            (true, _) => "Ctrl-C cancels the update.\n",
            (false, true) => " Ctrl-C cancels the update; nothing has been interrupted.\n",
            (false, false) => "Ctrl-C cancels the update; nothing has been interrupted.\n",
        });
        return Some(started);
    };
    let held = |items: &[impact::Waiting], item: &impact::Waiting| {
        items
            .iter()
            .any(|other| other.id == item.id && other.terminal == item.terminal)
    };
    let mut progress = String::new();
    for item in previous {
        if !held(current, item) {
            let ended = if item.terminal {
                "'s program has read its input"
            } else {
                " finished"
            };
            progress.push_str(&format!("{}{ended}.\n", item.name));
        }
    }
    let joined: Vec<_> = current
        .iter()
        .filter(|item| !held(previous, item))
        .collect();
    if !joined.is_empty() {
        progress.push_str(&format!("Also waiting for:\n  {}\n", names(&joined)));
    }
    if progress.is_empty() {
        return None;
    }
    if let Some(finishing) = impact::finishing_summary(current) {
        progress.push_str(&format!("{finishing}.\n"));
    }
    Some(progress)
}

pub(super) fn drive_terminal_review_with(
    initial: UpdateJob,
    yes: bool,
    policy: impact::Policy,
    terminal: &mut impl TerminalReview,
) -> Result<UpdateJob, UpdateError> {
    // The policy asked for, until a review uses it or takes it as an answer.
    // One without a background service to replace does neither.
    let mut choose_policy = Some(policy);
    let mut submitted = std::collections::BTreeSet::new();
    let mut waiting = None;
    let mut reviewed = None;
    // The review the person confirmed. A renewal it still covers, by the same
    // rule the worker uses to keep an approval, needs no second answer.
    let mut confirmed: Option<impact::Preview> = None;
    // Whether something it waits for was named.
    let mut waited = false;
    // The worker gives a confirmed wait for turns up to its own limit, and
    // then needs time to install; follow it that long from when it has the
    // release. The download has its own deadline, which grows with the
    // release, so it is followed for as long as it takes. So is a wait,
    // whose limit starts again with each review confirmed.
    let follow = Duration::from_secs(45 * 60) + confirmation::DRAIN_LIMIT;
    let mut deadline = Instant::now() + follow;
    let mut finishing_message_shown = false;
    #[cfg(target_os = "macos")]
    let mut tried_interrupted_installation = false;
    loop {
        if Instant::now() >= deadline {
            return Err(invalid(
                "The update is still running; inspect its progress in the app.",
            ));
        }
        let job = terminal
            .status()?
            .filter(|job| job.id == initial.id)
            .ok_or_else(|| {
                invalid("The update job changed; inspect the current update in the app.")
            })?;
        if matches!(
            job.phase,
            UpdatePhase::Starting | UpdatePhase::Downloading | UpdatePhase::WaitingForIdle
        ) {
            deadline = Instant::now() + follow;
        }
        if job.phase.is_terminal() {
            if terminal.worker_running()? {
                terminal.pause(deadline);
                continue;
            }
            // Refresh after proving the worker has settled: the snapshot read
            // before that lease probe may precede its final recovery report.
            let job = terminal
                .status()?
                .filter(|current| current.id == initial.id)
                .ok_or_else(|| {
                    invalid("The update job changed; inspect the current update in the app.")
                })?;
            return if job.phase == UpdatePhase::Complete {
                Ok(job)
            } else {
                Err(invalid(job.message))
            };
        }
        #[cfg(target_os = "macos")]
        if job.phase == UpdatePhase::Installing
            && !tried_interrupted_installation
            && !terminal.worker_running()?
        {
            terminal.resume_interrupted_installation(&job)?;
            tried_interrupted_installation = true;
            continue;
        }
        if terminal.interrupted() {
            if terminal.cancel(&job.id)? {
                return Err(UpdateError::Cancelled);
            }
            if !finishing_message_shown {
                writeln!(
                    terminal,
                    "The update is already being applied; finishing it before returning."
                )?;
                finishing_message_shown = true;
            }
        } else if matches!(
            job.phase,
            UpdatePhase::ClosingWindows | UpdatePhase::Installing
        ) {
            if std::mem::take(&mut waited) {
                writeln!(terminal, "The wait is over; installing the update.")?;
                waiting = None;
            }
        } else if let Some(confirmation) = job.active_confirmation() {
            if job.phase == UpdatePhase::WaitingForIdle {
                // Someone confirmed this review, here or in the app. That
                // settles a choice it shows, and one to interrupt, which is
                // only what a command given no choice asks for: it must not
                // undo a choice to wait made elsewhere. A choice to wait
                // still holds for the next review.
                if confirmation.preview.daemon.as_ref().is_some_and(|daemon| {
                    choose_policy == Some(impact::Policy::Interrupt)
                        || choose_policy == Some(daemon.policy)
                }) {
                    choose_policy = None;
                }
                let labels = confirmation.preview.waiting_for_idle();
                if let Some(progress) = idle_wait_progress(waiting.as_ref(), &labels) {
                    write!(terminal, "{progress}")?;
                    waited = true;
                }
                waiting = Some(labels);
                // Approval belongs to this review, even if a worker republishes
                // it with a fresh nonce during its cancellable idle wait.
                submitted.insert(confirmation.nonce.clone());
            }
            if let Some(policy) = choose_policy
                && confirmation.stop.is_none()
                && let Some(daemon) = &confirmation.preview.daemon
                && !submitted.contains(&confirmation.nonce)
            {
                if daemon.policy == policy {
                    choose_policy = None;
                } else {
                    // A review renewed meanwhile refuses this answer, and the
                    // one that replaces it still has to be told.
                    if submit_current_choice(
                        terminal,
                        &job.id,
                        &confirmation.nonce,
                        UpdateChoice::Policy(policy),
                    )? {
                        choose_policy = None;
                    }
                    submitted.insert(confirmation.nonce.clone());
                    continue;
                }
            }
            if !submitted.contains(&confirmation.nonce)
                && confirmation::now_ms() < confirmation.expires_at_unix_ms
            {
                if let Some(list) = &confirmation.stop {
                    write!(
                        terminal,
                        "{}",
                        if terminal.is_terminal() {
                            list.render()
                        } else {
                            list.render_preview()
                        }
                    )?;
                    if !terminal.is_terminal() {
                        writeln!(
                            terminal,
                            "Stopping live work needs a terminal. Rerun this command in a terminal."
                        )?;
                    }
                    let is_terminal = terminal.is_terminal();
                    let choice = match floor_display::read_stop_choice_from(
                        |answer| terminal.read_review_line(answer, &job, deadline),
                        is_terminal,
                        list,
                    ) {
                        Ok(choice) => choice,
                        Err(error) => {
                            if terminal.interrupted() {
                                if terminal.cancel(&job.id)? {
                                    return Err(UpdateError::Cancelled);
                                }
                                continue;
                            }
                            if prompt_changed(&error) {
                                continue;
                            }
                            return Err(error.into());
                        }
                    };
                    let accepted = submit_current_choice(
                        terminal,
                        &job.id,
                        &confirmation.nonce,
                        choice.clone(),
                    )?;
                    submitted.insert(confirmation.nonce.clone());
                    if !accepted {
                        // Live work changed while the person was reading or
                        // typing. Reload and display its new list in this CLI.
                        continue;
                    }
                    if matches!(choice, UpdateChoice::Cancel) {
                        return Err(confirmation::closed(&confirmation.preview));
                    }
                    continue;
                }
                if confirmed
                    .as_ref()
                    .is_some_and(|approved| approved.covers(&confirmation.preview))
                {
                    submit_current_choice(
                        terminal,
                        &job.id,
                        &confirmation.nonce,
                        UpdateChoice::Confirm,
                    )?;
                    submitted.insert(confirmation.nonce.clone());
                    continue;
                }
                write!(
                    terminal,
                    "{}",
                    match &reviewed {
                        Some(previous) =>
                            review::render_review_changes(previous, &confirmation.preview),
                        None => render_review(&confirmation.preview),
                    }
                )?;
                let choice = if ordinary_approval(yes, terminal.is_terminal())
                    == Some(OrdinaryChoice::Cancel)
                {
                    let stopped_preview = floor::preview_stop_list(&confirmation.preview);
                    if let Err(error) = &stopped_preview {
                        writeln!(terminal, "Stop preview unavailable: {error}")?;
                    }
                    if let Some(list) = stopped_preview.ok().flatten() {
                        write!(terminal, "{}", list.render_preview())?;
                    }
                    writeln!(
                        terminal,
                        "Rerun this command in a terminal, or with --yes for the ordinary review. Stopping live work always needs a terminal."
                    )?;
                    OrdinaryChoice::Cancel
                } else if let Some(choice) = ordinary_approval(yes, terminal.is_terminal()) {
                    choice
                } else {
                    match prompt_review(terminal, &job, deadline) {
                        Ok(choice) => choice,
                        Err(error) => {
                            if terminal.interrupted() {
                                if terminal.cancel(&job.id)? {
                                    return Err(UpdateError::Cancelled);
                                }
                                continue;
                            }
                            if prompt_changed(&error) {
                                continue;
                            }
                            return Err(error.into());
                        }
                    }
                };
                match choice {
                    OrdinaryChoice::Cancel => {
                        if submit_current_choice(
                            terminal,
                            &job.id,
                            &confirmation.nonce,
                            choice.into(),
                        )? {
                            return Err(confirmation::closed(&confirmation.preview));
                        }
                        submitted.insert(confirmation.nonce.clone());
                    }
                    OrdinaryChoice::InterruptNow => {
                        confirmed = None;
                        reviewed = Some(confirmation.preview.clone());
                        let accepted = submit_current_choice(
                            terminal,
                            &job.id,
                            &confirmation.nonce,
                            choice.into(),
                        )?;
                        if accepted {
                            reviewed = Some(review::interruption_review(&confirmation.preview));
                        }
                        submitted.insert(confirmation.nonce.clone());
                    }
                    OrdinaryChoice::Confirm => {
                        reviewed = Some(confirmation.preview.clone());
                        confirmed = Some(confirmation.preview.clone());
                        submit_current_choice(
                            terminal,
                            &job.id,
                            &confirmation.nonce,
                            choice.into(),
                        )?;
                        submitted.insert(confirmation.nonce.clone());
                    }
                }
            }
        }
        terminal.pause(deadline);
    }
}

/// A concurrent or stale answer leaves the worker's published decision in charge.
pub(super) fn submit_current_choice(
    terminal: &mut impl TerminalReview,
    job: &str,
    nonce: &str,
    choice: UpdateChoice,
) -> Result<bool, UpdateError> {
    match terminal.decide(job, nonce, choice) {
        Ok(()) => Ok(true),
        Err(UpdateError::DecisionExpired | UpdateError::DecisionAlreadySubmitted) => Ok(false),
        Err(error) => {
            if terminal
                .status()?
                .filter(|current| current.id == job)
                .is_some_and(|current| {
                    current.phase != UpdatePhase::AwaitingConfirmation
                        || current
                            .active_confirmation()
                            .is_none_or(|confirmation| confirmation.nonce != nonce)
                })
            {
                return Ok(false);
            }
            Err(error)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OrdinaryChoice {
    Confirm,
    InterruptNow,
    Cancel,
}
impl From<OrdinaryChoice> for UpdateChoice {
    fn from(choice: OrdinaryChoice) -> Self {
        match choice {
            OrdinaryChoice::Confirm => Self::Confirm,
            OrdinaryChoice::InterruptNow => Self::InterruptNow,
            OrdinaryChoice::Cancel => Self::Cancel,
        }
    }
}

pub(super) fn ordinary_approval(yes: bool, terminal: bool) -> Option<OrdinaryChoice> {
    if yes {
        Some(OrdinaryChoice::Confirm)
    } else if !terminal {
        Some(OrdinaryChoice::Cancel)
    } else {
        None
    }
}

pub(super) fn review_answer(answer: &str, working: bool) -> Option<OrdinaryChoice> {
    match answer.trim().to_ascii_lowercase().as_str() {
        "" | "y" | "yes" => Some(OrdinaryChoice::Confirm),
        "i" if working => Some(OrdinaryChoice::InterruptNow),
        "n" | "no" => Some(OrdinaryChoice::Cancel),
        _ => None,
    }
}

pub(super) fn prompt_review(
    terminal: &mut impl TerminalReview,
    job: &UpdateJob,
    deadline: Instant,
) -> io::Result<OrdinaryChoice> {
    let preview = &job
        .active_confirmation()
        .ok_or_else(|| io::Error::other(PromptChanged))?
        .preview;
    // Interrupting finishes a turn sooner, but no terminal's input.
    let working = preview.daemon.as_ref().is_some_and(|daemon| {
        daemon.policy == impact::Policy::WhenIdle
            && daemon.sessions.iter().any(|session| {
                session.disposition == impact::Disposition::WaitsForIdle
                    && session.wait_reason() != Some(impact::WaitReason::TerminalInput)
            })
    });
    let stops = preview
        .daemon
        .as_ref()
        .is_some_and(impact::DaemonImpact::blocked);
    let input = preview
        .daemon
        .as_ref()
        .is_some_and(impact::DaemonImpact::settling_terminal_input);
    read_review_choice_from(
        |prompt, answer| {
            terminal.write_all(prompt.as_bytes())?;
            terminal.flush()?;
            terminal.read_review_line(answer, job, deadline)
        },
        working,
        stops,
        input,
    )
}

#[cfg(test)]
pub(super) fn read_review_choice(
    input: &mut impl io::BufRead,
    output: &mut impl Write,
    working: bool,
    stops: bool,
) -> io::Result<OrdinaryChoice> {
    read_review_choice_from(
        |prompt, answer| {
            output.write_all(prompt.as_bytes())?;
            output.flush()?;
            input.read_line(answer)
        },
        working,
        stops,
        false,
    )
}

pub(super) fn read_review_choice_from(
    mut read_line: impl FnMut(&str, &mut String) -> io::Result<usize>,
    working: bool,
    stops: bool,
    input: bool,
) -> io::Result<OrdinaryChoice> {
    loop {
        let prompt = if working && stops {
            "Enter: review stops when they finish   i: review stops now   n: cancel\n"
        } else if working {
            "Enter: update when they finish   i: interrupt them now   n: cancel\n"
        } else if stops {
            "Enter: review what stops   n: cancel\n"
        } else if input {
            "Update after input arrives? [Y/n] "
        } else {
            "Update now? [Y/n] "
        };
        let mut answer = String::new();
        if read_line(prompt, &mut answer)? == 0 {
            return Ok(OrdinaryChoice::Cancel);
        }
        if let Some(choice) = review_answer(&answer, working) {
            return Ok(choice);
        }
    }
}
