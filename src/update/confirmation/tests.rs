use super::*;
use std::sync::atomic::AtomicUsize;

/// A review that waits for idle, open for `lifetime` before and after
/// it is confirmed, holding no turns.
fn wait_within(
    state: &Path,
    job: &mut UpdateJob,
    lifetime: Duration,
    observe: impl FnMut(impact::Policy) -> Result<impact::Preview, UpdateError>,
) -> Result<impact::Preview, UpdateError> {
    wait_for(
        state,
        job,
        false,
        Opening::Review(impact::Policy::WhenIdle),
        None,
        lifetime,
        lifetime,
        || None,
        observe,
    )
    .map(|(preview, _)| preview)
}

fn job(directory: &Path) -> UpdateJob {
    let job = UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: "9.8.7".into(),
        phase: UpdatePhase::Verifying,
        message: String::new(),
        log_path: directory.join("worker.log"),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    let request = private_create(&directory.join(format!("{}.request", job.id))).unwrap();
    serde_json::to_writer(
        request,
        &UpdateRequest::InstalledFromTerminal {
            root: "/fake".into(),
            window_owner_bin: None,
        },
    )
    .unwrap();
    job
}

fn preview(changed: bool) -> impact::Preview {
    impact::Preview {
        from_version: String::new(),
        windows: 0,
        stopped: Vec::new(),
        stopped_windows: Vec::new(),
        labels: Default::default(),
        editors: Vec::new(),
        candidate: impact::Candidate {
            version: "9.8.7".into(),
            protocol: 32,
            digest: if changed { "new" } else { "original" }.into(),
        },
        replaces_daemon: false,
        daemon: None,
    }
}

#[test]
fn a_quiet_wait_does_not_publish_until_the_review_changes() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path();
    let mut job = job(state);
    let mut review = Confirmation {
        nonce: "confirmed".into(),
        preview: working_preview(),
        stop: None,
        terminal_command: None,
        expires_at_unix_ms: 50,
    };
    let phase = UpdatePhase::WaitingForIdle;
    publish_review(state, &mut job, review.clone(), phase.clone(), |_| {
        Ok("Waiting".into())
    })
    .unwrap();
    let capability = &mut review.preview.daemon.as_mut().unwrap().capability;
    capability.token = "renewed".into();
    capability.expires_at_unix_ms -= 1;
    publish_review(state, &mut job, review.clone(), phase.clone(), |_| {
        panic!("a renewed capability must not republish a quiet review")
    })
    .unwrap();
    review.preview.daemon.as_mut().unwrap().sessions.clear();
    publish_review(state, &mut job, review.clone(), phase, |_| {
        Ok("Waiting".into())
    })
    .unwrap();
    let current = published(state, None);
    assert_eq!(current.confirmation, Some(review));
}

#[test]
fn approval_survives_idle_progress_and_expires_when_the_scope_changes() {
    let mut idle = working_preview();
    let mut review = Review::new(impact::Policy::WhenIdle, idle.clone(), Approval::Granted);
    let nonce = review.nonce.clone();
    assert!(!review.can_finish_review(&review.preview));

    idle.daemon.as_mut().unwrap().sessions[0].disposition = impact::Disposition::Resumes;
    review.observe(idle);
    assert!(review.can_finish_review(&review.preview));
    assert_eq!(review.nonce, nonce);

    review.observe(preview(true));
    assert!(!review.can_finish_review(&review.preview));
    assert_ne!(review.nonce, nonce);
    assert_eq!(
        review.approval.publication().0,
        UpdatePhase::AwaitingConfirmation
    );
}

/// While a confirmed interruption waits for other conversations, the turn
/// it stops may start background tasks or end and leave some behind.
/// Both are what the person agreed to stop or wait for, so the update
/// goes on rather than asking again or letting the review expire; an
/// unanswered review of the same change is asked again.
#[test]
fn a_confirmed_interruption_keeps_its_approval_through_background_changes() {
    let mut reviewed = working_preview();
    let daemon = reviewed.daemon.as_mut().unwrap();
    daemon.policy = impact::Policy::Interrupt;
    daemon.sessions[0].disposition = impact::Disposition::Interrupted;
    let mut spawned = reviewed.clone();
    spawned.daemon.as_mut().unwrap().sessions[0]
        .interrupted_subagents
        .push("Started after the review".into());
    let mut left = reviewed.clone();
    let session = &mut left.daemon.as_mut().unwrap().sessions[0];
    session.disposition = impact::Disposition::WaitsForIdle;
    session.reason = impact::SessionCause::BackgroundUnstoppable;
    for current in [spawned, left] {
        for approval in [Approval::Granted, Approval::Required] {
            let mut review = Review::new(impact::Policy::Interrupt, reviewed.clone(), approval);
            let nonce = review.nonce.clone();
            review.observe(current.clone());
            assert_eq!(review.approval, approval);
            assert_eq!(review.nonce == nonce, approval == Approval::Granted);
            assert_eq!(review.preview, current);
        }
    }
}

/// A confirmed wait for background tasks nothing the update sends
/// stops stays a wait when a turn starts that could take them along:
/// the person was told they keep running. Once they end, the update
/// goes on to interrupt the turn, without asking again.
#[test]
fn a_confirmed_wait_for_background_tasks_outlasts_a_turn_that_could_take_them() {
    let mut reviewed = working_preview();
    let daemon = reviewed.daemon.as_mut().unwrap();
    daemon.policy = impact::Policy::Interrupt;
    daemon.sessions[0].reason = impact::SessionCause::BackgroundUnstoppable;
    let mut review = Review::new(
        impact::Policy::Interrupt,
        reviewed.clone(),
        Approval::Granted,
    );
    let nonce = review.nonce.clone();
    let mut taken = reviewed.clone();
    let session = &mut taken.daemon.as_mut().unwrap().sessions[0];
    session.disposition = impact::Disposition::Interrupted;
    session.interrupted_subagents = vec!["toolu_1".into()];
    review.observe(taken.clone());
    assert_eq!(review.approval, Approval::Granted);
    assert_eq!(review.nonce, nonce);
    assert_eq!(review.preview, reviewed);
    assert!(!review.can_finish_review(&review.preview));
    let mut ended = taken;
    ended.daemon.as_mut().unwrap().sessions[0]
        .interrupted_subagents
        .clear();
    review.observe(ended.clone());
    assert_eq!(review.approval, Approval::Granted);
    assert_eq!(review.preview, ended);
    assert!(review.can_finish_review(&review.preview));
    // Nothing else lets an interruption take the tasks waited for.
    let daemon = reviewed.daemon.as_ref().unwrap();
    let mut stopped = daemon.clone();
    stopped.sessions[0].disposition = impact::Disposition::Interrupted;
    stopped.sessions[0].interrupted_subagents = vec!["toolu_1".into()];
    assert!(!daemon.covers(&stopped));
}

/// A confirmed wait for turns to finish also waits for a turn that starts in
/// a chat reviewed as idle: just before new turns were held, or because its
/// provider or a message on its way started one. An unanswered review of the
/// same change is asked again, and so is anything but a wait.
#[test]
fn a_confirmed_idle_wait_goes_on_when_a_reviewed_idle_chat_works_again() {
    let mut reviewed = working_preview();
    let daemon = reviewed.daemon.as_mut().unwrap();
    daemon.policy = impact::Policy::WhenIdle;
    daemon.sessions[0].kind = impact::SessionKind::NativeChat;
    for idle in [impact::Disposition::Resumes, impact::Disposition::Continues] {
        reviewed.daemon.as_mut().unwrap().sessions[0].disposition = idle;
        let changed = |change: fn(&mut impact::SessionImpact)| {
            let mut current = reviewed.clone();
            change(&mut current.daemon.as_mut().unwrap().sessions[0]);
            current
        };
        let working = changed(|session| session.disposition = impact::Disposition::WaitsForIdle);
        let delivering = changed(|session| {
            session.disposition = impact::Disposition::WaitsForIdle;
            session.reason = impact::SessionCause::PendingDelivery;
        });
        // The message on its way starts its turn.
        let mut review = Review::new(
            impact::Policy::WhenIdle,
            delivering.clone(),
            Approval::Granted,
        );
        let nonce = review.nonce.clone();
        review.observe(working.clone());
        assert_eq!(review.approval, Approval::Granted);
        assert_ne!(
            review.nonce, nonce,
            "interrupting was offered without the turn"
        );
        for (current, starts) in [(working.clone(), true), (delivering, false)] {
            for approval in [Approval::Granted, Approval::Required] {
                let mut review = Review::new(impact::Policy::WhenIdle, reviewed.clone(), approval);
                let nonce = review.nonce.clone();
                review.observe(current.clone());
                assert_eq!(review.approval, approval);
                assert_eq!(
                    review.nonce == nonce,
                    approval == Approval::Granted && !starts,
                    "interrupting was offered without the turn"
                );
                assert!(!review.can_finish_review(&review.preview));
                // Its turn ends, and the update goes on as confirmed.
                review.observe(reviewed.clone());
                assert_eq!(
                    review.can_finish_review(&review.preview),
                    approval == Approval::Granted
                );
            }
            assert!(
                !reviewed.covers(&current),
                "a step past the wait still takes a working chat as a change"
            );
        }
        for other in [
            changed(|session| session.disposition = impact::Disposition::Interrupted),
            changed(|session| session.disposition = impact::Disposition::Blocked),
            changed(|session| {
                session.disposition = impact::Disposition::WaitsForIdle;
                session.identity.push_str(" replacement owner");
            }),
        ] {
            let mut review = Review::new(
                impact::Policy::WhenIdle,
                reviewed.clone(),
                Approval::Granted,
            );
            review.observe(other);
            assert_eq!(review.approval, Approval::Required);
        }
    }
}

/// A chat gets its title from its provider, often as its turn ends. That names
/// the chat the person confirmed, so the wait for it goes on. An unanswered
/// review shows the new name as a new review, and another owner still asks.
#[test]
fn a_confirmed_wait_goes_on_when_a_reviewed_chat_gets_a_title() {
    let reviewed = working_preview();
    let mut titled = reviewed.clone();
    titled.daemon.as_mut().unwrap().sessions[0].title = "Fix the login page".into();
    for approval in [Approval::Granted, Approval::Required] {
        let mut review = Review::new(impact::Policy::WhenIdle, reviewed.clone(), approval);
        let nonce = review.nonce.clone();
        review.observe(titled.clone());
        assert_eq!(review.approval, approval);
        assert_eq!(review.nonce == nonce, approval == Approval::Granted);
        assert_eq!(review.preview, titled);
    }
    titled.daemon.as_mut().unwrap().sessions[0]
        .identity
        .push_str(" replacement owner");
    let mut review = Review::new(impact::Policy::WhenIdle, reviewed, Approval::Granted);
    review.observe(titled);
    assert_eq!(review.approval, Approval::Required);
}

