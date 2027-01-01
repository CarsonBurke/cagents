use super::*;
use crate::agent::muse::SANDBOXED_ALLOW_ALL;
use serde_json::value::RawValue;

/// Names what a helper for which [`RemoteActor::predates_full_access`] calls
/// Allow all as what it is: Muse goes on in its sandbox there, and nobody chose
/// otherwise. What the conversation is taken to have follows it to its next
/// process, a terminal or another account.
pub(super) fn name_sandboxed_modes(snapshot: &mut Snapshot) {
    let modes = [
        &mut snapshot.permission_mode,
        &mut snapshot.next_permission_mode,
        &mut snapshot.refused_permission_mode,
    ];
    let offered = snapshot.capabilities.permission_modes.iter_mut();
    for mode in modes.into_iter().flatten().chain(offered) {
        if mode == chat::ANTIGRAVITY_BYPASS {
            *mode = SANDBOXED_ALLOW_ALL.to_owned();
        }
    }
}

/// Why an idle provider isn't known to have retired.
pub struct RetirementUnconfirmed {
    pub(super) error: String,
    /// The proxy whose helper didn't answer, and until when that helper may
    /// still act on the request.
    pub(super) pending: Option<(RemoteActor, Instant)>,
}

impl RetirementUnconfirmed {
    /// Waits until the helper can't act on the request any more, which the
    /// caller's reservation of the chat has to outlast. The observer then
    /// learns the result of any close already admitted.
    pub fn wait(self) -> String {
        if let Some((actor, deadline)) = self.pending {
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
            actor
                .0
                .retirement_unconfirmed
                .store(true, Ordering::Release);
            actor.0.wake.notify();
        }
        self.error
    }

    /// [`Self::wait`] on a thread of its own, if there is anything to wait
    /// for, and then `done`.
    pub fn wait_aside(self, done: impl FnOnce(String) + Send + 'static) {
        if self.pending.is_some() {
            thread::spawn(move || done(self.wait()));
        } else {
            done(self.error);
        }
    }
}

impl RecordReads {
    /// Reads the snapshot a helper left when it ended, which holds whatever
    /// changed since the read before.
    fn after_the_end(&mut self, last: &Snapshot, again: &[String]) -> Unread {
        let ended = std::mem::replace(&mut self.ended, true);
        Unread {
            items: last
                .items
                .iter()
                .filter(|item| !ended || again.contains(&item.id))
                .map(|item| item.as_ref().clone())
                .collect(),
            has_earlier: self.received == 0 && last.has_earlier,
            newest: last.items.last().map(|item| item.id.clone()),
            gone: again
                .iter()
                .filter(|id| !last.items.iter().any(|item| item.id == **id))
                .cloned()
                .collect(),
            ..Unread::default()
        }
    }
}

impl From<String> for RetirementUnconfirmed {
    fn from(error: String) -> Self {
        Self {
            error,
            pending: None,
        }
    }
}

impl std::fmt::Debug for RetirementUnconfirmed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(formatter)
    }
}