/// Closing a chat or terminal while a confirmed update waits leaves the answer
/// standing, under either way of updating. An unanswered review of the same
/// change is asked again, and so is anything that took the closed one's place.
#[test]
fn a_confirmed_wait_goes_on_when_a_reviewed_chat_or_terminal_closes() {
    for policy in [impact::Policy::WhenIdle, impact::Policy::Interrupt] {
        for kind in [
            impact::SessionKind::Terminal,
            impact::SessionKind::NativeChat,
        ] {
            let mut reviewed = working_preview();
            let daemon = reviewed.daemon.as_mut().unwrap();
            daemon.policy = policy;
            let closed = impact::SessionImpact {
                id: crate::model::TerminalId::new(),
                kind,
                title: "Build".into(),
                identity: "exact build".into(),
                disposition: impact::Disposition::Continues,
                reason: "Carried".into(),
                ..daemon.sessions[0].clone()
            };
            daemon.sessions.push(closed.clone());
            // The saved pane was inspected before the review opened.
            reviewed.labels.names.insert(closed.id, "Build".into());
            let after = |change: &dyn Fn(&mut Vec<impact::SessionImpact>)| {
                let mut current = reviewed.clone();
                change(&mut current.daemon.as_mut().unwrap().sessions);
                current
            };
            let gone = after(&|sessions| sessions.truncate(1));
            for approval in [Approval::Granted, Approval::Required] {
                let mut review = Review::new(policy, reviewed.clone(), approval);
                let nonce = review.nonce.clone();
                review.observe(gone.clone());
                assert_eq!(review.approval, approval);
                assert_eq!(review.nonce == nonce, approval == Approval::Granted);
                assert_eq!(review.preview, gone);
            }
            for other in [
                // Another one opened in its place.
                after(&|sessions| sessions[1].id = crate::model::TerminalId::new()),
                // The same pane runs something else.
                after(&|sessions| sessions[1].identity = "another build".into()),
                // What is left needs attention.
                after(&|sessions| {
                    sessions.truncate(1);
                    sessions[0].disposition = impact::Disposition::Blocked;
                }),
            ] {
                let mut review = Review::new(policy, reviewed.clone(), Approval::Granted);
                review.observe(other);
                assert_eq!(review.approval, Approval::Required);
            }
        }
    }
}

/// While a reviewed chat closes, the source names only what blocks the update.
/// Those looks are left out, for as long as closing can take.
#[test]
fn a_confirmed_wait_rides_out_a_reviewed_chat_that_is_closing() {
    for closes in [true, false] {
        let mut reviewed = working_preview();
        let sessions = &mut reviewed.daemon.as_mut().unwrap().sessions;
        let mut closed = sessions[0].clone();
        closed.id = crate::model::TerminalId::new();
        closed.identity = "exact closed chat".into();
        closed.disposition = impact::Disposition::Continues;
        sessions.push(closed);
        let mut gone = reviewed.clone();
        let sessions = &mut gone.daemon.as_mut().unwrap().sessions;
        sessions.truncate(1);
        sessions[0].disposition = impact::Disposition::Resumes;
        let mut closing = gone.clone();
        closing.daemon.as_mut().unwrap().blockers = vec![
            impact::SESSION_CLOSING.into(),
            impact::SESSION_OPENING.into(),
        ];

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        let expected = gone.clone();
        let worker = thread::spawn(move || {
            let mut confirmed_looks = 0;
            wait_within(&path, &mut job(&path), Duration::from_secs(10), |_| {
                let confirmed = read_job(&path)
                    .unwrap()
                    .is_some_and(|job| job.phase == UpdatePhase::WaitingForIdle);
                if !confirmed && confirmed_looks == 0 {
                    return Ok(reviewed.clone());
                }
                confirmed_looks += 1;
                Ok(if closes && confirmed_looks > 3 {
                    gone.clone()
                } else {
                    closing.clone()
                })
            })
        });
        let review = published(directory.path(), None);
        let nonce = review.confirmation.unwrap().nonce;
        decide_at(directory.path(), &review.id, &nonce, Choice::Confirm).unwrap();
        if closes {
            assert_eq!(worker.join().unwrap().unwrap(), expected);
            continue;
        }
        // One that never finishes closing is the person's to see.
        let asked = published(directory.path(), Some(&nonce));
        assert_eq!(asked.phase, UpdatePhase::AwaitingConfirmation);
        let nonce = asked.confirmation.unwrap().nonce;
        decide_at(directory.path(), &asked.id, &nonce, Choice::Cancel).unwrap();
        assert!(worker.join().unwrap().is_err());
    }
}

/// A turn a confirmed wait lets finish may start background tasks, which the
/// review lists as what interrupting would stop. Waiting stops none of them,
/// so the answer stands, whether or not the chat was working when reviewed.
/// The review is a new one all the same: interrupting instead was offered
/// without them.
#[test]
fn a_confirmed_idle_wait_goes_on_when_a_turn_starts_background_tasks() {
    for reviewed_as in [
        impact::Disposition::WaitsForIdle,
        impact::Disposition::Resumes,
    ] {
        let mut reviewed = working_preview();
        let daemon = reviewed.daemon.as_mut().unwrap();
        daemon.policy = impact::Policy::WhenIdle;
        daemon.sessions[0].kind = impact::SessionKind::NativeChat;
        daemon.sessions[0].disposition = reviewed_as;
        let mut spawned = reviewed.clone();
        let session = &mut spawned.daemon.as_mut().unwrap().sessions[0];
        session.disposition = impact::Disposition::WaitsForIdle;
        session.interrupted_subagents = vec!["started since".into()];
        for approval in [Approval::Granted, Approval::Required] {
            let mut review = Review::new(impact::Policy::WhenIdle, reviewed.clone(), approval);
            let nonce = review.nonce.clone();
            review.observe(spawned.clone());
            assert_eq!(review.approval, approval);
            assert_ne!(
                review.nonce, nonce,
                "an earlier review never listed the task"
            );
            assert_eq!(review.preview, spawned);
            let nonce = review.nonce.clone();
            review.observe(spawned.clone());
            assert_eq!(
                review.nonce, nonce,
                "the same task asks for no further review"
            );
            assert!(!review.can_finish_review(&review.preview));
        }
        // Its tasks are stopped only by a review that names them.
        assert!(!reviewed.covers(&spawned));
    }
}

/// The person can answer while the worker is between two looks, and a chat
/// can start its next turn there too. The answer stands: the update holds
/// new turns and waits for that one.
#[test]
fn a_turn_that_starts_as_the_person_confirms_does_not_drop_the_answer() {
    let runtime = tempfile::tempdir().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let mut chats = BackToBack::new(runtime.path(), 3);
    let mut job = job(directory.path());
    let mut looks = 0;
    let (preview, drain) = wait_for(
        directory.path(),
        &mut job,
        false,
        Opening::Review(impact::Policy::WhenIdle),
        None,
        Duration::from_secs(30),
        Duration::from_secs(30),
        || crate::instance::UpdateDrain::acquire_in(runtime.path()).ok(),
        |policy| {
            looks += 1;
            assert!(looks < 20, "the confirmed update never became ready");
            if looks == 2 {
                // The published review shows every chat idle.
                let review = published(directory.path(), None);
                let nonce = review.confirmation.unwrap().nonce;
                decide_at(directory.path(), &review.id, &nonce, Choice::Confirm).unwrap();
            }
            let mut seen = chats.observe(policy);
            if looks == 1 {
                for session in &mut seen.daemon.as_mut().unwrap().sessions {
                    session.disposition = impact::Disposition::Resumes;
                }
            }
            Ok(seen)
        },
    )
    .unwrap();
    assert!(drain.holds());
    assert!(preview.daemon.unwrap().ready());
    assert_eq!(chats.after_confirmation.1, 0);
}

#[test]
fn a_new_interruption_warning_renews_the_nonce_and_keeps_the_idle_approval() {
    let mut current = working_preview();
    let mut review = Review::new(impact::Policy::WhenIdle, current.clone(), Approval::Granted);
    for queued_prompts in [
        impact::QueuedPrompts::Continues,
        impact::QueuedPrompts::ContinuesWithQueue,
        impact::QueuedPrompts::None,
        impact::QueuedPrompts::Kept,
        impact::QueuedPrompts::Withdrawable,
    ] {
        let before = review.nonce.clone();
        current.daemon.as_mut().unwrap().sessions[0].reason =
            impact::SessionCause::AgentRunUnconfirmed { queued_prompts };
        review.observe(current.clone());
        assert_ne!(review.nonce, before);
        assert_eq!(review.approval.publication().0, UpdatePhase::WaitingForIdle);
    }
    let warned = review.nonce.clone();
    current.daemon.as_mut().unwrap().sessions[0].reason =
        impact::SessionCause::AgentRunUnconfirmed {
            queued_prompts: impact::QueuedPrompts::None,
        };
    review.observe(current);
    assert_eq!(review.nonce, warned);
}

fn published(directory: &Path, previous: Option<&str>) -> UpdateJob {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(bytes) = fs::read(directory.join("status.json"))
            && let Ok(job) = serde_json::from_slice::<UpdateJob>(&bytes)
            && job
                .confirmation
                .as_ref()
                .is_some_and(|confirmation| Some(confirmation.nonce.as_str()) != previous)
        {
            return job;
        }
        assert!(
            Instant::now() < deadline,
            "worker did not publish confirmation"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn working_preview() -> impact::Preview {
    let mut preview = preview(false);
    preview.daemon = Some(impact::DaemonImpact {
        capability: crate::terminal_ipc::ShutdownCapability {
            proof: crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new("console-update"),
                boot_id: crate::model::BootId::new("console-update"),
                host_incarnation: crate::model::HostIncarnation::new("console-update"),
            },
            token: "review".into(),
            inventory_generation: 1,
            live_terminals: 1,
            background_subagents: 0,
            background_identity: String::new(),
            expires_at_unix_ms: i64::MAX,
        },
        policy: impact::Policy::WhenIdle,
        blockers: Vec::new(),
        sessions: vec![impact::SessionImpact {
            id: crate::model::TerminalId::new(),
            kind: impact::SessionKind::NativeChat,
            title: "Working agent".into(),
            identity: "exact accepted turn".into(),
            disposition: impact::Disposition::WaitsForIdle,
            reason: "Finishing its turn".into(),
            paired_input_pending: false,
            input_only_consent: None,
            interrupted_subagents: Vec::new(),
        }],
    });
    preview
}

#[test]
fn an_expired_drain_names_the_turns_and_whether_it_held_work() {
    let message = |held| drain_expired(&working_preview(), DRAIN_LIMIT, held).to_string();
    let held = message(true);
    assert!(
        held.contains(
            "Update not installed after waiting 2 hours; 1 chat still finishing: Working agent. Nothing was interrupted, and work held for the update is sent now."
        ),
        "{held}"
    );
    let unheld = message(false);
    assert!(
        unheld.contains("Nothing was interrupted. Update again to interrupt them"),
        "a wait that held nothing does not claim to send held work: {unheld}"
    );
    let mut waits = working_preview();
    waits.daemon.as_mut().unwrap().sessions[0].reason = impact::SessionCause::BackgroundUnstoppable;
    let unstoppable = drain_expired(&waits, DRAIN_LIMIT, false).to_string();
    assert!(
        unstoppable.contains("Update again once the background tasks it waited for finish")
            && !unstoppable.contains("to interrupt them"),
        "{unstoppable}"
    );
}

#[test]
fn terminal_follows_the_same_interrupt_decision_from_either_surface() {
    struct Terminal {
        state: PathBuf,
        output: Vec<u8>,
        reads: usize,
        answered_in_app: bool,
        deadline: Instant,
    }
    impl Write for Terminal {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl TerminalReview for Terminal {
        fn status(&mut self) -> Result<Option<UpdateJob>, UpdateError> {
            Ok(Some(serde_json::from_slice(&fs::read(
                self.state.join("status.json"),
            )?)?))
        }
        fn decide(&mut self, job: &str, nonce: &str, choice: Choice) -> Result<(), UpdateError> {
            assert!(
                !self.answered_in_app,
                "the CLI must follow the app's answer"
            );
            decide_at_from(&self.state, job, nonce, choice, DecisionSource::Prompt)
        }
        fn cancel(&mut self, job: &str) -> Result<bool, UpdateError> {
            assert!(
                !self.answered_in_app,
                "the CLI must not cancel the app's answer"
            );
            cancel_at(&self.state, job)
        }
        fn read_line(&mut self, answer: &mut String) -> io::Result<usize> {
            self.reads += 1;
            let text = if self.reads == 1 { "i\n" } else { "n\n" };
            answer.push_str(text);
            Ok(text.len())
        }
        fn read_review_line(
            &mut self,
            answer: &mut String,
            shown: &UpdateJob,
            _deadline: Instant,
        ) -> io::Result<usize> {
            if !self.answered_in_app {
                return self.read_line(answer);
            }
            self.reads += 1;
            assert_eq!(
                self.reads, 1,
                "the CLI should keep following without another prompt"
            );
            decide_at(
                &self.state,
                &shown.id,
                &shown.active_confirmation().unwrap().nonce,
                Choice::InterruptNow,
            )
            .unwrap();
            loop {
                if !same_terminal_prompt(shown, &self.status().unwrap().unwrap()) {
                    return Err(io::Error::other(PromptChanged));
                }
                self.pause(self.deadline);
            }
        }
        fn is_terminal(&self) -> bool {
            true
        }
        fn interrupted(&self) -> bool {
            false
        }
        fn pause(&mut self, _deadline: Instant) {
            assert!(Instant::now() < self.deadline, "terminal update stalled");
            thread::sleep(Duration::from_millis(10));
        }
    }
    for answered_in_app in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        let initial = working_preview();
        let worker = thread::spawn(move || {
            let mut job = job(&path);
            let outcome = wait(&path, &mut job, true, |policy| {
                Ok(if policy == impact::Policy::Interrupt {
                    super::super::review::interruption_review(&initial)
                } else {
                    initial.clone()
                })
            });
            job.phase = if outcome.is_ok() {
                UpdatePhase::Complete
            } else {
                UpdatePhase::Failed
            };
            job.confirmation = None;
            job.message = "fixture finished".into();
            write_job(&path, &job).unwrap();
            outcome
        });
        let initial = published(directory.path(), None);
        let mut terminal = Terminal {
            state: directory.path().to_owned(),
            output: Vec::new(),
            reads: 0,
            answered_in_app,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        let outcome =
            drive_terminal_review_with(initial, false, impact::Policy::WhenIdle, &mut terminal);
        let worker_outcome = worker.join().unwrap();
        outcome.unwrap();
        worker_outcome.unwrap();
        let output = String::from_utf8(terminal.output).unwrap();
        assert_eq!(terminal.reads, 1, "{output}");
        assert_eq!(output.matches("Update cagents ").count(), 1, "{output}");
        assert!(!output.contains("Update now?"), "{output}");
    }
}

#[test]
fn an_answer_stays_claimed_while_the_worker_checks_its_effect() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path();
    let (checking, checked) = std::sync::mpsc::sync_channel(1);
    let (resume, resumed) = std::sync::mpsc::sync_channel(1);
    thread::scope(|workers| {
        let worker = workers.spawn(move || {
            let mut job = job(state);
            let initial = working_preview();
            let mut barrier = Some((checking, resumed));
            wait(state, &mut job, true, |policy| {
                if policy == impact::Policy::Interrupt {
                    if let Some((checking, resumed)) = barrier.take() {
                        checking.send(()).unwrap();
                        resumed.recv_timeout(Duration::from_secs(5)).unwrap();
                    }
                    Ok(super::super::review::interruption_review(&initial))
                } else {
                    Ok(initial.clone())
                }
            })
        });
        let shown = published(state, None);
        let nonce = &shown.active_confirmation().unwrap().nonce;
        decide_at(state, &shown.id, nonce, Choice::InterruptNow).unwrap();
        checked.recv_timeout(Duration::from_secs(5)).unwrap();
        let late_answer = decide_at_from(
            state,
            &shown.id,
            nonce,
            Choice::Cancel,
            DecisionSource::Prompt,
        );
        resume.send(()).unwrap();
        assert!(matches!(
            late_answer,
            Err(UpdateError::DecisionAlreadySubmitted)
        ));
        worker.join().unwrap().unwrap();
    });
}

/// A renewal the confirmed review still covers, such as a briefly
/// changed queue that settled back, carries the person's answer; a
/// changed owner asks again.
#[test]
fn a_stale_confirmation_carries_only_to_a_review_it_still_covers() {
    struct Terminal {
        job: UpdateJob,
        output: Vec<u8>,
        reads: usize,
        decisions: Vec<String>,
        changed_owner: bool,
    }
    impl Write for Terminal {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl TerminalReview for Terminal {
        fn status(&mut self) -> Result<Option<UpdateJob>, UpdateError> {
            Ok(Some(self.job.clone()))
        }
        fn decide(&mut self, _: &str, nonce: &str, choice: Choice) -> Result<(), UpdateError> {
            assert!(matches!(choice, Choice::Confirm));
            self.decisions.push(nonce.into());
            if self.decisions.len() == 1 {
                let confirmation = self.job.confirmation.as_mut().unwrap();
                confirmation.nonce = "renewed".into();
                let daemon = confirmation.preview.daemon.as_mut().unwrap();
                daemon.capability.token = "renewed capability".into();
                if self.changed_owner {
                    daemon.sessions[0].identity = "a replacement owner".into();
                }
                return Err(invalid("the update preview changed"));
            }
            self.job.phase = UpdatePhase::Complete;
            self.job.confirmation = None;
            Ok(())
        }
        fn cancel(&mut self, _: &str) -> Result<bool, UpdateError> {
            panic!("a stale review must reload without cancellation")
        }
        fn read_line(&mut self, answer: &mut String) -> io::Result<usize> {
            self.reads += 1;
            answer.push('\n');
            Ok(1)
        }
        fn is_terminal(&self) -> bool {
            true
        }
        fn interrupted(&self) -> bool {
            false
        }
        fn pause(&mut self, _deadline: Instant) {}
    }
    for changed_owner in [false, true] {
        let mut preview = working_preview();
        preview.daemon.as_mut().unwrap().sessions[0].disposition = impact::Disposition::Resumes;
        let job = UpdateJob {
            id: "stale-confirmation".into(),
            version: "9.8.7".into(),
            phase: UpdatePhase::AwaitingConfirmation,
            message: String::new(),
            log_path: "/fake/update.log".into(),
            confirmation: Some(Confirmation {
                nonce: "first".into(),
                stop: None,
                terminal_command: None,
                preview,
                expires_at_unix_ms: u64::MAX,
            }),
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        };
        let mut terminal = Terminal {
            job: job.clone(),
            output: Vec::new(),
            reads: 0,
            decisions: Vec::new(),
            changed_owner,
        };
        drive_terminal_review_with(job, false, impact::Policy::WhenIdle, &mut terminal).unwrap();
        let output = String::from_utf8(terminal.output).unwrap();
        assert_eq!(terminal.decisions, ["first", "renewed"], "{output}");
        assert_eq!(
            terminal.reads,
            if changed_owner { 2 } else { 1 },
            "{output}"
        );
        assert_eq!(
            output.contains("Update review changed:"),
            changed_owner,
            "{output}"
        );
    }
}

#[test]
fn stale_terminal_i_renews_only_the_work_that_changed_before_submission() {
    struct Terminal {
        job: UpdateJob,
        output: Vec<u8>,
        reads: usize,
        decisions: usize,
    }
    impl Write for Terminal {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl TerminalReview for Terminal {
        fn status(&mut self) -> Result<Option<UpdateJob>, UpdateError> {
            Ok(Some(self.job.clone()))
        }
        fn decide(&mut self, _: &str, nonce: &str, choice: Choice) -> Result<(), UpdateError> {
            assert!(matches!(choice, Choice::InterruptNow));
            self.decisions += 1;
            if self.decisions == 1 {
                assert_eq!(nonce, "first");
                let confirmation = self.job.confirmation.as_mut().unwrap();
                confirmation.nonce = "changed".into();
                confirmation.preview.daemon.as_mut().unwrap().sessions[0].identity =
                    "another accepted turn".into();
                return Err(invalid("the update preview changed"));
            }
            assert_eq!(self.decisions, 2);
            assert_eq!(nonce, "changed");
            self.job.phase = UpdatePhase::Complete;
            self.job.confirmation = None;
            Ok(())
        }
        fn cancel(&mut self, _: &str) -> Result<bool, UpdateError> {
            panic!("a stale review must reload without cancellation")
        }
        fn read_line(&mut self, answer: &mut String) -> io::Result<usize> {
            self.reads += 1;
            assert!(
                self.reads <= 2,
                "a changed list needs only one renewed choice"
            );
            answer.push_str("i\n");
            Ok(2)
        }
        fn is_terminal(&self) -> bool {
            true
        }
        fn interrupted(&self) -> bool {
            false
        }
        fn pause(&mut self, _deadline: Instant) {}
    }
    let mut preview = working_preview();
    let daemon = preview.daemon.as_mut().unwrap();
    daemon.sessions[0].title = "Changed working agent".into();
    let mut unchanged = daemon.sessions[0].clone();
    unchanged.id = crate::model::TerminalId::new();
    unchanged.title = "Unchanged working agent".into();
    daemon.sessions.push(unchanged);
    let job = UpdateJob {
        id: "stale-interrupt".into(),
        version: "9.8.7".into(),
        phase: UpdatePhase::AwaitingConfirmation,
        message: String::new(),
        log_path: "/fake/update.log".into(),
        confirmation: Some(Confirmation {
            nonce: "first".into(),
            stop: None,
            terminal_command: None,
            preview,
            expires_at_unix_ms: u64::MAX,
        }),
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    let mut terminal = Terminal {
        job: job.clone(),
        output: Vec::new(),
        reads: 0,
        decisions: 0,
    };
    drive_terminal_review_with(job, false, impact::Policy::WhenIdle, &mut terminal).unwrap();
    let output = String::from_utf8(terminal.output).unwrap();
    assert_eq!(terminal.reads, 2, "{output}");
    assert_eq!(output.matches("Update cagents ").count(), 1, "{output}");
    assert_eq!(
        output.matches("Update review changed:").count(),
        1,
        "{output}"
    );
    assert_eq!(
        output.matches("Changed working agent").count(),
        2,
        "{output}"
    );
    assert_eq!(
        output.matches("Unchanged working agent").count(),
        1,
        "{output}"
    );
    assert!(!output.contains("Update now?"), "{output}");
}

#[test]
fn interrupt_now_approves_the_same_work_without_a_second_decision() {
    let directory = tempfile::tempdir().unwrap();
    let initial = working_preview();
    let path = directory.path().to_owned();
    let (finished, result) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let mut job = job(&path);
        let outcome = wait(&path, &mut job, true, |policy| {
            let mut current = initial.clone();
            if policy == impact::Policy::Interrupt {
                current = super::super::review::interruption_review(&current);
            }
            Ok(current)
        });
        finished.send(outcome).unwrap();
    });
    let current = published(directory.path(), None);
    publish_decision(
        directory.path(),
        &current.id,
        &current.confirmation.as_ref().unwrap().nonce,
        Choice::InterruptNow,
    )
    .unwrap();
    let completed = result.recv_timeout(Duration::from_secs(5));
    if completed.is_err() {
        let latest = published(directory.path(), None);
        publish_decision(
            directory.path(),
            &latest.id,
            &latest.confirmation.as_ref().unwrap().nonce,
            Choice::Cancel,
        )
        .unwrap();
    }
    worker.join().unwrap();
    let completed = completed
        .expect("i must finish without a second confirmation")
        .unwrap();
    assert_eq!(completed.daemon.unwrap().policy, impact::Policy::Interrupt);
}

#[test]
fn update_now_racing_an_expanded_warning_reviews_it_before_interrupting() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_owned();
    let (observing, entered) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let previous = working_preview();
        let mut current = previous.clone();
        current.daemon.as_mut().unwrap().sessions[0].reason =
            impact::SessionCause::AgentRunUnconfirmed {
                queued_prompts: impact::QueuedPrompts::Withdrawable,
            };
        let mut first = true;
        wait_approved(&path, &mut job(&path), false, previous, |policy| {
            if std::mem::take(&mut first) {
                observing.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            Ok(match policy {
                impact::Policy::WhenIdle => current.clone(),
                impact::Policy::Interrupt => super::super::review::interruption_review(&current),
            })
        })
    });
    let waiting = published(directory.path(), None);
    assert_eq!(waiting.phase, UpdatePhase::WaitingForIdle);
    let nonce = waiting.confirmation.unwrap().nonce;
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    decide_at(directory.path(), &waiting.id, &nonce, Choice::InterruptNow).unwrap();
    release.send(()).unwrap();

    let renewed = published(directory.path(), Some(&nonce));
    let confirmation = renewed.confirmation.unwrap();
    decide_at(
        directory.path(),
        &renewed.id,
        &confirmation.nonce,
        Choice::Cancel,
    )
    .unwrap();
    assert!(matches!(
        worker.join().unwrap(),
        Err(UpdateError::Cancelled)
    ));
    assert_eq!(renewed.phase, UpdatePhase::AwaitingConfirmation);
    let daemon = confirmation.preview.daemon.unwrap();
    assert_eq!(daemon.policy, impact::Policy::Interrupt);
    assert!(daemon.sessions[0].review().warns_about_agent_run);
}