impl RemoteActor {
    pub fn call<T: DeserializeOwned>(&self, method: &str, args: Value) -> Result<T, String> {
        self.call_until(method, args, Instant::now() + TIMEOUT)
    }
    pub(in crate::chat::runtime) fn call_until<T: DeserializeOwned>(
        &self,
        method: &str,
        args: Value,
        deadline: Instant,
    ) -> Result<T, String> {
        self.answer_until(method, args, deadline)?
    }
    /// The helper's state, unless its revision still is `after`.
    pub(super) fn read_state(&self, after: u64) -> Result<Option<Resident>, String> {
        self.read_state_until(after, Instant::now() + TIMEOUT)
    }
    pub(super) fn read_state_until(
        &self,
        after: u64,
        deadline: Instant,
    ) -> Result<Option<Resident>, String> {
        let state: Option<Reading<Resident>> =
            self.call_until("state", json!([after]), deadline)?;
        Ok(state.map(|Reading(state)| state))
    }
    pub(super) fn answer<T: DeserializeOwned>(
        &self,
        method: &str,
        args: Value,
    ) -> Result<Result<T, String>, String> {
        self.answer_until(method, args, Instant::now() + TIMEOUT)
    }
    /// One request, keeping the helper's own refusal apart from a failed
    /// exchange. The outer error means the request may or may not have
    /// reached the helper; the inner one is the helper's answer.
    pub(super) fn answer_until<T: DeserializeOwned>(
        &self,
        method: &str,
        args: Value,
        deadline: Instant,
    ) -> Result<Result<T, String>, String> {
        if self.0.close_only && !close_only_method(method) {
            return Ok(Err(close_only_refusal()));
        }
        let response: Result<Box<RawValue>, String> = exchange(
            &self.0.socket,
            &self.0.identity.record,
            &Invocation {
                proof: self.0.proof.clone(),
                epoch: Some(self.0.epoch),
                method: method.into(),
                args,
            },
            deadline,
        )?;
        match response {
            Ok(value) => serde_json::from_str(value.get())
                .map(Ok)
                .map_err(|error| error.to_string()),
            Err(refusal) => Ok(Err(refusal)),
        }
    }
    pub fn enqueue(
        &self,
        run: Option<crate::model::RunId>,
        command: Command,
    ) -> Result<crossbeam_channel::Receiver<Result<(), Rejection>>, String> {
        let payload = self.input(run, command, false, false)?;
        self.enqueue_payload(payload)
    }
    /// `command` as its helper takes it. One that doesn't bind its requests
    /// is told its provider's id, for a prompt that still waits as it was
    /// read. An answer to the prompt alone is sent with the whole prompt,
    /// which the helper compares.
    pub(super) fn input(
        &self,
        run: Option<crate::model::RunId>,
        mut command: Command,
        decline_only: bool,
        by_agent: bool,
    ) -> Result<InputPayload, String> {
        if let Command::SetPermissionMode { mode } = &mut command
            && mode == SANDBOXED_ALLOW_ALL
            && self.predates_full_access()
        {
            // As its helper names it; see [`name_sandboxed_modes`].
            *mode = chat::ANTIGRAVITY_BYPASS.to_owned();
        }
        let shown = match &command {
            Command::Answer { request_id, .. } | Command::RevisePlan { request_id, .. }
                if !self.state().binds_requests =>
            {
                request_id.clone()
            }
            _ => {
                return Ok(InputPayload::Command {
                    run,
                    command,
                    decline_only,
                    by_agent,
                });
            }
        };
        // The answer would wait for an earlier input, so what the prompt says
        // is read once that is settled.
        self.await_settled_input(Instant::now() + ACKNOWLEDGEMENT_WAIT)?;
        self.refresh_state()?;
        let state = self.state();
        let raw = state
            .helper_request(&shown)
            .ok_or_else(|| chat::PROMPT_GONE.to_owned())?;
        if let Command::Answer { request_id, .. } | Command::RevisePlan { request_id, .. } =
            &mut command
        {
            request_id.clone_from(&raw);
        }
        let request = state.requests.iter().find(|request| request.id == shown);
        // An answer sent with its prompt doesn't say that an agent gave it,
        // and a helper that shows its provider's ids may not read that it did.
        if by_agent {
            let request = request
                .filter(|request| !request.only_a_person_answers())
                .ok_or(chat::PERSON_ONLY)?;
            // Which mode an agent may approve a plan into is its caller's to
            // check.
            if let Command::Answer { action, .. } = &command
                && request.kind != chat::RequestKind::Plan
                && !request.answers_alone(action)
            {
                return Err(chat::REVIEW_LASTING.into());
            }
        }
        if run.is_none()
            && let Command::Answer { action, .. } = &command
            && let Some(request) = request
            && request.answers_alone(action)
            && let Some(reading) = state
                .request_readings
                .get(&shown)
                .and_then(|reading| reading.answers.get(action))
            && (!decline_only || *reading == chat::PlainAnswer::Refuse)
        {
            // Outlasts an earlier input that is still being settled.
            let wait = u64::try_from(2 * ACKNOWLEDGEMENT_WAIT.as_millis()).unwrap_or(u64::MAX);
            let mut expected = chat::Request {
                id: raw,
                ..request.clone()
            };
            expected.forget_unread_subject();
            return Ok(InputPayload::Pending(Box::new(chat::PendingAnswer {
                expected,
                answer: command,
                expires_at_ms: chat::now_ms().unwrap_or_default().saturating_add(wait),
            })));
        }
        Ok(InputPayload::Command {
            run,
            command,
            decline_only,
            by_agent,
        })
    }
    /// Names `expected`, and the prompt `answer` answers, as the helper does.
    fn address_to_helper(
        &self,
        expected: &mut chat::Request,
        answer: Option<&mut Command>,
    ) -> Result<(), Rejection> {
        let known = self
            .state()
            .helper_request(&expected.id)
            .ok_or_else(|| Rejection::Refused(chat::REVIEW_SUPERSEDED.into()))?;
        if let Some(Command::Answer { request_id, .. }) = answer {
            request_id.clone_from(&known);
        }
        expected.id = known;
        expected.forget_unread_subject();
        Ok(())
    }
    /// Reserve this answer's place without waiting for an unconfirmed input.
    pub(in crate::chat::runtime) fn reserve_reviewed(
        &self,
        mut review: chat::ReviewedAnswer,
    ) -> Result<impl FnOnce() -> Result<(), Rejection> + use<>, Rejection> {
        if !review.is_consistent() {
            return Err(Rejection::Refused(
                "A reviewed answer must answer its own request".into(),
            ));
        }
        self.address_to_helper(&mut review.expected, review.answer.as_mut())?;
        let reserved = self
            .reserve_input(InputPayload::Reviewed(Box::new(review)), Duration::ZERO)
            .map_err(Rejection::Refused)?;
        let actor = self.clone();
        Ok(move || {
            actor
                .send_reserved(reserved)
                .recv_timeout(ACKNOWLEDGEMENT_WAIT)
                .map_err(|_| Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()))?
        })
    }
    pub(in crate::chat::runtime) fn note(&self, note: chat::Item) -> Result<(), Rejection> {
        self.enqueue_payload(InputPayload::Note(Box::new(note)))
            .map_err(Rejection::Refused)?
            .recv_timeout(ACKNOWLEDGEMENT_WAIT)
            .map_err(|_| Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()))?
    }
    /// The actor in the helper checks that the request is still pending.
    pub fn answer_pending(&self, mut answer: chat::PendingAnswer) -> Result<(), Rejection> {
        if !answer.is_consistent() {
            return Err(Rejection::Refused(
                "An answer must answer its own request".into(),
            ));
        }
        self.address_to_helper(&mut answer.expected, Some(&mut answer.answer))?;
        self.enqueue_payload(InputPayload::Pending(Box::new(answer)))
            .map_err(Rejection::Refused)?
            .recv_timeout(ACKNOWLEDGEMENT_WAIT)
            .map_err(|_| Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()))?
    }
    /// Preserve the actor's refusal-only check across the process boundary.
    pub fn decline_answer(&self, command: Command) -> Result<(), String> {
        let payload = self.input(None, command, true, false)?;
        self.enqueue_payload(payload)?
            .recv_timeout(ACKNOWLEDGEMENT_WAIT)
            .map_err(|_| UNACKNOWLEDGED_ANSWER.to_owned())?
            .map_err(String::from)
    }
    /// See [`super::super::super::Handle::answer_by_agent`].
    pub fn answer_by_agent(&self, command: Command) -> Result<(), Rejection> {
        self.input(None, command, false, true)
            .and_then(|payload| self.enqueue_payload(payload))
            .map_err(Rejection::Refused)?
            .recv_timeout(ACKNOWLEDGEMENT_WAIT)
            .map_err(|_| Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()))?
    }
    /// Admit one command input without waiting behind an unconfirmed one.
    #[cfg(test)]
    pub(super) fn enqueue_now(
        &self,
        command: Command,
    ) -> Result<crossbeam_channel::Receiver<Result<(), Rejection>>, String> {
        self.enqueue_payload_within(
            InputPayload::Command {
                run: None,
                command,
                decline_only: false,
                by_agent: false,
            },
            Duration::ZERO,
        )
    }
    /// Status of inputs submitted by this daemon's local proxy.
    pub(in crate::chat::runtime) fn local_input_status(
        &self,
    ) -> crate::chat::runtime::LocalInputStatus {
        let pending = self.0.pending.lock().unwrap_or_else(|p| p.into_inner());
        let uncertain = self
            .0
            .uncertain_input
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(uncertain) = uncertain.as_ref() {
            if uncertain.unsettleable && uncertain.retransmit.is_none() {
                return crate::chat::runtime::LocalInputStatus::Unsettleable;
            }
            return crate::chat::runtime::LocalInputStatus::InFlight;
        }
        if !pending.is_empty() || self.0.recovering_inputs.load(Ordering::Acquire) {
            return crate::chat::runtime::LocalInputStatus::InFlight;
        }
        crate::chat::runtime::LocalInputStatus::Clear
    }
    #[cfg(any(test, feature = "test-support"))]
    pub(in crate::chat::runtime) fn fixture_stop_settling_uncertain_input(&self) {
        let identity = self
            .0
            .uncertain_input
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|uncertain| uncertain.identity.clone())
            .expect("expected an uncertain input to mark unsettleable");
        self.stop_settling(&identity, "fixture: uncertain input cannot be settled");
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn pending_inputs(&self) -> Vec<InputIdentity> {
        self.0
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|pending| pending.identity.clone())
            .collect()
    }
    pub(super) fn enqueue_payload(
        &self,
        payload: InputPayload,
    ) -> Result<crossbeam_channel::Receiver<Result<(), Rejection>>, String> {
        self.enqueue_payload_within(payload, ACKNOWLEDGEMENT_WAIT)
    }
    /// Admit one input, waiting up to `settle` for an earlier unconfirmed
    /// input to be settled first.
    pub(super) fn enqueue_payload_within(
        &self,
        payload: InputPayload,
        settle: Duration,
    ) -> Result<crossbeam_channel::Receiver<Result<(), Rejection>>, String> {
        let reserved = self.reserve_input(payload, settle)?;
        Ok(self.send_reserved(reserved))
    }
    /// Gives one input its place in the helper's order, refusing it if it
    /// cannot have one: from here its outcome is the helper's to give, and
    /// later inputs wait for it.
    pub(super) fn reserve_input(
        &self,
        payload: InputPayload,
        settle: Duration,
    ) -> Result<ReservedInput, String> {
        if self.0.close_only {
            return Err(close_only_refusal());
        }
        if self.0.stop.load(Ordering::Acquire) {
            return Err(UNAVAILABLE_INPUT.into());
        }
        if settle.is_zero() && self.0.recovering_inputs.load(Ordering::Acquire) {
            return Err(RECONNECTING_INPUT.into());
        }
        #[cfg(debug_assertions)]
        {
            if let Some(delay) = super::super::fixture_refusal::take_delay() {
                std::thread::sleep(delay);
            }
            if let Some(outcome) = super::super::fixture_refusal::take() {
                return Err(outcome.into());
            }
        }
        let payload = serde_json::to_value(payload).map_err(|error| error.to_string())?;
        let bytes = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
        let settle_deadline = Instant::now() + settle;
        let mut woke_retiring = false;
        let identity;
        let response;
        loop {
            self.await_input_recovery(settle_deadline)?;
            self.await_settled_input(settle_deadline)?;
            if self.0.stop.load(Ordering::Acquire) {
                return Err(UNAVAILABLE_INPUT.into());
            }
            if self.0.recovering_inputs.load(Ordering::Acquire) {
                continue;
            }
            let mut pending = self.0.pending.lock().unwrap_or_else(|p| p.into_inner());
            if pending.len() >= 65 {
                return Err(CROWDED_INPUT.into());
            }
            let mut uncertain = self
                .0
                .uncertain_input
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if uncertain.is_some() {
                // Another caller was admitted first; wait for that input too.
                continue;
            }
            let retiring_len = self
                .0
                .retiring_inputs
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .len();
            if pending.len().saturating_add(retiring_len) >= journal::MAX_INPUTS {
                if retiring_len == 0 {
                    return Err(RETIRING_INPUT.into());
                }
                // Release `pending` before waiting so receipts can still be
                // applied, while keeping `uncertain_input` held until the
                // condvar wait begins so a concurrent flush notification
                // cannot be missed.
                drop(pending);
                if self.0.stop.load(Ordering::Acquire) {
                    return Err(UNAVAILABLE_INPUT.into());
                }
                let now = Instant::now();
                if now >= settle_deadline || self.stopping_input_wait() {
                    return Err(RETIRING_INPUT.into());
                }
                if !woke_retiring {
                    woke_retiring = true;
                    self.0.wake.notify();
                }
                let (uncertain, _) = self
                    .0
                    .input_settled
                    .wait_timeout(uncertain, (settle_deadline - now).min(RETRANSMIT_DELAY))
                    .unwrap_or_else(|p| p.into_inner());
                drop(uncertain);
                continue;
            }
            let retained: usize = pending
                .iter()
                .map(|pending| pending.bytes)
                .try_fold(0usize, usize::checked_add)
                .unwrap_or(usize::MAX);
            if retained.saturating_add(bytes.len()) > 64 * 1024 * 1024 {
                return Err(CROWDED_INPUT.into());
            }
            let mut sequence = self
                .0
                .input_sequence
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            identity = InputIdentity {
                sequence: *sequence,
                id: uuid::Uuid::new_v4(),
                hash: payload_digest(&bytes),
            };
            let wire = serde_json::to_vec(&Invocation {
                proof: self.0.proof.clone(),
                epoch: Some(self.0.epoch),
                method: "input".into(),
                args: json!([identity, payload]),
            })
            .map_err(|error| error.to_string())?;
            if wire.len() > MAX_FRAME {
                return Err(OVERSIZED_INPUT.into());
            }
            *sequence = sequence
                .checked_add(1)
                .ok_or("Remote actor input sequence exhausted")?;
            let (reply, receiver) = crossbeam_channel::bounded(1);
            response = receiver;
            *uncertain = Some(UncertainInput {
                identity: identity.clone(),
                acknowledgement_deadline: Instant::now() + ACKNOWLEDGEMENT_WAIT,
                retransmit: None,
                refusal: None,
                settle_failures: 0,
                settling_since: None,
                unsettleable: false,
            });
            pending.push(Pending {
                identity: identity.clone(),
                payload: payload.clone(),
                bytes: bytes.len(),
                reply: Some(reply),
            });
            break;
        }
        self.0.wake.notify();
        Ok(ReservedInput {
            identity,
            payload,
            response,
        })
    }
    /// Sends a reserved input to the helper, which can take up to
    /// [`TIMEOUT`]; the receiver gives its outcome.
    pub(super) fn send_reserved(
        &self,
        reserved: ReservedInput,
    ) -> crossbeam_channel::Receiver<Result<(), Rejection>> {
        let ReservedInput {
            identity,
            payload,
            response,
        } = reserved;
        // A send that unwinds leaves the input's delivery unknown, as a
        // failed call does: the pump must still settle it, or it fences every
        // later input.
        let mut unwinding = UnwindingSend {
            actor: self,
            identity: Some(identity.clone()),
        };
        #[cfg(test)]
        if PANIC_SEND.take() {
            panic!("fixture: the send of a retained input panics");
        }
        // Preserve the exact identity and envelope before crossing the socket.
        // An ambiguous write keeps the receipt pending and fences new input
        // until the metadata pump observes, retransmits or settles it.
        let refusal = match self.answer::<InputReceipt>("input", json!([identity, payload])) {
            Ok(Ok(receipt)) => {
                // Should applying the receipt unwind before it settles the
                // input, the helper answers its resend with the same receipt.
                self.apply_receipts(&[receipt]);
                unwinding.identity = None;
                return response;
            }
            Ok(Err(refusal)) => {
                tracing::warn!(
                    sequence = identity.sequence,
                    %refusal,
                    "the retained actor refused an input without a receipt"
                );
                Some(refusal)
            }
            Err(error) => {
                tracing::warn!(
                    sequence = identity.sequence,
                    %error,
                    "a retained input call failed; its delivery is unknown"
                );
                None
            }
        };
        unwinding.identity = None;
        self.await_retransmission(&identity, refusal);
        response
    }
    /// Has the pump settle a sent input whose delivery is unknown: ask the
    /// helper again, or take `refusal` for its answer.
    pub(super) fn await_retransmission(&self, identity: &InputIdentity, refusal: Option<String>) {
        if let Some(uncertain) = self
            .0
            .uncertain_input
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
            .filter(|uncertain| uncertain.identity == *identity)
        {
            // The caller's wait for the outcome starts now.
            uncertain.acknowledgement_deadline = Instant::now() + ACKNOWLEDGEMENT_WAIT;
            uncertain.retransmit = Some(Retransmit {
                next: Instant::now(),
                delay: RETRANSMIT_DELAY,
            });
            uncertain.refusal = refusal;
        }
        self.0.wake.notify();
    }
    /// Whether this daemon is handing over or stopping, so a caller waiting
    /// to admit an input should receive a clean refusal right away rather than
    /// holding up shutdown or missing the handover window.
    fn stopping_input_wait(&self) -> bool {
        self.0.parting.load(Ordering::Acquire) || crate::daemon::termination_requested()
    }

    /// Wakes callers waiting to admit an input once recovery, retirement, or
    /// shutdown changes. Takes `uncertain_input` so the update cannot race
    /// between a waiter's check and its condvar wait.
    pub(super) fn notify_input_settled(&self) {
        let _guard = self
            .0
            .uncertain_input
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.0.input_settled.notify_all();
    }

    /// Ends waits to admit new inputs on this attachment, as when another
    /// daemon takes this one's place. Callers already waiting hear that their
    /// request was not sent before the connection closes.
    pub(in crate::chat::runtime) fn stop_waiting_for_input(&self) {
        self.0.parting.store(true, Ordering::Release);
        self.notify_input_settled();
    }

    /// Waits for an adopted helper's unretired terminal receipts to drain
    /// before admitting new inputs, rather than refusing callers that arrive
    /// during the brief recovery window right after adoption.
    fn await_input_recovery(&self, deadline: Instant) -> Result<(), String> {
        if !self.0.recovering_inputs.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut uncertain = self
            .0
            .uncertain_input
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut woke = false;
        while self.0.recovering_inputs.load(Ordering::Acquire) {
            if self.0.stop.load(Ordering::Acquire) {
                return Err(UNAVAILABLE_INPUT.into());
            }
            let now = Instant::now();
            if now >= deadline || self.stopping_input_wait() {
                return Err(RECONNECTING_INPUT.into());
            }
            if !woke {
                woke = true;
                self.0.wake.notify();
            }
            // Stopping does not always signal this condition; recheck it regularly.
            uncertain = self
                .0
                .input_settled
                .wait_timeout(uncertain, (deadline - now).min(RETRANSMIT_DELAY))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        Ok(())
    }

    /// Inputs reach the helper one at a time, so a caller who arrives while
    /// an earlier input is unconfirmed waits for it to be settled rather
    /// than being refused for the other input's delay.
    pub(super) fn await_settled_input(&self, deadline: Instant) -> Result<(), String> {
        let mut uncertain = self
            .0
            .uncertain_input
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut waited = false;
        while let Some(outstanding) = &*uncertain {
            if self.0.stop.load(Ordering::Acquire) {
                return Err(UNAVAILABLE_INPUT.into());
            }
            if outstanding.unsettleable {
                // One still being asked about may yet settle; one the proxy
                // stopped asking about never will.
                return Err(if outstanding.retransmit.is_some() {
                    UNSETTLEABLE_INPUT
                } else {
                    UNRESOLVABLE_INPUT
                }
                .into());
            }
            let now = Instant::now();
            if now >= deadline || self.stopping_input_wait() {
                // A caller that does not wait retries on its own schedule.
                if waited {
                    tracing::warn!(
                        sequence = outstanding.identity.sequence,
                        "a retained input is still unconfirmed; the next input was refused"
                    );
                }
                return Err(UNSETTLED_INPUT.into());
            }
            waited = true;
            // Stopping does not signal this condition; recheck it regularly.
            uncertain = self
                .0
                .input_settled
                .wait_timeout(uncertain, (deadline - now).min(RETRANSMIT_DELAY))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        Ok(())
    }
    /// A failed `input` call may never have reached the helper, and a refused
    /// one has no receipt, so no receipt would resolve either fence. While its
    /// caller waits, the exact envelope is retransmitted, backing off while the
    /// helper stays unreachable or refuses it. The helper admits each identity
    /// once and otherwise returns its existing receipt, so this never executes
    /// an input twice.
    ///
    /// Shortly before the caller stops waiting, the helper is asked to settle
    /// the input instead: it returns the receipt of an input it admitted, and
    /// otherwise records the input as refused, so it never starts after its
    /// caller was told its outcome is unknown. Either answer lifts the fence,
    /// and a caller still waiting hears it.
    pub(super) fn resolve_uncertain_input(&self) {
        let (identity, settle_at, settle, last_refusal) = {
            let mut uncertain = self
                .0
                .uncertain_input
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let Some(uncertain) = uncertain.as_mut() else {
                return;
            };
            let now = Instant::now();
            let settle_at = uncertain.settle_at();
            match &uncertain.retransmit {
                Some(retransmit) if retransmit.next <= now => {}
                _ => return,
            }
            let settle = now >= settle_at;
            if settle {
                uncertain.settling_since.get_or_insert(now);
            }
            (
                uncertain.identity.clone(),
                settle_at,
                settle,
                uncertain.refusal.clone(),
            )
        };
        let answer = if settle {
            self.answer("abandon_input", json!([identity, UNCONFIRMED_INPUT]))
        } else {
            self.answer_input(&identity)
        };
        let refused = matches!(answer, Ok(Err(_)));
        let refusal = match answer {
            Ok(Ok(receipt)) => {
                if settle && matches!(&receipt.state, InputState::Acknowledged(Err(_))) {
                    tracing::warn!(
                        sequence = identity.sequence,
                        refusal = last_refusal.as_deref().unwrap_or("no answer"),
                        "an unconfirmed retained input was settled as not sent"
                    );
                }
                self.apply_receipts(&[receipt]);
                return;
            }
            Ok(Err(refusal)) if settle && refusal == UNKNOWN_METHOD => {
                // An older helper cannot settle it.
                self.stop_settling(&identity, "the retained actor cannot settle inputs");
                return;
            }
            Ok(Err(refusal)) if settle && super::super::journal::is_final_refusal(&refusal) => {
                // The helper's journal will never settle this input, as one
                // it retired, sealed or sequenced differently: asking again
                // changes nothing.
                tracing::warn!(
                    sequence = identity.sequence,
                    %refusal,
                    "the retained actor refuses to settle an unconfirmed input"
                );
                self.stop_settling(&identity, "the retained actor refuses to settle it");
                return;
            }
            Ok(Err(_)) | Err(_) if settle => {
                // The helper refused to settle it for now, such as on a busy
                // journal, or did not answer; it is asked again after the
                // backoff, for as long as it takes: until it settles the
                // input, nothing later can reach it in order. New input stops
                // waiting on it once the helper has refused `SETTLE_ATTEMPTS`
                // times, or not answered for `SETTLE_LIMIT`, and the helper is
                // then asked only every `OVERDUE_RETRY`.
                let fenced = self
                    .0
                    .uncertain_input
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_mut()
                    .filter(|uncertain| uncertain.identity == identity)
                    .is_some_and(|uncertain| {
                        if refused {
                            uncertain.settle_failures += 1;
                        }
                        let fenced = !uncertain.unsettleable
                            && (uncertain.settle_failures >= SETTLE_ATTEMPTS
                                || uncertain
                                    .settling_since
                                    .is_some_and(|since| since.elapsed() >= SETTLE_LIMIT));
                        uncertain.unsettleable |= fenced;
                        fenced
                    });
                if fenced {
                    tracing::warn!(
                        sequence = identity.sequence,
                        refusal = last_refusal.as_deref().unwrap_or("no answer"),
                        "the retained actor has not settled an unconfirmed input in time; new input is refused until it does"
                    );
                    self.0.input_settled.notify_all();
                }
                None
            }
            Ok(Err(refusal)) => Some(refusal),
            Err(_) => None,
        };
        if let Some(UncertainInput {
            identity: current,
            retransmit: Some(retransmit),
            refusal: recorded,
            unsettleable,
            ..
        }) = &mut *self
            .0
            .uncertain_input
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            && *current == identity
        {
            let now = Instant::now();
            retransmit.next = now + retransmit.delay;
            if now < settle_at {
                // Settle on time even while backing off.
                retransmit.next = retransmit.next.min(settle_at);
            }
            let longest = if *unsettleable {
                OVERDUE_RETRY
            } else {
                TIMEOUT
            };
            retransmit.delay = retransmit.delay.saturating_mul(2).min(longest);
            if refusal.is_some() {
                *recorded = refusal;
            }
        }
    }
    /// Stop asking the helper to settle `identity`, which then fences new
    /// input until the helper reports a receipt for it on its own.
    pub(super) fn stop_settling(&self, identity: &InputIdentity, why: &'static str) {
        tracing::warn!(
            sequence = identity.sequence,
            why,
            "an unconfirmed retained input cannot be settled; new input is refused"
        );
        if let Some(uncertain) = self
            .0
            .uncertain_input
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
            .filter(|uncertain| &uncertain.identity == identity)
        {
            uncertain.unsettleable = true;
            uncertain.retransmit = None;
        }
        self.0.input_settled.notify_all();
    }
    /// Send the exact original envelope of a pending input again.
    pub(super) fn answer_input(
        &self,
        identity: &InputIdentity,
    ) -> Result<Result<InputReceipt, String>, String> {
        let payload = self
            .0
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .find(|pending| &pending.identity == identity)
            .map(|pending| pending.payload.clone())
            .ok_or("The original input envelope is unavailable; never reconstruct it")?;
        self.answer("input", json!([identity, payload]))
    }
    pub(super) fn apply_receipts(&self, receipts: &[InputReceipt]) {
        let retire_unknown = self.state().terminal_input_count.is_some();
        let mut pending = self.0.pending.lock().unwrap_or_else(|p| p.into_inner());
        let mut uncertain = self
            .0
            .uncertain_input
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut completed = Vec::new();
        pending.retain_mut(|pending| {
            let Some(receipt) = receipts
                .iter()
                .find(|receipt| receipt.identity == pending.identity)
            else {
                return true;
            };
            if uncertain
                .as_ref()
                .is_some_and(|uncertain| uncertain.identity == receipt.identity)
            {
                *uncertain = None;
            }
            let (result, retire) = match &receipt.state {
                InputState::Accepted => return true,
                InputState::Acknowledged(result) => {
                    (result.clone().map_err(Rejection::Refused), true)
                }
                InputState::Unknown(error) => (
                    Err(Rejection::Unacknowledged(error.clone())),
                    retire_unknown,
                ),
            };
            if let Some(reply) = pending.reply.take() {
                let _ = reply.send(result);
            }
            if retire {
                completed.push(pending.identity.clone());
            }
            false
        });
        if uncertain.is_none() {
            self.0.input_settled.notify_all();
        }
        drop(uncertain);
        if completed.is_empty() {
            return;
        }
        let mut retiring = self
            .0
            .retiring_inputs
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for identity in completed {
            if !retiring.contains(&identity) {
                retiring.push(identity);
            }
        }
        self.0.wake.notify();
    }

    /// Returns `true` when a non-empty final page (`< INPUT_RETIRE_BATCH`)
    /// was fetched, so clearing `recovering_inputs` is safe once
    /// [`Self::flush_input_retirements`] empties `retiring_inputs`.
    pub(super) fn reconcile_terminal_inputs(&self) -> Result<bool, String> {
        let state = self.state();
        if !state.has_retirable_inputs() && !self.0.recovering_inputs.load(Ordering::Acquire) {
            return Ok(false);
        }
        let retire_unknown = state.terminal_input_count.is_some();
        let method = if retire_unknown {
            "terminal_inputs"
        } else {
            "acknowledged_inputs"
        };
        let receipts: Vec<InputReceipt> = self.call(method, Value::Null)?;
        if receipts.len() > journal::INPUT_RETIRE_BATCH
            || receipts.iter().any(|receipt| match &receipt.state {
                InputState::Accepted => true,
                InputState::Acknowledged(_) => false,
                InputState::Unknown(_) => !retire_unknown,
            })
        {
            return Err("Helper returned an invalid terminal receipt page".into());
        }
        // Deliver any still-live local waiter before retirement. Older daemon
        // waiters no longer exist; observing their durable terminal outcome
        // settles metadata without reconstructing or replaying their input.
        self.apply_receipts(&receipts);
        let mut retiring = self
            .0
            .retiring_inputs
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for receipt in &receipts {
            if !retiring.contains(&receipt.identity) {
                retiring.push(receipt.identity.clone());
            }
        }
        drop(retiring);
        if receipts.is_empty() {
            if self.0.recovering_inputs.swap(false, Ordering::AcqRel) {
                self.notify_input_settled();
            }
            return Ok(false);
        }
        Ok(receipts.len() < journal::INPUT_RETIRE_BATCH)
    }

    /// Retires up to one batch of completed input receipts on the helper and
    /// returns `true` when `retiring_inputs` is empty afterward.
    pub(super) fn flush_input_retirements(&self) -> Result<bool, String> {
        let identities: Vec<_> = self
            .0
            .retiring_inputs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .take(journal::INPUT_RETIRE_BATCH)
            .cloned()
            .collect();
        if identities.is_empty() {
            return Ok(true);
        }
        // No pending/receipt guard is held over the socket. On a lost reply,
        // keep this bounded metadata and repeat only this idempotent ACK.
        self.call::<()>("retire_acknowledged_inputs", json!([identities]))?;
        let (shrunk, empty) = {
            let mut retiring = self
                .0
                .retiring_inputs
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let before = retiring.len();
            retiring.retain(|identity| !identities.contains(identity));
            (retiring.len() < before, retiring.is_empty())
        };
        if shrunk {
            self.notify_input_settled();
        }
        Ok(empty)
    }

    pub fn submit(
        &self,
        run: Option<crate::model::RunId>,
        command: Command,
    ) -> Result<(), Rejection> {
        if let Some(paged) = self.page_ended(&command) {
            return paged.map_err(Rejection::Refused);
        }
        let receiver = self.enqueue(run, command).map_err(Rejection::Refused)?;
        receiver
            .recv_timeout(ACKNOWLEDGEMENT_WAIT)
            .map_err(|_| Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()))?
    }
    /// As [`Self::submit`], tagging the input with `name` via [`Self::once`]
    /// so a `takes_once` helper refuses duplicate deliveries under the same
    /// name as [`ALREADY_TAKEN`].
    pub(in crate::chat::runtime) fn submit_once(
        &self,
        name: String,
        run: Option<crate::model::RunId>,
        command: Command,
    ) -> Result<(), Rejection> {
        if let Some(paged) = self.page_ended(&command) {
            return paged.map_err(Rejection::Refused);
        }
        let payload = self
            .input(run, command, false, false)
            .map_err(Rejection::Refused)?;
        let names = if name.is_empty() {
            Vec::new()
        } else {
            vec![name]
        };
        let payload = self.once(names, payload);
        let receiver = self.enqueue_payload(payload).map_err(Rejection::Refused)?;
        receiver
            .recv_timeout(ACKNOWLEDGEMENT_WAIT)
            .map_err(|_| Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()))?
    }
    /// Moves a closed conversation's window as its reader asks, among what its
    /// helper left here and what its provider saved. `None` for any other
    /// command, and while there is a helper to ask.
    fn page_ended(&self, command: &Command) -> Option<Result<(), String>> {
        if self.0.close_only
            || !matches!(
                command,
                Command::Refresh | Command::LoadLater | Command::LoadEarlier | Command::Seek { .. }
            )
        {
            return None;
        }
        // Older helpers leave it out of what they publish as they close.
        let parked = self.state().provider_parked;
        if matches!(command, Command::Refresh) && self.0.saved.outgrown() && self.reads_saved() {
            return Some(self.page_saved(command));
        }
        let refusal = {
            let _publication = self.0.publication.lock().unwrap_or_else(|p| p.into_inner());
            let mut shown = self
                .0
                .final_snapshot
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let newest = self
                .0
                .final_newest
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let left = self.0.final_left.lock().unwrap_or_else(|p| p.into_inner());
            let window = shown.as_ref()?;
            let goes_on = match command {
                Command::LoadEarlier => window.has_earlier,
                Command::LoadLater => window.has_later,
                _ => true,
            };
            match final_snapshot::page(
                command,
                window,
                left.as_deref(),
                newest.as_deref(),
                parked && window.read_only_reason.is_none(),
            ) {
                Ok(mut page) => {
                    self.0.saved.moved_on();
                    page.generation += 1;
                    page.history_loading = false;
                    *shown = Some(Arc::new(page));
                    None
                }
                Err(refusal) => Some((refusal, goes_on)),
            }
        };
        match refusal {
            None => {
                (self.0.notify)(Update::Presentation);
                Some(Ok(()))
            }
            Some((_, true)) if self.reads_saved() => Some(self.page_saved(command)),
            Some((refusal, _)) => Some(Err(refusal)),
        }
    }
    pub fn deliver<F: FnOnce(bool) + Send + 'static>(
        &self,
        deliveries: &Arc<super::super::super::Deliveries>,
        chat: crate::model::TerminalId,
        command: Command,
        key: chat::DeliveryKey,
        aside: bool,
        begin_work: impl FnOnce() -> Result<F, Rejection>,
    ) -> super::super::super::Delivery {
        deliveries.begin(
            chat,
            key,
            ACKNOWLEDGEMENT_WAIT,
            || Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()),
            aside,
            || {
                let (reply, settled) = match begin_work() {
                    Ok(settled) => (
                        self.enqueue(None, command).map_err(Rejection::Refused),
                        Some(settled),
                    ),
                    Err(refusal) => (Err(refusal), None),
                };
                (reply, move |accepted| {
                    if let Some(settled) = settled {
                        settled(accepted);
                    }
                })
            },
        )
    }
    /// The courier tries again later on its own, so it does not wait behind
    /// an unconfirmed input; one waiting courier would hold every delivery.
    pub fn try_courier_prompt(
        &self,
        text: String,
        entry: super::super::super::CourierEntry,
    ) -> Result<(), Rejection> {
        self.try_idle_input(InputPayload::IdlePrompt {
            text,
            steer: entry == super::super::super::CourierEntry::Steer,
        })
    }
    /// See [`super::super::super::Handle::already_taken`].
    pub(in crate::chat::runtime) fn already_taken(
        &self,
        names: &[String],
    ) -> Result<Vec<String>, String> {
        self.call("taken", json!([names]))
    }
    /// See [`super::super::super::Handle::taken_and_pending`]. Falls back to
    /// `already_taken` for older helpers that predate `"taken_or_pending"`.
    pub(in crate::chat::runtime) fn taken_and_pending(
        &self,
        names: &[String],
    ) -> Result<(Vec<String>, Vec<String>), String> {
        match self.call("taken_or_pending", json!([names])) {
            Ok(answer) => Ok(answer),
            Err(error) if error == UNKNOWN_METHOD => Ok((self.already_taken(names)?, Vec::new())),
            Err(error) => Err(error),
        }
    }
    /// `input` under `names`, for a helper that takes nothing twice under
    /// one name.
    pub(super) fn once(&self, names: Vec<String>, input: InputPayload) -> InputPayload {
        if names.is_empty() || !self.state().takes_once {
            return input;
        }
        InputPayload::Once {
            names,
            input: Box::new(input),
        }
    }
    /// Has the helper admit the courier's prompt, waiting for that at most
    /// `wait`: the call to the helper can take up to [`TIMEOUT`], and the
    /// courier must not hold its caller that long. A prompt still being
    /// admitted then is answered as one admitted is, later.
    pub(in crate::chat::runtime) fn begin_courier_prompt(
        &self,
        text: String,
        entry: super::super::super::CourierEntry,
        evidence: Option<crate::agent_execution::mailbox::FrameEvidence>,
        names: Vec<String>,
        wait: Duration,
    ) -> Result<super::super::super::CourierAnswer, Rejection> {
        let steer = entry == super::super::super::CourierEntry::Steer;
        let payload = match evidence {
            Some(evidence) => InputPayload::Mailbox {
                run: None,
                text,
                evidence,
                steer,
            },
            None => InputPayload::IdlePrompt { text, steer },
        };
        let payload = self.once(names, payload);
        // Its place in the helper's order is taken here, so no later input
        // overtakes it, and what refuses it at once is answered at once.
        let reserved = self
            .reserve_input(payload, Duration::ZERO)
            .map_err(Rejection::Refused)?;
        let response = reserved.response.clone();
        // Only the call to the helper waits on another thread.
        let (hand, handed) = crossbeam_channel::bounded(1);
        let _ = hand.send(reserved);
        let (sent, sending) = crossbeam_channel::bounded(1);
        let actor = self.clone();
        let take = handed.clone();
        let spawned = thread::Builder::new()
            .name("cagents-courier-admission".into())
            .spawn(move || {
                if let Ok(reserved) = take.recv() {
                    actor.send_reserved(reserved);
                    let _ = sent.send(());
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "cannot hand a courier prompt to the helper aside; sending it in turn");
            if let Ok(reserved) = handed.try_recv() {
                self.send_reserved(reserved);
            }
            return Ok(super::super::super::CourierAnswer::pending(response, true));
        }
        // The helper admitted it within the wait, for its actor to give the
        // provider; past the wait, its outcome follows all the same.
        let admitted = sending.recv_timeout(wait).is_ok();
        Ok(super::super::super::CourierAnswer::pending(
            response, admitted,
        ))
    }
    pub(crate) fn send_limit_held_queue_now(&self) -> Result<(), Rejection> {
        self.try_idle_input(InputPayload::SendLimitHeldQueueNow)
    }
    pub(crate) fn try_idle_compact(&self, request: Option<uuid::Uuid>) -> Result<(), Rejection> {
        if let Some(request) = request {
            match self.try_idle_input(InputPayload::TrackedCompact(request)) {
                Err(Rejection::Refused(reason)) if reason == UNSUPPORTED_INPUT => {}
                result => return result,
            }
        }
        // An older helper explicitly refused the new payload before dispatch.
        self.try_idle_input(InputPayload::IdleCompact)
    }
    pub(crate) fn compaction_outcome(
        &self,
        request: uuid::Uuid,
    ) -> Result<Option<crate::agent_execution::CompactionOutcome>, String> {
        match self.answer("compaction_outcome", json!([request])) {
            Ok(Err(reason)) if reason == UNKNOWN_METHOD => Err(
                "This retained provider was started before compaction outcomes were supported"
                    .into(),
            ),
            Ok(result) => result,
            Err(_) if !self.state().completed => Ok(None),
            Err(reason) => Err(reason),
        }
    }

    pub(super) fn try_idle_input(&self, payload: InputPayload) -> Result<(), Rejection> {
        let receiver = self
            .enqueue_payload_within(payload, Duration::ZERO)
            .map_err(Rejection::Refused)?;
        receiver
            .recv_timeout(ACKNOWLEDGEMENT_WAIT)
            .map_err(|_| Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()))?
    }
    pub(in crate::chat::runtime) fn accepts_mailbox_evidence(&self) -> bool {
        has_frame_capability(
            &self.0.identity.record,
            crate::agent_execution::mailbox::EVIDENCE_CAPABILITY,
        )
    }

    /// As [`Self::accepts_mailbox_evidence`], for a helper that also opens
    /// the frame an agent's owner sends it.
    pub(in crate::chat::runtime) fn accepts_owner_frames(&self) -> bool {
        self.accepts_mailbox_evidence()
            && has_frame_capability(
                &self.0.identity.record,
                crate::agent_execution::mailbox::OWNER_FRAMES_CAPABILITY,
            )
    }

    /// As [`Self::accepts_owner_frames`], for a helper that also opens the
    /// short wording of that frame.
    pub(in crate::chat::runtime) fn accepts_task_frames(&self) -> bool {
        self.accepts_owner_frames()
            && has_frame_capability(
                &self.0.identity.record,
                crate::agent_execution::mailbox::TASK_FRAMES_CAPABILITY,
            )
    }

    /// As [`Self::accepts_mailbox_evidence`], for a helper that also opens
    /// the frame of a permission request.
    pub(in crate::chat::runtime) fn accepts_permission_frames(&self) -> bool {
        self.accepts_mailbox_evidence()
            && has_frame_capability(
                &self.0.identity.record,
                crate::agent_execution::mailbox::PERMISSION_FRAMES_CAPABILITY,
            )
    }

    /// As [`Self::accepts_mailbox_evidence`], for a helper that also opens
    /// the frame of what cagents itself sends.
    pub(in crate::chat::runtime) fn accepts_cagents_frames(&self) -> bool {
        self.accepts_mailbox_evidence()
            && has_frame_capability(
                &self.0.identity.record,
                crate::agent_execution::mailbox::CAGENTS_FRAMES_CAPABILITY,
            )
    }

    pub(in crate::chat::runtime) fn deliver_mailbox(
        &self,
        run: crate::model::RunId,
        text: String,
        evidence: crate::agent_execution::mailbox::FrameEvidence,
    ) -> Result<(), Rejection> {
        let receiver = self
            .enqueue_payload_within(
                InputPayload::Mailbox {
                    run: Some(run),
                    text,
                    evidence,
                    steer: false,
                },
                ACKNOWLEDGEMENT_WAIT,
            )
            .map_err(Rejection::Refused)?;
        receiver
            .recv_timeout(ACKNOWLEDGEMENT_WAIT)
            .map_err(|_| Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()))?
    }

    /// As [`Self::deliver_mailbox`], tagging the input with `name` via
    /// [`Self::once`] so a `takes_once` helper refuses duplicate deliveries
    /// under the same name as [`ALREADY_TAKEN`].
    pub(in crate::chat::runtime) fn deliver_mailbox_once(
        &self,
        name: String,
        run: crate::model::RunId,
        text: String,
        evidence: crate::agent_execution::mailbox::FrameEvidence,
    ) -> Result<(), Rejection> {
        let names = if name.is_empty() {
            Vec::new()
        } else {
            vec![name]
        };
        let payload = self.once(
            names,
            InputPayload::Mailbox {
                run: Some(run),
                text,
                evidence,
                steer: false,
            },
        );
        let receiver = self
            .enqueue_payload_within(payload, ACKNOWLEDGEMENT_WAIT)
            .map_err(Rejection::Refused)?;
        receiver
            .recv_timeout(ACKNOWLEDGEMENT_WAIT)
            .map_err(|_| Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()))?
    }

    pub fn interrupt(
        &self,
        run: Option<crate::model::RunId>,
        including_subagents: bool,
        by_owner: bool,
        by: Option<crate::chat::StopCause>,
    ) -> Result<(), Rejection> {
        self.request_stop(InputPayload::Interrupt {
            run,
            including_subagents,
            by_owner,
            by,
        })
    }

    /// Stops the parent turn numbered `generation`, for a helper that
    /// [`stops_one_turn`](super::Resident::stops_one_turn).
    pub fn interrupt_turn(
        &self,
        generation: u64,
        by: Option<crate::chat::StopCause>,
    ) -> Result<(), Rejection> {
        self.request_stop(InputPayload::InterruptTurn { generation, by })
    }

    /// Stops one task left running, for a helper that
    /// [`stops_one_task`](super::Resident::stops_one_task).
    pub fn stop_task(&self, item: String) -> Result<(), Rejection> {
        self.request_stop(InputPayload::StopTask(item))
    }

    /// Starts a conversation from before the reader's message `item`, for a
    /// helper that [`branches_before`](super::Resident::branches_before).
    pub fn branch_before(&self, item: String, name: String) -> Result<(), Rejection> {
        self.enqueue_payload(InputPayload::BranchBefore { item, name })
            .map_err(Rejection::Refused)?
            .recv_timeout(super::super::super::BRANCH_ACKNOWLEDGEMENT)
            .map_err(|_| Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()))?
    }

    fn request_stop(&self, payload: InputPayload) -> Result<(), Rejection> {
        let receiver = self.enqueue_payload(payload).map_err(Rejection::Refused)?;
        receiver
            .recv_timeout(ACKNOWLEDGEMENT_WAIT)
            .map_err(|_| Rejection::Unacknowledged(UNACKNOWLEDGED_STOP.into()))?
    }

    /// See [`super::super::super::Handle::show_settled_schedule`]: the exited
    /// helper shows it, or this attachment once the helper has closed.
    pub fn show_settled_schedule(&self, schedule: chat::Schedule) -> bool {
        let state = self.state();
        if !state.completed || !state.stops_schedule {
            return false;
        }
        let generation = {
            let _publication = self.0.publication.lock().unwrap_or_else(|p| p.into_inner());
            let mut closed = self
                .0
                .final_snapshot
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match closed.as_mut() {
                // A helper that has closed published its last snapshot,
                // which this attachment now keeps.
                Some(snapshot) => {
                    if snapshot.schedule == schedule {
                        return true;
                    }
                    let snapshot = Arc::make_mut(snapshot);
                    snapshot.schedule = schedule.clone();
                    snapshot.generation += 1;
                    let generation = snapshot.generation;
                    let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
                    let state = Arc::make_mut(&mut state);
                    state.schedule_pending_until = schedule.pending_until();
                    state.schedule = schedule.outline();
                    Some((generation, state.schedule.clone()))
                }
                None => None,
            }
        };
        match generation {
            Some((generation, outline)) => {
                (self.0.notify)(Update::Observed { generation });
                (self.0.notify)(Update::Schedule {
                    generation,
                    schedule: outline,
                });
                true
            }
            // Its helper publishes what it shows, as it does the rest. One
            // from before this asks the daemon to try again later.
            None => self
                .call::<bool>("show_schedule", json!([schedule]))
                .unwrap_or(false),
        }
    }

    pub fn snapshot(&self, after: Option<u64>) -> Option<Snapshot> {
        let final_snapshot = self
            .0
            .final_snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let mut snapshot = match final_snapshot {
            Some(snapshot) => {
                (after != Some(snapshot.generation)).then(|| snapshot.as_ref().clone())
            }
            None => {
                let snapshot: Option<Reading<Snapshot>> =
                    self.call("snapshot", json!([after])).ok().flatten();
                let mut snapshot = snapshot.map(|Reading(snapshot)| snapshot);
                if let Some(snapshot) = &mut snapshot {
                    self.state()
                        .bind_snapshot(self.0.identity.instance, snapshot);
                }
                snapshot
            }
        };
        if let Some(snapshot) = snapshot.as_mut() {
            self.received(snapshot);
        }
        snapshot
    }
    /// The items changed since the last read this attachment received, whole,
    /// and whether the conversation is working. The helper is told how many
    /// that were, so nothing is missed by a new attachment, nor where the
    /// answer to a read was lost.
    pub(in crate::chat::runtime) fn unread(
        &self,
        again: &[String],
    ) -> Result<(Unread, bool), String> {
        let mut reads = self
            .0
            .record_reads
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let last = self
            .0
            .final_snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(last) = last {
            return Ok((reads.after_the_end(&last, again), false));
        }
        let (Reading(unread), busy): (Reading<Unread>, bool) =
            self.call("unread", json!([reads.received, again]))?;
        reads.received += 1;
        Ok((unread, busy))
    }
    /// Notes a snapshot the helper gave, and shows the prompts in it that
    /// cagents or another agent sent as what they are.
    pub(super) fn received(&self, snapshot: &mut Snapshot) {
        self.0
            .presented_generation
            .fetch_max(snapshot.generation, Ordering::AcqRel);
        if snapshot.exited && !snapshot.provider_parked {
            let state = self.state();
            snapshot.provider_parked = state.completed && state.provider_parked;
        }
        if !snapshot.requests.is_empty() && snapshot.request_asked_at.is_empty() {
            let state = self.state();
            if !state.request_asked_at.is_empty() {
                for request in &snapshot.requests {
                    if let Some(&at) = state.request_asked_at.get(&request.id) {
                        snapshot.request_asked_at.insert(request.id.clone(), at);
                    }
                }
            }
        }
        if let Some(frames) = self.0.frames.get() {
            frames.recognize_snapshot(snapshot);
        }
        if self.shows_internal_prompts_as_users() {
            crate::agent_execution::mailbox::recognize_internal_prompts(snapshot);
        }
        if self.predates_full_access() {
            name_sandboxed_modes(snapshot);
        }
    }
    /// The newest generation this daemon has seen, in the published state or
    /// in a snapshot. Text streamed to a chat nobody watches moves the
    /// conversation on without publishing its state.
    pub(in crate::chat::runtime) fn seen_generation(&self) -> u64 {
        self.state()
            .generation
            .max(self.0.presented_generation.load(Ordering::Acquire))
    }
    pub(in crate::chat::runtime) fn open_mailbox_frames(
        &self,
        recognizer: Arc<crate::agent_execution::mailbox::Recognizer>,
    ) {
        self.0.saved.recognize_with(recognizer.clone());
        // Some already-running helpers advertised seal recognition after
        // receiving a legacy startup without access to recorded receipts.
        if !self.accepts_mailbox_evidence() {
            let _ = self.0.frames.set(recognizer);
        }
    }

    pub fn commit_installation(&self) -> Result<(), String> {
        let continuity = retained_continuity(self.0.source.launch.provider);
        let starting = {
            let mut startup = self.0.startup.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(startup) = startup.as_mut() {
                if startup.owner.cancelled.load(Ordering::Acquire) && !self.state().installed {
                    return Err("Retained actor startup was cancelled before installation".into());
                }
                if startup.committing {
                    return Err("Retained actor installation is still in progress".into());
                }
                startup.committing = startup.control.is_some();
                startup.committing
            } else {
                false
            }
        };
        let result = match self.answer::<()>("commit", Value::Null) {
            Ok(answer) => answer,
            Err(_)
                if starting
                    && self.read_state(0).ok().flatten().is_some_and(|state| {
                        state.installed
                            && state.close.actor_id == self.0.identity.instance
                            && state.native_continuity == continuity
                    }) =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        };
        if starting
            && let Some(startup) = self
                .0
                .startup
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_mut()
        {
            startup.committing = false;
            if result.is_ok() || startup.owner.cancelled.load(Ordering::Acquire) {
                // The helper checks EOF and installation together before
                // handling queued requests. EOF aborts a still-private actor
                // and leaves a committed actor for exact semantic retirement.
                startup.release_control();
            }
        }
        result?;
        // Use the same publication fence as the observer. No local revision
        // is invented: the next authentic helper publication owns its clocks.
        {
            let _publication = self.0.publication.lock().unwrap_or_else(|p| p.into_inner());
            self.0.installed.store(true, Ordering::Release);
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            let state = Arc::make_mut(&mut state);
            state.installed = true;
            state.native_continuity = continuity;
        }
        Ok(())
    }
    pub fn preserve(&self) -> Result<(), String> {
        self.call::<()>("preserve", Value::Null)?;
        self.0.preserved.store(true, Ordering::Release);
        self.0.stop.store(true, Ordering::Release);
        self.0.wake.notify();
        self.notify_input_settled();
        self.abandon_replies();
        Ok(())
    }
    /// This attachment hears no more outcomes, so whoever still waits on an
    /// input's is told it is unknown: the input may have run.
    pub(super) fn abandon_replies(&self) {
        for pending in &mut *self.0.pending.lock().unwrap_or_else(|p| p.into_inner()) {
            if let Some(reply) = pending.reply.take() {
                let _ = reply.send(Err(Rejection::Unacknowledged(STOPPED_INPUT.into())));
            }
        }
    }
    pub(super) fn close_method(
        &self,
        method: &str,
        args: Value,
        require_exact: bool,
        timeout: Duration,
    ) -> Result<(), String> {
        let args = self.close_args(args, require_exact);
        let result = self.call_until(method, args, Instant::now() + timeout);
        self.publish_close_result(result, require_exact)
    }

    pub(super) fn close_args(&self, args: Value, require_exact: bool) -> Value {
        #[cfg(target_os = "linux")]
        let _ = require_exact;
        #[cfg(target_os = "macos")]
        let args = {
            let mut args = args;
            if !require_exact
                && self.0.identity.record.build.as_ref().is_some_and(|build| {
                    build
                        .capabilities
                        .iter()
                        .any(|capability| capability == SCOPED_CLOSE)
                })
                && let Value::Array(args) = &mut args
            {
                args.push(json!(SCOPED_CLOSE));
            }
            args
        };
        args
    }

    pub fn close_if_idle_for_resume(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<(), String> {
        self.close_if_idle_for_resume_with(generation, detached, false)
    }

    fn close_if_idle_for_resume_with(
        &self,
        generation: u64,
        detached: DetachedWork,
        carry_limit_queue: bool,
    ) -> Result<(), String> {
        // Older helpers predate `limit_held_queue` (report false) and reject
        // extra arguments on `close_if_idle` / `close_if_idle_for_resume`, so
        // only attach the carry option when the helper actually reported one.
        let carry = carry_limit_queue && self.state().limit_held_queue;
        if detached == DetachedWork::Stop {
            let args = if carry {
                json!([generation, {"carry_limit_queue": true}])
            } else {
                json!([generation])
            };
            return self.close_method("close_if_idle", args, true, TIMEOUT);
        }
        let mut args = self.close_args(json!([generation, true]), false);
        if carry && let Value::Array(items) = &mut args {
            items.push(json!({"carry_limit_queue": true}));
        }
        match self.call("close_if_idle_for_resume", args) {
            // An older helper can spare work through its existing idle close.
            // It may refuse a switch while it reports live background tasks.
            Err(error) if error == UNKNOWN_METHOD => {
                if self.try_stop_if_idle(generation, detached)? {
                    Ok(())
                } else {
                    Err(IDLE_CLOSE_CHANGED.into())
                }
            }
            result => self.publish_close_result(result, false),
        }
    }

    /// As [`Self::close_if_idle_for_resume`], returning [`IdleCloseOutcome`]
    /// so generation drift ([`IDLE_CLOSE_CHANGED`]) and transient unreadiness
    /// ([`IDLE_CLOSE_UNREADY`]) remain distinguishable across helper versions.
    pub fn try_close_if_idle_for_resume(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<IdleCloseOutcome, String> {
        self.try_close_if_idle_for_resume_with(generation, detached, false)
    }

    pub fn try_close_if_idle_for_resume_carrying_limit_queue(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<IdleCloseOutcome, String> {
        self.try_close_if_idle_for_resume_with(generation, detached, true)
    }

    fn try_close_if_idle_for_resume_with(
        &self,
        generation: u64,
        detached: DetachedWork,
        carry_limit_queue: bool,
    ) -> Result<IdleCloseOutcome, String> {
        match self.close_if_idle_for_resume_with(generation, detached, carry_limit_queue) {
            Ok(()) => Ok(IdleCloseOutcome::Granted),
            Err(error) if error == IDLE_CLOSE_CHANGED => Ok(IdleCloseOutcome::Changed),
            Err(error) if error == IDLE_CLOSE_UNREADY => Ok(IdleCloseOutcome::Unready),
            Err(error) => Err(error),
        }
    }

    pub fn try_close_if_idle(&self, generation: u64) -> Result<IdleCloseOutcome, String> {
        match self.try_close_if_idle_with(json!([generation])) {
            Ok(true) => Ok(IdleCloseOutcome::Granted),
            Ok(false) => Ok(IdleCloseOutcome::Changed),
            Err(error) if error == IDLE_CLOSE_UNREADY => Ok(IdleCloseOutcome::Unready),
            Err(error) => Err(error),
        }
    }
    /// As [`Self::try_close_if_idle`], with `detached` deciding what the
    /// provider leaves running. A helper from before this refuses, closing
    /// nothing.
    pub fn try_stop_if_idle(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<bool, String> {
        self.try_close_if_idle_with(json!([generation, detached == DetachedWork::Spare]))
    }
    /// What the helper says restricts the agents its conversation starts, or
    /// what was found of it when this daemon attached to one that predates the
    /// answer.
    pub(in crate::chat::runtime) fn confinement(&self) -> Confinement {
        // Asked for, as the mode they go with is: the published state may
        // still be of the process that ran in the mode before.
        let published = self.state();
        let (restrictions, sandbox_lifted) = match self.read_state(published.waiting_state_cursor())
        {
            Ok(Some(state)) => (state.delegation_restrictions, state.sandbox_lifted),
            // Not known to be lifted still, where the process may have been
            // replaced since.
            Err(_) => (published.delegation_restrictions.clone(), None),
            Ok(None) => (
                published.delegation_restrictions.clone(),
                published.sandbox_lifted,
            ),
        };
        Confinement {
            restrictions: restrictions.unwrap_or_else(|| self.0.untold_restrictions.clone()),
            sandbox_lifted: sandbox_lifted == Some(true),
        }
    }
    pub(in crate::chat::runtime) fn supports_provider_retirement(&self) -> bool {
        let retires = self.0.identity.record.build.as_ref().is_some_and(|build| {
            build
                .capabilities
                .iter()
                .any(|capability| capability == PROVIDER_RETIREMENT)
        });
        retires
            && (self.0.source.launch.provider != crate::agent::Provider::Antigravity
                || self.state().preserves_tool_rules)
    }

    pub(in crate::chat::runtime) fn try_retire_idle_provider(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<bool, RetirementUnconfirmed> {
        let expires_at =
            crate::process::clock::since_boot().map_err(|error| error.to_string())? + TIMEOUT;
        let deadline = Instant::now() + TIMEOUT;
        let response = self
            .call_until(
                "try_retire_idle_provider",
                json!([generation, detached == DetachedWork::Spare, expires_at]),
                deadline,
            )
            // The exchange can disconnect early after the helper accepted the
            // request.
            .map_err(|error| RetirementUnconfirmed {
                error,
                pending: Some((self.clone(), deadline)),
            })?;
        match response {
            ConditionalClosePublication::Changed => {
                self.refresh_after_refused_close();
                Ok(false)
            }
            ConditionalClosePublication::Closed(publication) => {
                self.publish_close_result(Ok(*publication), detached == DetachedWork::Stop)?;
                Ok(true)
            }
        }
    }
    pub(super) fn try_close_if_idle_with(&self, args: Value) -> Result<bool, String> {
        let require_exact = args.get(1).and_then(Value::as_bool) != Some(true);
        let publication = match self.call("try_close_if_idle", self.close_args(args, require_exact))
        {
            Ok(ConditionalClosePublication::Changed) => {
                self.refresh_after_refused_close();
                return Ok(false);
            }
            Ok(ConditionalClosePublication::Closed(publication)) => Ok(*publication),
            Err(error) => Err(error),
        };
        // A lost reply remains uncertain unless the existing exact durable
        // final publication independently proves this provider's cleanup.
        self.publish_close_result(publication, require_exact)
            .map(|()| true)
    }
    /// Catches the projection up with a conversation that moved on without
    /// it. Text and items advance the generation without publishing metadata,
    /// so an unwatched chat can go idle at a generation the daemon never saw,
    /// and every later close would name the same outdated one. Revision zero
    /// asks for the whole state: the revision the daemon holds is current.
    /// A failure leaves the refusal standing, and the next close asks again.
    fn refresh_after_refused_close(&self) {
        match self.read_state(0) {
            Ok(Some(state)) => {
                self.publish_resident(state);
            }
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(%error, "could not refresh a chat whose idle close was refused")
            }
        }
    }
    pub(super) fn publish_close_result(
        &self,
        result: Result<ClosePublication, String>,
        require_exact: bool,
    ) -> Result<(), String> {
        let ((snapshot, newest), resident) = match result {
            #[cfg(target_os = "macos")]
            Ok(publication) if require_exact && !publication.detached_cleanup_proved => {
                return Err("Retained actor did not prove detached provider cleanup".into());
            }
            Ok(publication) => (
                (publication.snapshot, publication.newest),
                Some(publication.resident),
            ),
            Err(error) => {
                if !final_snapshot::close_proved_with_scope(
                    &self.0.identity,
                    &self.0.proof,
                    &self.0.source,
                    require_exact,
                )? {
                    return Err(error);
                }
                (final_snapshot::read(&self.0.identity, &self.0.proof, &self.0.source)
                    .map_err(|detail| format!("Provider cleanup is proved, but the exact final publication is unavailable: {detail}"))?, None)
            }
        };
        // Publish the final cursors and stop fence atomically with respect to
        // observer/refresh notifications; no stale live response can intervene.
        self.publish_closed_inner(snapshot, newest, resident);
        (self.0.notify)(Update::RetainedOutcomes);
        Ok(())
    }
    pub fn finish_close(&self) -> Result<(), String> {
        let proved = || -> Result<bool, String> {
            if final_snapshot::retirement_proved(&self.0.identity, &self.0.proof)? {
                return Ok(true);
            }
            if final_snapshot::retire_dead_discovery(
                &self.0.identity.record,
                &self.0.proof,
                Some(&self.0.identity),
                true,
            )? {
                return final_snapshot::retirement_proved(&self.0.identity, &self.0.proof);
            }
            Ok(false)
        };
        if let Err(error) = self.call::<()>("retire", Value::Null) {
            if !proved()? {
                return Err(error);
            }
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if proved()? {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("Final outcomes are acknowledged, but exact helper retirement has not completed; retain its cleanup owner".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    pub(in crate::chat::runtime) fn awaits_close(&self) -> bool {
        self.state().completed
            && self
                .0
                .final_snapshot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_none()
            && self.0.identity.record.holder.is_current()
    }
    pub(crate) fn decide_detached_work(&self, detached: DetachedWork) {
        self.0
            .spare_detached
            .store(detached == DetachedWork::Spare, Ordering::Release);
    }
    /// Who closes the conversation; see
    /// [`crate::chat::runtime::Handle::decide_close_cause`].
    pub(crate) fn decide_close_cause(&self, by: crate::chat::StopCause) {
        *self.0.close_cause.lock().unwrap_or_else(|p| p.into_inner()) = Some(by);
    }
    /// A helper from before sparing ignores the decision and stops it all.
    /// The cause goes last, after the scope a macOS helper reads second, so
    /// a helper from before close causes passes over it, and draws the marker
    /// it always drew.
    pub fn close(&self) -> Result<(), String> {
        let spare = self.0.spare_detached.load(Ordering::Acquire);
        let mut args = self.close_args(json!([spare]), !spare);
        if let Some(by) = self
            .0
            .close_cause
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            && let Value::Array(args) = &mut args
        {
            args.push(json!({ CLOSE_CAUSE: by }));
        }
        let result = self.call_until("close", args, Instant::now() + CLOSE_TIMEOUT);
        self.publish_close_result(result, !spare)
    }
}
impl RemoteActor {
    pub(super) fn cancel_startup(&self) -> Option<Arc<StartupOwner>> {
        let mut startup = self.0.startup.lock().unwrap_or_else(|p| p.into_inner());
        let startup = startup.as_mut()?;
        startup.owner.cancel();
        if !startup.committing {
            startup.release_control();
        }
        Some(startup.owner.clone())
    }

    pub(super) fn original_startup_exit(&self) -> Option<HelperExit> {
        self.0
            .startup
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()?
            .owner
            .progress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .exit
    }
}
impl chat::protocol::LaunchCleanup for RemoteActor {
    fn request_startup_cancel(&self) {
        if let Some(owner) = self.cancel_startup() {
            owner.request_startup_cancel();
        }
    }

    fn startup_cleanup_proof(&self) -> Option<chat::protocol::LaunchOutcome> {
        self.0
            .startup
            .try_lock()
            .ok()?
            .as_ref()?
            .owner
            .startup_cleanup_proof()
    }

    fn retained_startup_identity(&self) -> Option<ActorIdentity> {
        Some(self.identity())
    }

    fn startup_needs_semantic_cleanup(&self) -> bool {
        self.state().installed || self.original_startup_exit() == Some(HelperExit::SemanticClosure)
    }

    fn startup_ended_uninstalled(&self) -> bool {
        has_frame_capability(&self.0.identity.record, STARTUP_EXIT_CAPABILITY)
            && self.original_startup_exit() == Some(HelperExit::PrivateStartup)
    }

    fn startup_reaped(&self) -> bool {
        self.0
            .startup
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|startup| startup.owner.startup_reaped())
    }

    fn killed_startup(&self) -> Option<chat::protocol::KilledStartup> {
        self.0
            .startup
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|startup| startup.owner.killed_startup())
    }

    fn cleanup(&self) -> Result<chat::protocol::LaunchOutcome, String> {
        let owner = self
            .cancel_startup()
            .ok_or("Retained actor lacks its original startup waiter")?;
        if self.startup_needs_semantic_cleanup() {
            return Err("Installed retained actor requires semantic retirement".into());
        }
        let outcome = owner.cleanup()?;
        if self.startup_needs_semantic_cleanup() {
            return Err("Installed retained actor requires semantic retirement".into());
        }
        Ok(outcome)
    }
}