#[test]
fn i_approves_already_displayed_background_work_but_not_a_replacement_child() {
    let mut previous = working_preview();
    let daemon = previous.daemon.as_mut().unwrap();
    daemon.capability.background_subagents = 1;
    daemon.capability.background_identity = "displayed task census".into();
    daemon.sessions[0]
        .interrupted_subagents
        .push("displayed child".into());
    let mut current = super::super::review::interruption_review(&previous);
    assert!(interruption_preserves_review(&previous, &current));
    current.daemon.as_mut().unwrap().sessions[0].interrupted_subagents =
        vec!["different child".into()];
    assert!(!interruption_preserves_review(&previous, &current));
}

#[test]
fn interrupt_now_requires_new_review_for_changed_work_but_policy_alone_is_not_consent() {
    let previous = working_preview();
    let current = super::super::review::interruption_review(&previous);
    assert!(interruption_preserves_review(&previous, &current));
    assert!(!policy_choice_approves_service_floor(
        &previous,
        &current,
        impact::Policy::Interrupt
    ));
    for change in ["candidate", "owner", "agent", "background", "unseen child"] {
        let mut changed = current.clone();
        match change {
            "candidate" => changed.candidate.digest.push_str(" changed"),
            "owner" => changed.daemon.as_mut().unwrap().sessions[0]
                .identity
                .push_str(" changed"),
            "agent" => {
                changed.daemon.as_mut().unwrap().sessions[0].id = crate::model::TerminalId::new()
            }
            "unseen child" => changed.daemon.as_mut().unwrap().sessions[0]
                .interrupted_subagents
                .push("existing but undisclosed child".into()),
            "background" => changed
                .daemon
                .as_mut()
                .unwrap()
                .capability
                .background_identity
                .push_str(" new child"),
            _ => unreachable!(),
        }
        assert!(
            !interruption_preserves_review(&previous, &changed),
            "{change}"
        );
    }
    let mut idle = current;
    idle.daemon.as_mut().unwrap().sessions[0].disposition = impact::Disposition::Resumes;
    assert!(
        interruption_preserves_review(&previous, &idle),
        "finished work needs no interruption"
    );
    let mut queued = idle.clone();
    queued.daemon.as_mut().unwrap().sessions[0].disposition = impact::Disposition::WaitsForIdle;
    assert!(
        interruption_preserves_review(&previous, &queued),
        "a conversation still receiving queued messages keeps waiting"
    );
    queued.daemon.as_mut().unwrap().sessions[0].disposition = impact::Disposition::Blocked;
    assert!(!interruption_preserves_review(&previous, &queued));
}

#[test]
fn update_now_uses_the_warning_already_shown_while_work_is_running() {
    let mut before = working_preview();
    before.daemon.as_mut().unwrap().sessions[0].reason =
        impact::SessionCause::AgentRunUnconfirmed {
            queued_prompts: impact::QueuedPrompts::None,
        };
    let mut after = super::super::review::interruption_review(&before);
    assert!(interruption_preserves_review(&before, &after));
    after.daemon.as_mut().unwrap().sessions[0].reason = impact::SessionCause::AgentRunUnconfirmed {
        queued_prompts: impact::QueuedPrompts::Withdrawable,
    };
    assert!(!interruption_preserves_review(&before, &after));
}

#[test]
fn a_delivery_or_input_wait_does_not_approve_interrupting_a_turn() {
    for reason in [
        impact::SessionCause::PendingDelivery,
        impact::SessionCause::TerminalInputSettling,
    ] {
        let mut before = working_preview();
        before.daemon.as_mut().unwrap().sessions[0].reason = reason;
        let mut after = super::super::review::interruption_review(&before);
        assert!(interruption_preserves_review(&before, &after));

        let item = &mut after.daemon.as_mut().unwrap().sessions[0];
        item.disposition = impact::Disposition::Interrupted;
        item.reason = "The current turn can be interrupted".into();
        assert!(!interruption_preserves_review(&before, &after));
    }
}

#[test]
fn an_input_only_review_cannot_authorize_a_later_turn_after_input_clears() {
    use impact::{Disposition, Policy, SessionCause};

    let mut waiting = working_preview();
    let daemon = waiting.daemon.as_mut().unwrap();
    daemon.policy = Policy::Interrupt;
    daemon.sessions[0].disposition = Disposition::Resumes;
    daemon.sessions[0].paired_input_pending = true;
    for (disposition, reason) in [
        (Disposition::Interrupted, "Its turn stops".into()),
        (
            Disposition::WaitsForIdle,
            SessionCause::BackgroundUnstoppable,
        ),
    ] {
        for approval in [Approval::Granted, Approval::Required] {
            let mut review = Review::new(Policy::Interrupt, waiting.clone(), approval);
            let initial_nonce = review.nonce.clone();
            let mut settled = waiting.clone();
            settled.daemon.as_mut().unwrap().sessions[0].paired_input_pending = false;
            review.observe(settled.clone());
            assert_eq!(review.nonce, initial_nonce);
            let item = &mut settled.daemon.as_mut().unwrap().sessions[0];
            item.disposition = disposition;
            item.reason = reason.clone();
            review.observe(settled);
            assert_eq!(review.approval, Approval::Required);
            assert_ne!(review.nonce, initial_nonce);
        }
    }
}

#[test]
fn a_review_that_gains_input_before_the_user_answers_does_not_approve_a_turn() {
    use impact::{Disposition, Policy};

    let mut idle = working_preview();
    let daemon = idle.daemon.as_mut().unwrap();
    daemon.policy = Policy::Interrupt;
    daemon.sessions[0].disposition = Disposition::Resumes;
    let mut review = Review::new(Policy::Interrupt, idle.clone(), Approval::Required);
    let mut input = idle.clone();
    input.daemon.as_mut().unwrap().sessions[0].paired_input_pending = true;
    review.observe(input);
    let nonce = review.nonce.clone();
    review.approval = Approval::Granted;
    review.observe(idle.clone());
    assert_eq!(review.nonce, nonce);
    idle.daemon.as_mut().unwrap().sessions[0].disposition = Disposition::Interrupted;
    review.observe(idle);
    assert_eq!(review.approval, Approval::Required);
    assert_ne!(review.nonce, nonce);
}

/// Only a first review in a window stays for the day. Once it was confirmed,
/// the windows hold back what is sent, so a review asked again must not.
#[test]
fn a_review_asked_again_after_its_answer_does_not_stay_for_hours() {
    assert_eq!(review_lifetime(false, false), REVIEW_LIFETIME);
    assert_eq!(review_lifetime(true, false), CONFIRMATION_LIFETIME);
    assert_eq!(review_lifetime(false, true), CONFIRMATION_LIFETIME);

    let directory = tempfile::tempdir().unwrap();
    let changed = Arc::new(AtomicBool::new(false));
    let worker_changed = changed.clone();
    let path = directory.path().to_owned();
    let worker = thread::spawn(move || {
        let mut job = job(&path);
        wait_within(&path, &mut job, REVIEW_LIFETIME, |_| {
            Ok(preview(worker_changed.load(Ordering::Acquire)))
        })
    });
    let ends_in = |job: &UpdateJob| {
        let expires = job.confirmation.as_ref().unwrap().expires_at_unix_ms;
        Duration::from_millis(expires.saturating_sub(now_ms()))
    };
    let first = published(directory.path(), None);
    let first_nonce = &first.confirmation.as_ref().unwrap().nonce;
    assert!(ends_in(&first) > CONFIRMATION_LIFETIME);
    // The change must not replace the first review before its answer is in.
    let decisions = DecisionLease::acquire(directory.path(), &first.id).unwrap();
    changed.store(true, Ordering::Release);
    publish_decision(directory.path(), &first.id, first_nonce, Choice::Confirm).unwrap();
    drop(decisions);
    let second = published(directory.path(), Some(first_nonce));
    let nonce = &second.confirmation.as_ref().unwrap().nonce;
    let asked_again = ends_in(&second);
    publish_decision(directory.path(), &second.id, nonce, Choice::Confirm).unwrap();
    worker.join().unwrap().unwrap();
    assert!(asked_again <= CONFIRMATION_LIFETIME, "{asked_again:?}");
}

#[test]
fn changed_candidate_requires_a_new_decision_even_after_confirmation() {
    let directory = tempfile::tempdir().unwrap();
    let changed = Arc::new(AtomicBool::new(false));
    let worker_changed = changed.clone();
    let path = directory.path().to_owned();
    let worker = thread::spawn(move || {
        let mut job = job(&path);
        wait(&path, &mut job, false, |_| {
            Ok(preview(worker_changed.load(Ordering::Acquire)))
        })
    });
    let first = published(directory.path(), None);
    let first_nonce = &first.confirmation.as_ref().unwrap().nonce;
    changed.store(true, Ordering::Release);
    publish_decision(directory.path(), &first.id, first_nonce, Choice::Confirm).unwrap();
    let second = published(directory.path(), Some(first_nonce));
    assert!(!worker.is_finished());
    assert_eq!(
        second
            .confirmation
            .as_ref()
            .unwrap()
            .preview
            .candidate
            .digest,
        "new"
    );
    publish_decision(
        directory.path(),
        &second.id,
        &second.confirmation.as_ref().unwrap().nonce,
        Choice::Confirm,
    )
    .unwrap();
    assert_eq!(worker.join().unwrap().unwrap().candidate.digest, "new");
}

#[test]
fn cancellation_does_not_return_an_installable_preview() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_owned();
    let worker = thread::spawn(move || {
        let mut job = job(&path);
        wait(&path, &mut job, false, |_| Ok(preview(false)))
    });
    let current = published(directory.path(), None);
    publish_decision(
        directory.path(),
        &current.id,
        &current.confirmation.as_ref().unwrap().nonce,
        Choice::Cancel,
    )
    .unwrap();
    assert!(matches!(
        worker.join().unwrap(),
        Err(UpdateError::Cancelled)
    ));
}
/// Closing a blocked review is the person declining because of what it
/// named, so the job records those reasons rather than a cancellation.
/// Cancelling the whole update, as Ctrl-C does, stays a cancellation.
#[test]
fn closing_a_blocked_review_records_what_refused_the_update() {
    for whole_update in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        // One preview: each fixture mints new pane IDs, which would
        // renew the nonce on every poll and race the decision below.
        let blocked = impact::tests::blocked_preview();
        let worker = thread::spawn(move || {
            let mut job = job(&path);
            initialize(&path, &job.id).unwrap();
            wait(&path, &mut job, false, |_| Ok(blocked.clone()))
        });
        let current = published(directory.path(), None);
        if whole_update {
            assert!(cancel_at(directory.path(), &current.id).unwrap());
        } else {
            decide_at(
                directory.path(),
                &current.id,
                &current.confirmation.as_ref().unwrap().nonce,
                Choice::Cancel,
            )
            .unwrap();
        }
        match worker.join().unwrap() {
            Err(UpdateError::Refused(refusal)) if !whole_update => {
                assert_eq!(Some(*refusal), impact::tests::blocked_preview().refusal());
            }
            Err(UpdateError::Cancelled) if whole_update => {}
            other => panic!("whole update {whole_update}: {other:?}"),
        }
    }
}

/// Declining the stop list that a blocked review leads to is the same
/// refusal; one with nothing blocked is a plain cancellation.
#[test]
fn declining_a_blocked_stop_list_records_what_refused_the_update() {
    for blocked in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        let worker = thread::spawn(move || {
            let mut job = job(&path);
            let reviewed = if blocked {
                impact::tests::blocked_preview()
            } else {
                preview(false)
            };
            // One list: each fixture mints new IDs, which would renew
            // the nonce on every poll and race the decision below.
            let list = stop_list();
            wait_stop(&path, &mut job, true, || {
                Ok((reviewed.clone(), Some(list.clone())))
            })
        });
        let current = published(directory.path(), None);
        decide_at(
            directory.path(),
            &current.id,
            &current.confirmation.as_ref().unwrap().nonce,
            Choice::Cancel,
        )
        .unwrap();
        match worker.join().unwrap() {
            Err(UpdateError::Refused(_)) if blocked => {}
            Err(UpdateError::Cancelled) if !blocked => {}
            other => panic!("blocked {blocked}: {other:?}"),
        }
    }
}

/// Several chats that each start their next turn the moment the last one
/// ends, staggered so one is always busy, unless the update holds new
/// turns in `runtime`. Each turn lasts `turn` observations.
struct BackToBack {
    runtime: PathBuf,
    turn: u32,
    /// Each chat's id, observations left in its turn, and turns started.
    chats: Vec<(crate::model::TerminalId, u32, u32)>,
    /// Observations since the update first held new turns, and turns
    /// started since.
    after_confirmation: (u32, u32),
}

impl BackToBack {
    fn new(runtime: &Path, turn: u32) -> Self {
        Self {
            runtime: runtime.to_owned(),
            turn,
            chats: (0..3)
                .map(|i| (crate::model::TerminalId::new(), i * turn / 3, 1))
                .collect(),
            after_confirmation: (0, 0),
        }
    }

    fn observe(&mut self, policy: impact::Policy) -> impact::Preview {
        let held = crate::instance::update_drains_in(&self.runtime).unwrap();
        let confirmed = held || self.after_confirmation.0 > 0;
        if confirmed {
            self.after_confirmation.0 += 1;
        }
        let mut daemon = impact::tests::waiting();
        daemon.policy = policy;
        let template = daemon.sessions.pop().unwrap();
        for (id, left, started) in &mut self.chats {
            if *left > 0 {
                *left -= 1;
            } else if !held {
                *left = self.turn;
                *started += 1;
                if confirmed {
                    self.after_confirmation.1 += 1;
                }
            }
            let mut session = template.clone();
            session.id = *id;
            session.identity = id.to_string();
            session.disposition = match (*left > 0, policy) {
                (false, _) => impact::Disposition::Resumes,
                (true, impact::Policy::WhenIdle) => impact::Disposition::WaitsForIdle,
                (true, impact::Policy::Interrupt) => impact::Disposition::Interrupted,
            };
            daemon.sessions.push(session);
        }
        let mut preview = preview(false);
        preview.replaces_daemon = true;
        preview.daemon = Some(daemon);
        preview
    }
}

/// Runs `chats` through a review opened under `policy` that the person
/// confirms at once, holding new turns as the worker does.
fn confirm_back_to_back(
    policy: impact::Policy,
    mut chats: BackToBack,
) -> (impact::Preview, Drain, BackToBack) {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path().to_owned();
    let runtime = chats.runtime.clone();
    let worker = thread::spawn(move || {
        let mut job = job(&state);
        let waited = wait_for(
            &state,
            &mut job,
            false,
            Opening::Review(policy),
            None,
            Duration::from_secs(30),
            Duration::from_secs(30),
            || crate::instance::UpdateDrain::acquire_in(&runtime).ok(),
            |policy| Ok(chats.observe(policy)),
        );
        let (preview, drain) = waited.unwrap();
        (preview, drain, chats)
    });
    // Turns starting before the confirmation renew a review that waits
    // for them; confirm whichever is current.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let review = published(directory.path(), None);
        let nonce = review.confirmation.unwrap().nonce;
        if decide_at(directory.path(), &review.id, &nonce, Choice::Confirm).is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "no review could be confirmed");
    }
    worker.join().unwrap()
}

/// Chats that keep starting turns back to back would hold a wait for
/// all of them to be idle at once forever. A confirmed update holds
/// their new turns, so it is ready once the turns under way end, within
/// one turn's length, and the held turns start once it lets them.
#[test]
fn a_confirmed_wait_holds_new_turns_and_ends_within_one_turn() {
    let runtime = tempfile::tempdir().unwrap();
    let turn = 12;
    let (preview, drain, mut chats) = confirm_back_to_back(
        impact::Policy::WhenIdle,
        BackToBack::new(runtime.path(), turn),
    );
    assert!(drain.holds());
    assert!(preview.daemon.as_ref().unwrap().ready());
    let (observed, started) = chats.after_confirmation;
    assert!(
        observed <= turn + 1,
        "{observed} observations after confirming"
    );
    assert_eq!(
        started, 0,
        "no new turn starts once the update is confirmed"
    );
    let before: Vec<_> = chats.chats.iter().map(|(_, _, started)| *started).collect();
    drop(drain);
    chats.observe(impact::Policy::WhenIdle);
    let after: Vec<_> = chats.chats.iter().map(|(_, _, started)| *started).collect();
    assert_eq!(
        after,
        before.iter().map(|started| started + 1).collect::<Vec<_>>(),
        "each held turn starts once, when the hold ends"
    );
}

/// By default the update interrupts the turns under way, to resume
/// after it, so a confirmed update goes on at its next look.
#[test]
fn a_confirmed_update_interrupts_turns_by_default() {
    assert_eq!(DEFAULT_POLICY, impact::Policy::Interrupt);
    let runtime = tempfile::tempdir().unwrap();
    let (preview, drain, chats) =
        confirm_back_to_back(DEFAULT_POLICY, BackToBack::new(runtime.path(), 12));
    assert!(drain.holds());
    let daemon = preview.daemon.unwrap();
    assert_eq!(daemon.policy, impact::Policy::Interrupt);
    assert!(
        daemon
            .sessions
            .iter()
            .any(|session| session.disposition == impact::Disposition::Interrupted)
    );
    assert!(
        chats.after_confirmation.0 <= 1,
        "{:?}",
        chats.after_confirmation
    );
    assert_eq!(chats.after_confirmation.1, 0);
}

/// A review left blocked until it expires was refused by the same
/// reasons, and says that it expired.
#[test]
fn a_blocked_review_that_expires_records_its_reasons() {
    let directory = tempfile::tempdir().unwrap();
    let mut job = job(directory.path());
    let result = wait_within(directory.path(), &mut job, Duration::ZERO, |_| {
        Ok(impact::tests::blocked_preview())
    });
    let Err(UpdateError::Refused(refusal)) = result else {
        panic!("a blocked review expired as something other than a refusal: {result:?}");
    };
    assert!(refusal.expired);
    assert!(
        refusal
            .message()
            .starts_with("Update not installed: the review expired while ")
    );
    let unblocked = wait_within(directory.path(), &mut job, Duration::ZERO, |_| {
        Ok(preview(false))
    });
    assert!(matches!(unblocked, Err(UpdateError::Invalid(message)) if message.contains("expired")));
}

/// A computer that slept with a review open wakes with the wall-clock expiry
/// past and time still left before the deadline.
#[test]
fn a_review_left_open_through_sleep_can_be_answered_for_the_time_it_has_left() {
    let left = Duration::from_secs(600);
    let slept = |deadline| Lifetime {
        began: Instant::now(),
        deadline,
        expires_at_unix_ms: now_ms() - 1,
    };
    let mut woken = slept(Instant::now() + left);
    woken.keep_answerable();
    assert!(woken.expires_at_unix_ms > now_ms());
    assert!(woken.expires_at_unix_ms <= now_ms() + left.as_millis() as u64);

    // One still answerable keeps its expiry, so nothing is published again.
    let mut awake = Lifetime::from_now(left);
    let expires = awake.expires_at_unix_ms;
    awake.keep_answerable();
    assert_eq!(awake.expires_at_unix_ms, expires);

    let mut over = slept(Instant::now());
    let expires = over.expires_at_unix_ms;
    over.keep_answerable();
    assert_eq!(over.expires_at_unix_ms, expires);
}

#[test]
fn cancellation_overrides_pending_approval_and_remains_available_while_closing_windows() {
    let directory = tempfile::tempdir().unwrap();
    let mut job = job(directory.path());
    job.confirmation = Some(Confirmation {
        stop: None,
        terminal_command: None,
        nonce: uuid::Uuid::new_v4().to_string(),
        preview: preview(false),
        expires_at_unix_ms: now_ms() + 60_000,
    });
    job.phase = UpdatePhase::AwaitingConfirmation;
    write_job(directory.path(), &job).unwrap();
    let nonce = job.confirmation.as_ref().unwrap().nonce.clone();
    decide_at(directory.path(), &job.id, &nonce, Choice::Confirm).unwrap();
    decide_at(directory.path(), &job.id, &nonce, Choice::Cancel).unwrap();
    assert!(matches!(
        check_cancelled(directory.path(), &job),
        Err(UpdateError::Cancelled)
    ));

    // Approval and a long idle wait must not expire cancellation.
    job.phase = UpdatePhase::WaitingForIdle;
    job.confirmation.as_mut().unwrap().expires_at_unix_ms = 0;
    write_job(directory.path(), &job).unwrap();
    decide_at(directory.path(), &job.id, &nonce, Choice::Cancel).unwrap();

    // Saving windows does not revoke the already reviewed nonce.
    job.phase = UpdatePhase::ClosingWindows;
    write_job(directory.path(), &job).unwrap();
    decide_at(directory.path(), &job.id, &nonce, Choice::Cancel).unwrap();
    assert!(matches!(
        prepared(directory.path(), &mut job),
        Err(UpdateError::Cancelled)
    ));
    assert!(
        job.confirmation.is_some(),
        "a cancelled job cannot reach prepare"
    );
}

#[test]
fn preparation_closes_cancellation_admission_before_source_request() {
    let directory = tempfile::tempdir().unwrap();
    let mut job = job(directory.path());
    job.phase = UpdatePhase::ClosingWindows;
    let nonce = uuid::Uuid::new_v4().to_string();
    job.confirmation = Some(Confirmation {
        stop: None,
        terminal_command: None,
        nonce: nonce.clone(),
        preview: preview(false),
        expires_at_unix_ms: now_ms() + 60_000,
    });
    write_job(directory.path(), &job).unwrap();
    prepared(directory.path(), &mut job).unwrap();
    assert!(job.confirmation.is_none());
    assert!(decide_at(directory.path(), &job.id, &nonce, Choice::Cancel).is_err());
}

#[test]
fn approval_keeps_the_nonce_for_cancellation_after_review() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_owned();
    let worker = thread::spawn(move || {
        let mut job = job(&path);
        wait(&path, &mut job, false, |_| Ok(preview(false))).unwrap();
        job
    });
    let current = published(directory.path(), None);
    let nonce = current.confirmation.as_ref().unwrap().nonce.clone();
    decide_at(directory.path(), &current.id, &nonce, Choice::Confirm).unwrap();
    let mut approved = worker.join().unwrap();
    assert_eq!(approved.confirmation.as_ref().unwrap().nonce, nonce);
    approved.phase = UpdatePhase::ClosingWindows;
    write_job(directory.path(), &approved).unwrap();
    decide_at(directory.path(), &approved.id, &nonce, Choice::Cancel).unwrap();
    assert!(matches!(
        prepared(directory.path(), &mut approved),
        Err(UpdateError::Cancelled)
    ));
}
#[test]
fn cancellation_during_observation_survives_a_changed_preview() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_owned();
    let (observing, entered) = std::sync::mpsc::sync_channel(0);
    let (release, resume) = std::sync::mpsc::sync_channel(0);
    let worker = thread::spawn(move || {
        let mut job = job(&path);
        let mut first = true;
        wait(&path, &mut job, false, |_| {
            if first {
                first = false;
                Ok(preview(false))
            } else {
                observing.send(()).unwrap();
                resume.recv().unwrap();
                Ok(preview(true))
            }
        })
    });
    let current = published(directory.path(), None);
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    decide_at(
        directory.path(),
        &current.id,
        &current.confirmation.as_ref().unwrap().nonce,
        Choice::Cancel,
    )
    .unwrap();
    release.send(()).unwrap();
    assert!(matches!(
        worker.join().unwrap(),
        Err(UpdateError::Cancelled)
    ));
}
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
)]
fn cancellation_during_verification_stops_probe_without_waiting_for_review() {
    let directory = tempfile::tempdir().unwrap();
    let mut job = job(directory.path());
    initialize(directory.path(), &job.id).unwrap();
    job.phase = UpdatePhase::Verifying;
    write_job(directory.path(), &job).unwrap();
    let cancellation = CancellationToken::for_job(directory.path(), &job.id).unwrap();
    let ready = directory.path().join("probe-started");
    let probe_ready = ready.clone();
    let worker = thread::spawn(move || {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "touch \"$1\"; exec sleep 30", "probe"])
            .arg(probe_ready);
        bounded_command(
            &mut command,
            "fixture verification",
            100,
            Duration::from_secs(30),
            &cancellation,
        )
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready.exists() {
        assert!(
            Instant::now() < deadline,
            "verification probe did not start"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(job.confirmation.is_none());
    assert!(cancel_at(directory.path(), &job.id).unwrap());
    assert!(matches!(
        worker.join().unwrap(),
        Err(UpdateError::Cancelled)
    ));
    assert!(
        Instant::now() < deadline,
        "cancellation waited for the probe timeout"
    );
    assert!(matches!(
        check_cancelled(directory.path(), &job),
        Err(UpdateError::Cancelled)
    ));
    assert!(matches!(
        prepared(directory.path(), &mut job),
        Err(UpdateError::Cancelled)
    ));
}

#[test]
fn preparation_atomically_closes_initial_cancellation_nonce() {
    let directory = tempfile::tempdir().unwrap();
    let mut job = job(directory.path());
    initialize(directory.path(), &job.id).unwrap();
    job.phase = UpdatePhase::ClosingWindows;
    write_job(directory.path(), &job).unwrap();
    let token = CancellationToken::for_job(directory.path(), &job.id).unwrap();
    prepared(directory.path(), &mut job).unwrap();
    assert!(!cancel_at(directory.path(), &job.id).unwrap());
    assert!(!token.cancelled());
    assert!(
        !directory
            .path()
            .join(format!("{}.cancel-nonce", job.id))
            .exists()
    );
}
fn stop_list() -> floor_display::StopList {
    floor_display::StopList {
        background_tasks: 0,
        background_identity: String::new(),
        from_version: "0.1.3+local.source".into(),
        items: vec![floor_display::StopItem {
            id: crate::model::TerminalId::new(),
            kind: impact::SessionKind::Terminal,
            label: "build · General · alpha".into(),
            identity: "the reviewed foreground owner".into(),
            running: "shell running `cargo test` (since 13:40)".into(),
            recovery: "screen and directory kept; press Restart in the pane".into(),
        }],
        interrupted_turns: Vec::new(),
    }
}

/// Wait through an entire observation after the decision was consumed.
/// A worker that incorrectly returned success cannot satisfy this barrier.
fn still_waiting<T>(
    directory: &Path,
    job: &UpdateJob,
    observations: &AtomicUsize,
    worker: &thread::JoinHandle<T>,
) {
    let nonce = &job.confirmation.as_ref().unwrap().nonce;
    let path = directory.join(format!("{}.{}.decision", job.id, nonce));
    let deadline = Instant::now() + Duration::from_secs(5);
    while path.exists() {
        assert!(!worker.is_finished(), "decision authorized a stop");
        assert!(Instant::now() < deadline, "decision was not consumed");
        thread::sleep(Duration::from_millis(10));
    }
    let consumed = observations.load(Ordering::Acquire);
    while observations.load(Ordering::Acquire) <= consumed {
        assert!(!worker.is_finished(), "decision authorized a stop");
        assert!(Instant::now() < deadline, "worker stopped observing");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!worker.is_finished(), "decision authorized a stop");
}

#[test]
fn stop_wait_rejects_ordinary_confirmation_policy_and_wrong_digest_until_cancelled() {
    let directory = tempfile::tempdir().unwrap();
    let observations = Arc::new(AtomicUsize::new(0));
    let worker_observations = observations.clone();
    let path = directory.path().to_owned();
    let list = stop_list();
    let worker = thread::spawn(move || {
        let mut job = job(&path);
        wait_stop(&path, &mut job, true, || {
            worker_observations.fetch_add(1, Ordering::Release);
            Ok((preview(false), Some(list.clone())))
        })
    });
    let current = published(directory.path(), None);
    assert!(current.confirmation.as_ref().unwrap().stop.is_some());
    for choice in [
        Choice::Confirm,
        Choice::Policy(impact::Policy::Interrupt),
        Choice::InterruptNow,
        Choice::StopListed {
            items_digest: "another list".into(),
        },
    ] {
        publish_decision(
            directory.path(),
            &current.id,
            &current.confirmation.as_ref().unwrap().nonce,
            choice,
        )
        .unwrap();
        still_waiting(directory.path(), &current, &observations, &worker);
    }
    publish_decision(
        directory.path(),
        &current.id,
        &current.confirmation.as_ref().unwrap().nonce,
        Choice::Cancel,
    )
    .unwrap();
    assert!(matches!(
        worker.join().unwrap(),
        Err(UpdateError::Cancelled)
    ));
}

#[test]
fn stop_wait_returns_only_the_exact_list_authorized_by_stop_listed() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_owned();
    let list = stop_list();
    let expected = list.clone();
    let worker = thread::spawn(move || {
        let mut job = job(&path);
        let result = wait_stop(&path, &mut job, true, || {
            Ok((preview(false), Some(list.clone())))
        });
        assert!(
            job.confirmation
                .as_ref()
                .is_some_and(|confirmation| confirmation.stop.is_some())
        );
        result
    });
    let current = published(directory.path(), None);
    let listed = current
        .confirmation
        .as_ref()
        .unwrap()
        .stop
        .as_ref()
        .unwrap();
    assert_eq!(listed, &expected);
    publish_decision(
        directory.path(),
        &current.id,
        &current.confirmation.as_ref().unwrap().nonce,
        Choice::StopListed {
            items_digest: listed.digest(),
        },
    )
    .unwrap();
    let approved = worker.join().unwrap().unwrap().unwrap();
    assert_eq!(approved.list, expected);
    assert_eq!(approved.preview, preview(false));
    assert!(!approved.renewed);
}

#[test]
fn changed_stop_list_reasks_and_cannot_reuse_a_stale_digest() {
    let directory = tempfile::tempdir().unwrap();
    let changed = Arc::new(AtomicBool::new(false));
    let worker_changed = changed.clone();
    let observations = Arc::new(AtomicUsize::new(0));
    let worker_observations = observations.clone();
    let path = directory.path().to_owned();
    let list = stop_list();
    let worker = thread::spawn(move || {
        let mut job = job(&path);
        wait_stop(&path, &mut job, true, || {
            worker_observations.fetch_add(1, Ordering::Release);
            let mut current = list.clone();
            if worker_changed.load(Ordering::Acquire) {
                current.items[0].running = "shell running `cargo publish` (since 13:41)".into();
                current.items[0].identity = "a replacement foreground owner".into();
            }
            Ok((preview(false), Some(current)))
        })
    });
    let first = published(directory.path(), None);
    let first_confirmation = first.confirmation.as_ref().unwrap();
    let stale_digest = first_confirmation.stop.as_ref().unwrap().digest();
    changed.store(true, Ordering::Release);
    publish_decision(
        directory.path(),
        &first.id,
        &first_confirmation.nonce,
        Choice::StopListed {
            items_digest: stale_digest.clone(),
        },
    )
    .unwrap();
    let second = published(directory.path(), Some(&first_confirmation.nonce));
    let second_confirmation = second.confirmation.as_ref().unwrap();
    let current_digest = second_confirmation.stop.as_ref().unwrap().digest();
    assert_ne!(current_digest, stale_digest);
    assert!(!worker.is_finished());
    publish_decision(
        directory.path(),
        &second.id,
        &second_confirmation.nonce,
        Choice::StopListed {
            items_digest: stale_digest,
        },
    )
    .unwrap();
    still_waiting(directory.path(), &second, &observations, &worker);
    publish_decision(
        directory.path(),
        &second.id,
        &second_confirmation.nonce,
        Choice::StopListed {
            items_digest: current_digest.clone(),
        },
    )
    .unwrap();
    let approved = worker.join().unwrap().unwrap().unwrap();
    assert!(approved.renewed);
    let returned = approved.list;
    assert_eq!(returned.digest(), current_digest);
    assert_eq!(returned.items[0].identity, "a replacement foreground owner");
}
#[test]
fn typed_stop_keeps_cancellation_available_until_the_first_destructive_request() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_owned();
    let worker = thread::spawn(move || {
        let mut job = job(&path);
        initialize(&path, &job.id).unwrap();
        let list = stop_list();
        wait_stop(&path, &mut job, true, || {
            Ok((preview(false), Some(list.clone())))
        })
        .unwrap();
        job
    });
    let current = published(directory.path(), None);
    let confirmation = current.confirmation.as_ref().unwrap();
    decide_at(
        directory.path(),
        &current.id,
        &confirmation.nonce,
        Choice::StopListed {
            items_digest: confirmation.stop.as_ref().unwrap().digest(),
        },
    )
    .unwrap();
    let mut approved = worker.join().unwrap();
    assert!(approved.confirmation.as_ref().unwrap().stop.is_some());
    assert!(cancel_at(directory.path(), &approved.id).unwrap());
    assert!(matches!(
        prepared(directory.path(), &mut approved),
        Err(UpdateError::Cancelled)
    ));
}

#[test]
fn ctrl_c_during_stop_observation_survives_a_changed_preview() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_owned();
    let (observing, entered) = std::sync::mpsc::sync_channel(0);
    let (release, resume) = std::sync::mpsc::sync_channel(0);
    let worker = thread::spawn(move || {
        let mut job = job(&path);
        initialize(&path, &job.id).unwrap();
        let list = stop_list();
        let mut first = true;
        wait_stop(&path, &mut job, true, || {
            if first {
                first = false;
                Ok((preview(false), Some(list.clone())))
            } else {
                observing.send(()).unwrap();
                resume.recv().unwrap();
                let mut changed = list.clone();
                changed.items[0]
                    .identity
                    .push_str(" changed foreground owner");
                Ok((preview(true), Some(changed)))
            }
        })
    });
    let current = published(directory.path(), None);
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(cancel_at(directory.path(), &current.id).unwrap());
    release.send(()).unwrap();
    assert!(matches!(
        worker.join().unwrap(),
        Err(UpdateError::Cancelled)
    ));
}

/// A review whose blocked terminal needs the whole service stopped, with
/// a conversation that waits for idle until interruption is chosen.
fn service_floor_preview() -> impact::Preview {
    use crate::model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, TerminalId};
    let mut previous = preview(false);
    previous.daemon = Some(impact::DaemonImpact {
        capability: crate::terminal_ipc::ShutdownCapability {
            proof: HostSessionProof {
                host_session_id: HostSessionId::new("floor"),
                boot_id: BootId::new("floor"),
                host_incarnation: HostIncarnation::new("floor"),
            },
            token: "floor".into(),
            inventory_generation: 1,
            live_terminals: 1,
            background_subagents: 0,
            background_identity: String::new(),
            expires_at_unix_ms: i64::MAX,
        },
        policy: impact::Policy::WhenIdle,
        blockers: Vec::new(),
        sessions: [
            (impact::SessionKind::Terminal, impact::Disposition::Blocked),
            (
                impact::SessionKind::NativeChat,
                impact::Disposition::WaitsForIdle,
            ),
        ]
        .into_iter()
        .map(|(kind, disposition)| impact::SessionImpact {
            id: TerminalId::new(),
            kind,
            title: "reviewed pane".into(),
            identity: "reviewed exact owner".into(),
            disposition,
            reason: "".into(),
            paired_input_pending: false,
            input_only_consent: None,
            interrupted_subagents: Vec::new(),
        })
        .collect(),
    });
    previous
}

/// `preview`, a [`service_floor_preview`], as the worker observes it
/// under `policy`: choosing interruption turns the waiting conversation's
/// turn into one the update interrupts.
fn service_floor_under(preview: &impact::Preview, policy: impact::Policy) -> impact::Preview {
    let mut preview = preview.clone();
    if policy == impact::Policy::Interrupt {
        let daemon = preview.daemon.as_mut().unwrap();
        daemon.policy = impact::Policy::Interrupt;
        daemon.sessions[1].disposition = impact::Disposition::Interrupted;
    }
    preview
}

/// Started from a window, confirming a blocked review refuses it at once,
/// for what holds it back: going on would save and freeze every window
/// only to reach the stop that a terminal alone can confirm. Started from
/// a terminal, confirming goes on to that stop.
#[test]
fn confirming_a_blocked_review_from_a_window_refuses_it_before_closing_windows() {
    for terminal in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_owned();
        // One observation of the same panes throughout: a preview built
        // afresh names new panes, which is a different review.
        let mut blocked = impact::tests::blocked_preview();
        if !terminal {
            // A window refuses at once, without first waiting for a
            // conversation that is finishing its turn.
            blocked.daemon.as_mut().unwrap().sessions[1].disposition =
                impact::Disposition::WaitsForIdle;
        }
        let expected = blocked.refusal();
        let worker = thread::spawn(move || {
            let mut job = job(&path);
            wait(&path, &mut job, terminal, |_| Ok(blocked.clone()))
        });
        let current = published(directory.path(), None);
        let review = current.confirmation.as_ref().unwrap();
        // Only a window's review needs to say where blocked work can be
        // stopped: a terminal's review goes on to its stop list.
        assert_eq!(
            review.terminal_command.as_deref(),
            (!terminal).then_some("cagents daemon upgrade")
        );
        decide_at(
            directory.path(),
            &current.id,
            &review.nonce,
            Choice::Confirm,
        )
        .unwrap();
        match worker.join().unwrap() {
            Err(UpdateError::Refused(refusal)) if !terminal => {
                assert_eq!(Some(*refusal), expected);
            }
            Ok(_) if terminal => {}
            other => panic!("terminal {terminal}: {other:?}"),
        }
    }
}

#[test]
fn acknowledged_cancel_wins_over_a_final_window_checkpoint_refusal() {
    for cancel_during_check in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path();
        let mut job = job(state);
        let id = job.id.clone();
        job.phase = UpdatePhase::ClosingWindows;
        initialize(state, &id).unwrap();
        write_job(state, &job).unwrap();

        let result = check_before_window_preparation(state, &mut job, || {
            if cancel_during_check {
                assert!(cancel_at(state, &id).unwrap());
            }
            Err(invalid("retained checkpoint"))
        });
        if cancel_during_check {
            assert!(matches!(result, Err(UpdateError::Cancelled)));
        } else {
            assert_eq!(result.unwrap_err().to_string(), "retained checkpoint");
            assert!(!cancel_at(state, &id).unwrap());
        }
    }
}

#[test]
fn window_review_refuses_a_retained_checkpoint_before_it_can_prepare_windows() {
    const PRIVATE: &str = "CAGENTS_TEST_WINDOW_CHECKPOINT_REVIEW";
    let Some(root) = std::env::var_os(PRIVATE) else {
        let root = tempfile::tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
            .env(PRIVATE, root.path())
            .env("HOME", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_STATE_HOME", root.path().join("state"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    };
    let state = PathBuf::from(root);
    let mut ready = working_preview();
    ready.replaces_daemon = true;
    let daemon = ready.daemon.as_mut().unwrap();
    daemon.sessions.clear();
    daemon.capability.live_terminals = 0;
    assert!(daemon.ready());
    let mut checkpoint = crate::upgrade::handoff::Checkpoint::new(
        daemon.capability.proof.clone(),
        vec![],
        vec![],
        vec![],
    );
    checkpoint.phase = crate::upgrade::handoff::Phase::Ready;
    let store = crate::upgrade::handoff::Store::discover().unwrap();
    store.save(&checkpoint).unwrap();
    let before = fs::read(&store.path).unwrap();
    let worker = thread::spawn({
        let state = state.clone();
        let ready = ready.clone();
        move || {
            let mut job = job(&state);
            wait_within(&state, &mut job, Duration::from_secs(5), |_| {
                Ok(ready.clone())
            })
        }
    });
    while !worker.is_finished() {
        if let Ok(bytes) = fs::read(state.join("status.json")) {
            let published: UpdateJob = serde_json::from_slice(&bytes).unwrap();
            let review = published.confirmation.unwrap();
            assert!(review.terminal_command.is_none());
            decide_at(&state, &published.id, &review.nonce, Choice::Confirm).unwrap();
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let error = worker
        .join()
        .unwrap()
        .expect_err("the window review admitted an update with an earlier checkpoint");
    assert!(error.to_string().contains("checkpoint"), "{error}");
    assert_eq!(fs::read(&store.path).unwrap(), before);

    // A checkpoint found while refreshing the preview must not override
    // a cancellation already acknowledged for that review.
    let held = state.join("held-checkpoint");
    fs::rename(&store.path, &held).unwrap();
    let next_state = state.join("next");
    fs::create_dir(&next_state).unwrap();
    let (observing, entered) = std::sync::mpsc::sync_channel(0);
    let (release, resume) = std::sync::mpsc::sync_channel(0);
    let worker = thread::spawn({
        let state = next_state.clone();
        move || {
            let mut job = job(&state);
            let mut first = true;
            wait(&state, &mut job, false, |_| {
                if first {
                    first = false;
                } else {
                    observing.send(()).unwrap();
                    resume.recv().unwrap();
                }
                Ok(ready.clone())
            })
        }
    });
    let current = published(&next_state, None);
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    fs::rename(&held, &store.path).unwrap();
    decide_at(
        &next_state,
        &current.id,
        &current.confirmation.as_ref().unwrap().nonce,
        Choice::Cancel,
    )
    .unwrap();
    release.send(()).unwrap();
    assert!(matches!(
        worker.join().unwrap(),
        Err(UpdateError::Cancelled)
    ));
    assert_eq!(fs::read(&store.path).unwrap(), before);
}

/// Choosing interruption on a review that needs the service stopped
/// approves it into that stop only from a terminal, which can confirm the
/// stop. From a window, the review stays open for a decision.
#[test]
fn choosing_interruption_from_a_window_leaves_a_service_floor_review_open() {
    for terminal in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let observations = Arc::new(AtomicUsize::new(0));
        let worker_observations = observations.clone();
        let path = directory.path().to_owned();
        let floor = service_floor_preview();
        let worker = thread::spawn(move || {
            let mut job = job(&path);
            initialize(&path, &job.id).unwrap();
            wait(&path, &mut job, terminal, |policy| {
                worker_observations.fetch_add(1, Ordering::Release);
                Ok(service_floor_under(&floor, policy))
            })
        });
        let current = published(directory.path(), None);
        decide_at(
            directory.path(),
            &current.id,
            &current.confirmation.as_ref().unwrap().nonce,
            Choice::Policy(impact::Policy::Interrupt),
        )
        .unwrap();
        if terminal {
            assert!(
                worker.join().unwrap().is_ok(),
                "a terminal goes on to the stop list"
            );
            continue;
        }
        still_waiting(directory.path(), &current, &observations, &worker);
        let reopened = published(
            directory.path(),
            Some(&current.confirmation.as_ref().unwrap().nonce),
        );
        assert_eq!(reopened.phase, UpdatePhase::AwaitingConfirmation);
        assert!(cancel_at(directory.path(), &reopened.id).unwrap());
        assert!(matches!(
            worker.join().unwrap(),
            Err(UpdateError::Cancelled)
        ));
    }
}

#[test]
fn interruption_choice_advances_only_the_same_service_floor_owners() {
    let previous = service_floor_preview();
    let mut current = previous.clone();
    let daemon = current.daemon.as_mut().unwrap();
    daemon.policy = impact::Policy::Interrupt;
    daemon.sessions[1].disposition = impact::Disposition::Interrupted;
    daemon.sessions[1]
        .interrupted_subagents
        .push("background task".into());
    assert!(policy_choice_approves_service_floor(
        &previous,
        &current,
        impact::Policy::Interrupt
    ));
    for change in [
        "candidate",
        "owner",
        "extra pane",
        "new work",
        "no service floor",
    ] {
        let mut changed = current.clone();
        match change {
            "candidate" => changed.candidate.digest.push_str(" changed"),
            "owner" => changed.daemon.as_mut().unwrap().sessions[1]
                .identity
                .push_str(" changed"),
            "extra pane" => {
                let daemon = changed.daemon.as_mut().unwrap();
                let mut extra = daemon.sessions[1].clone();
                extra.id = crate::model::TerminalId::new();
                daemon.sessions.push(extra);
            }
            "new work" => {
                changed.daemon.as_mut().unwrap().sessions[1].disposition =
                    impact::Disposition::WaitsForIdle
            }
            "no service floor" => {
                changed.daemon.as_mut().unwrap().sessions[0].disposition =
                    impact::Disposition::Continues
            }
            _ => unreachable!(),
        }
        assert!(
            !policy_choice_approves_service_floor(&previous, &changed, impact::Policy::Interrupt),
            "{change}"
        );
    }
}

fn review_change_requires_new_confirmation(change: impl Fn(&mut impact::Preview) + Send + 'static) {
    let directory = tempfile::tempdir().unwrap();
    let changed = Arc::new(AtomicBool::new(false));
    let worker_changed = changed.clone();
    let path = directory.path().to_owned();
    let pane = crate::model::TerminalId::new();
    let worker = thread::spawn(move || {
        let mut job = job(&path);
        wait(&path, &mut job, false, |_| {
            let mut preview = preview(false);
            preview.labels.names.insert(pane, "reviewed pane".into());
            preview.labels.details.panes.insert(
                pane,
                source_inspection::InspectedPane {
                    kind: impact::SessionKind::NativeChat,
                    outcome: source_inspection::SavedOutcome::Unchanged,
                    detail: String::new(),
                },
            );
            if worker_changed.load(Ordering::Acquire) {
                change(&mut preview);
            }
            Ok(preview)
        })
    });
    let first = published(directory.path(), None);
    let first_confirmation = first.confirmation.as_ref().unwrap();
    changed.store(true, Ordering::Release);
    publish_decision(
        directory.path(),
        &first.id,
        &first_confirmation.nonce,
        Choice::Confirm,
    )
    .unwrap();
    let second = published(directory.path(), Some(&first_confirmation.nonce));
    let second_confirmation = second.confirmation.as_ref().unwrap();
    assert_eq!(second.phase, UpdatePhase::AwaitingConfirmation);
    assert!(!worker.is_finished());
    assert_ne!(first_confirmation.nonce, second_confirmation.nonce);
    assert_eq!(
        first_confirmation.preview.candidate,
        second_confirmation.preview.candidate
    );
    publish_decision(
        directory.path(),
        &second.id,
        &second_confirmation.nonce,
        Choice::Confirm,
    )
    .unwrap();
    assert_eq!(worker.join().unwrap().unwrap(), second_confirmation.preview);
}

#[test]
fn pane_outcome_change_requires_a_new_nonce() {
    review_change_requires_new_confirmation(|preview| {
        preview
            .labels
            .details
            .panes
            .values_mut()
            .next()
            .unwrap()
            .outcome = source_inspection::SavedOutcome::Resumes;
    });
}

#[test]
fn added_notice_requires_a_new_nonce() {
    review_change_requires_new_confirmation(|preview| {
        preview
            .labels
            .details
            .notices
            .push("Some saved panes could not be checked. Review their recovery steps.".into());
    });
}

#[test]
fn pane_kind_change_requires_a_new_nonce_even_in_a_collapsed_group() {
    review_change_requires_new_confirmation(|preview| {
        preview
            .labels
            .details
            .panes
            .values_mut()
            .next()
            .unwrap()
            .kind = impact::SessionKind::Terminal;
    });
}

fn parkable_idle_preview() -> impact::Preview {
    let mut preview = impact::tests::blocked_preview();
    let daemon = preview.daemon.as_mut().unwrap();
    daemon.blockers.clear();
    daemon.sessions[0].disposition = impact::Disposition::Blocked;
    daemon.sessions[0].reason =
        impact::SessionCause::idle_cannot_carry("Upgrade native source recipe is inconsistent");
    daemon.sessions[1].disposition = impact::Disposition::Continues;
    preview
}

fn stop_list_for_parkable(preview: &impact::Preview) -> floor_display::StopList {
    let daemon = preview.daemon.as_ref().unwrap();
    floor_display::StopList {
        from_version: "0.2.15".into(),
        background_tasks: 0,
        background_identity: String::new(),
        items: daemon
            .parkable_idle_sessions()
            .into_iter()
            .map(|session| floor_display::StopItem {
                id: session.id,
                kind: impact::SessionKind::NativeChat,
                label: session.title.clone(),
                identity: format!("stop-item:{}", session.identity),
                running: "Claude chat, idle".into(),
                recovery: "press Resume in the pane".into(),
            })
            .collect(),
        interrupted_turns: Vec::new(),
    }
}

#[test]
fn window_update_can_park_idle_blocked_sessions_via_stop_listed_and_authorize_wait_stop() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_owned();
    let preview = parkable_idle_preview();
    let daemon = preview.daemon.as_ref().unwrap();
    assert!(daemon.parkable_idle_only());
    let digest = daemon.parkable_idle_digest().unwrap();
    let expected_list = stop_list_for_parkable(&preview);
    let worker_preview = preview.clone();
    let worker_list = expected_list.clone();

    let worker = thread::spawn(move || {
        let mut job = job(&path);
        let confirmed = wait(&path, &mut job, false, |_| Ok(worker_preview.clone()))?;
        let stopped = wait_stop(&path, &mut job, false, || {
            Ok((confirmed.clone(), Some(worker_list.clone())))
        })?;
        Ok::<_, UpdateError>((confirmed, stopped))
    });

    let current = published(directory.path(), None);
    let review = current.confirmation.as_ref().unwrap();
    decide_at(
        directory.path(),
        &current.id,
        &review.nonce,
        Choice::StopListed {
            items_digest: digest,
        },
    )
    .unwrap();

    let (confirmed, stopped) = worker.join().unwrap().unwrap();
    assert_eq!(confirmed, preview);
    let stopped = stopped.expect("pre-approved park-idle stop must be authorized");
    assert_eq!(stopped.list, expected_list);
    assert!(!stopped.renewed);
}

#[test]
fn window_update_rejects_park_idle_when_live_blocker_or_changed_inventory_appears() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_owned();
    let preview = parkable_idle_preview();
    let digest = preview
        .daemon
        .as_ref()
        .unwrap()
        .parkable_idle_digest()
        .unwrap();

    // Wrong digest must not approve parking.
    let mut wrong_preview = preview.clone();
    let initial_wrong_preview = wrong_preview.clone();
    let worker_path = path.clone();
    let observations = Arc::new(AtomicUsize::new(0));
    let worker_observations = observations.clone();
    let worker = thread::spawn(move || {
        let mut job = job(&worker_path);
        wait(&worker_path, &mut job, false, |_| {
            worker_observations.fetch_add(1, Ordering::Release);
            Ok(initial_wrong_preview.clone())
        })
    });
    let current = published(directory.path(), None);
    publish_decision(
        directory.path(),
        &current.id,
        &current.confirmation.as_ref().unwrap().nonce,
        Choice::StopListed {
            items_digest: "stale-digest".into(),
        },
    )
    .unwrap();
    still_waiting(directory.path(), &current, &observations, &worker);
    publish_decision(
        directory.path(),
        &current.id,
        &current.confirmation.as_ref().unwrap().nonce,
        Choice::Cancel,
    )
    .unwrap();
    assert!(matches!(
        worker.join().unwrap(),
        Err(UpdateError::Refused(_))
    ));

    // If the stop list later adds a live terminal or changes owner identity,
    // wait_stop must refuse instead of silently stopping the changed inventory.
    let second_directory = tempfile::tempdir().unwrap();
    wrong_preview.daemon.as_mut().unwrap().sessions[0]
        .identity
        .push_str("-replaced");
    let changed_list = stop_list_for_parkable(&wrong_preview);
    let worker_path = second_directory.path().to_owned();
    let worker_preview = preview.clone();
    let worker = thread::spawn(move || {
        let mut job = job(&worker_path);
        let _confirmed = wait(
            &worker_path,
            &mut job,
            false,
            |_| Ok(worker_preview.clone()),
        )?;
        wait_stop(&worker_path, &mut job, false, || {
            Ok((wrong_preview.clone(), Some(changed_list.clone())))
        })
    });
    let current = published(second_directory.path(), None);
    decide_at(
        second_directory.path(),
        &current.id,
        &current.confirmation.as_ref().unwrap().nonce,
        Choice::StopListed {
            items_digest: digest,
        },
    )
    .unwrap();
    let error = worker
        .join()
        .unwrap()
        .expect_err("changed owner must not reuse park-idle consent");
    assert!(
        error
            .to_string()
            .contains("system terminal outside cagents"),
        "{error}"
    );
}

#[test]
fn window_park_idle_survives_wait_approved_for_terminal_input_settling() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_owned();
    let mut preview = parkable_idle_preview();
    preview.daemon.as_mut().unwrap().sessions[1].kind = impact::SessionKind::Terminal;
    let digest = preview
        .daemon
        .as_ref()
        .unwrap()
        .parkable_idle_digest()
        .unwrap();
    let mut settling = preview.clone();
    settling.daemon.as_mut().unwrap().sessions[1].disposition = impact::Disposition::WaitsForIdle;
    settling.daemon.as_mut().unwrap().sessions[1].reason =
        impact::SessionCause::TerminalInputSettling;
    let expected_list = stop_list_for_parkable(&preview);
    let worker_preview = preview.clone();
    let worker_settling = settling.clone();
    let worker_list = expected_list.clone();

    let worker = thread::spawn(move || {
        let mut job = job(&path);
        let confirmed = wait(&path, &mut job, false, |_| Ok(worker_preview.clone()))?;
        let mut polls = 0usize;
        let settled = wait_approved(&path, &mut job, false, worker_settling.clone(), |_| {
            polls += 1;
            if polls == 1 {
                Ok(worker_settling.clone())
            } else {
                Ok(confirmed.clone())
            }
        })?;
        let stopped = wait_stop(&path, &mut job, false, || {
            Ok((settled.clone(), Some(worker_list.clone())))
        })?;
        Ok::<_, UpdateError>((settled, stopped))
    });

    let current = published(directory.path(), None);
    decide_at(
        directory.path(),
        &current.id,
        &current.confirmation.as_ref().unwrap().nonce,
        Choice::StopListed {
            items_digest: digest,
        },
    )
    .unwrap();

    let (settled, stopped) = worker.join().unwrap().unwrap();
    assert_eq!(settled, preview);
    assert_eq!(stopped.unwrap().list, expected_list);
}

#[test]
fn park_idle_approval_refuses_interrupted_turns_and_service_stops() {
    let preview = parkable_idle_preview();
    let digest = preview
        .daemon
        .as_ref()
        .unwrap()
        .parkable_idle_digest()
        .unwrap();
    let approval = ParkIdleApproval::from_preview(&preview, &digest).unwrap();

    // Any interrupted turn in the stop list must be rejected.
    let mut with_interrupted = stop_list_for_parkable(&preview);
    with_interrupted
        .interrupted_turns
        .push("Active conversation".into());
    assert!(!approval.authorizes_stop(&preview, &with_interrupted));

    // Any background task count must be rejected.
    let mut with_background = stop_list_for_parkable(&preview);
    with_background.background_tasks = 1;
    assert!(!approval.authorizes_stop(&preview, &with_background));

    // A service stop that includes a non-parkable session/terminal in the
    // stop list must be rejected.
    let mut with_terminal = stop_list_for_parkable(&preview);
    with_terminal.items.push(floor_display::StopItem {
        id: preview.daemon.as_ref().unwrap().sessions[1].id,
        kind: impact::SessionKind::Terminal,
        label: "Shell".into(),
        identity: "shell".into(),
        running: "zsh".into(),
        recovery: "restart".into(),
    });
    assert!(!approval.authorizes_stop(&preview, &with_terminal));

    // A preview where another session is Interrupted cannot create a
    // ParkIdleApproval at all.
    let mut interrupted_preview = preview.clone();
    interrupted_preview.daemon.as_mut().unwrap().policy = impact::Policy::Interrupt;
    interrupted_preview.daemon.as_mut().unwrap().sessions[1].disposition =
        impact::Disposition::Interrupted;
    assert!(
        interrupted_preview
            .daemon
            .as_ref()
            .unwrap()
            .parkable_idle_digest()
            .is_none()
    );
    assert!(ParkIdleApproval::from_preview(&interrupted_preview, &digest).is_none());
}
