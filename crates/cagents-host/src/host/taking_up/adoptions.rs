//! Last observed progress for the sessions a version on trial has to take up.
//! This does not confer ownership or affect admission, retries or rollback.
use super::{Kind, ProtocolError, ProtocolErrorCode, TakingUp, TerminalId};
use crate::{
    agent::Provider,
    diagnostics::{AdoptionFailure, AdoptionProblem as Problem, AdoptionStep as Step},
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct Adoptions(VecDeque<AdoptionFailure>);

impl Adoptions {
    const LIMIT: usize = 128;

    fn remember(&mut self, mut next: AdoptionFailure) {
        if let Some(index) = self.0.iter().position(|item| item.session == next.session) {
            let old = self.0[index];
            // A paired terminal and chat share an ID. Prefer evidence from
            // the chat, and keep a provider we already learned on a retry.
            let terminal = |step| {
                matches!(
                    step,
                    Step::InspectTerminal | Step::RestoreTerminal | Step::RecordTerminal
                )
            };
            if old.provider.is_some() && terminal(next.step) {
                return;
            }
            if terminal(old.step) == terminal(next.step) {
                next.provider = next.provider.or(old.provider);
                // A successful inspection or admission supersedes its own
                // earlier failures. A failed retry can be less informative.
                let advancing = next.problem == Problem::NotFinished
                    && !matches!(next.step, Step::InspectTerminal | Step::InspectChat);
                if !advancing && specificity(old.problem) > specificity(next.problem) {
                    next.problem = old.problem;
                    next.step = old.step;
                }
            }
            self.0.remove(index);
        } else if self.0.len() == Self::LIMIT {
            self.0.pop_front();
        }
        self.0.push_back(next);
    }

    pub(super) fn recovered(&mut self, id: TerminalId) {
        self.0.retain(|item| item.session != id.as_uuid());
    }

    fn missing(&self, sessions: &[Uuid]) -> Vec<AdoptionFailure> {
        // Prefer known failures even when earlier IDs never reached inspection.
        let known: std::collections::BTreeMap<_, _> =
            self.0.iter().map(|item| (item.session, *item)).collect();
        let observed = sessions.iter().filter_map(|id| known.get(id).copied());
        let unknown = sessions
            .iter()
            .filter(|id| !known.contains_key(*id))
            .map(|&session| AdoptionFailure {
                session,
                provider: None,
                step: Step::TakeOver,
                problem: Problem::NotFinished,
            });
        observed.chain(unknown).take(Self::LIMIT).collect()
    }
}

// A new inspection or a less informative refusal on a retry must not erase
// which conversation or account was turned away.
fn specificity(problem: Problem) -> u8 {
    match problem {
        Problem::NotFinished => 0,
        Problem::Unavailable | Problem::Refused | Problem::InvalidRequest => 1,
        Problem::NoAnswer | Problem::Busy => 2,
        _ => 3,
    }
}

fn classified(error: &ProtocolError) -> Problem {
    use ProtocolErrorCode as Code;
    match error.code {
        Code::AccountRemoved | Code::ManagedAccountRemoved(_) => Problem::AccountRemoved,
        Code::AccountRegistryBusy | Code::AccountLifecycleBusy => Problem::AccountBusy,
        Code::UnsupportedVersion => Problem::NotSupported,
        Code::ProofMismatch | Code::TerminalCloseSourceConflict => Problem::SessionMismatch,
        Code::PermissionDenied => Problem::PermissionDenied,
        Code::TerminalNotFound | Code::TerminalCloseSourceAbsent => Problem::NotFound,
        Code::TerminalAlreadyExists | Code::AlreadyConnected | Code::UnprovenChatOwner => {
            Problem::OwnershipConflict
        }
        Code::ChatCapacity => Problem::ChatCapacity,
        Code::StoreBusy | Code::QueueFull | Code::DaemonBusy => Problem::Busy,
        Code::InvalidRequest => Problem::InvalidRequest,
        Code::UpdateRestartStopped => Problem::StoppedForUpdate,
        _ if error.retryable => Problem::Unavailable,
        _ => Problem::Refused,
    }
}

impl TakingUp {
    pub(in crate::host) fn note_adoption(
        &self,
        id: TerminalId,
        provider: Option<Provider>,
        step: Step,
        problem: Problem,
    ) {
        self.lock().adoptions.remember(AdoptionFailure {
            session: id.as_uuid(),
            provider,
            step,
            problem,
        });
    }

    pub(in crate::host) fn missing_adoptions(&self, sessions: &[Uuid]) -> Vec<AdoptionFailure> {
        self.lock().adoptions.missing(sessions)
    }

    /// The inspection transport returns text only. The actual deadline
    /// tells us a timeout without inspecting or saving that text.
    pub(in crate::host) fn inspect_helper<T, E>(
        &self,
        kind: Kind,
        id: TerminalId,
        longest: Duration,
        ask: impl FnOnce(Instant) -> Result<T, E>,
    ) -> Result<T, E> {
        let step = match kind {
            Kind::Native => Step::InspectChat,
            Kind::Terminal => Step::InspectTerminal,
        };
        self.note_adoption(id, None, step, Problem::NotFinished);
        self.ask(longest, |by| {
            ask(by).inspect_err(|_| {
                let problem = if Instant::now() >= by {
                    Problem::NoAnswer
                } else {
                    Problem::Unavailable
                };
                self.note_adoption(id, None, step, problem);
            })
        })
    }

    pub(in crate::host) fn restoring_chat<T>(
        &self,
        id: TerminalId,
        provider: Provider,
        restore: impl FnOnce() -> Result<T, ProtocolError>,
    ) -> Result<T, ProtocolError> {
        self.note_adoption(id, Some(provider), Step::RestoreChat, Problem::NotFinished);
        restore().inspect_err(|error| {
            self.note_adoption(id, Some(provider), Step::RestoreChat, classified(error));
        })
    }

    pub(in crate::host) fn terminal_failed(
        &self,
        id: TerminalId,
        step: Step,
        error: &ProtocolError,
    ) {
        self.note_adoption(id, None, step, classified(error));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_sessions_missing_at_the_trial_deadline_are_reported() {
        let taking = TakingUp::default();
        let recovered = TerminalId::new();
        let waiting = TerminalId::new();
        let missed = TerminalId::new();
        taking
            .inspect_helper(Kind::Terminal, recovered, Duration::ZERO, |_| {
                Err::<(), _>("private")
            })
            .unwrap_err();
        taking
            .inspect_helper(Kind::Terminal, recovered, Duration::ZERO, |_| {
                Ok::<_, ()>(())
            })
            .unwrap();
        taking
            .restoring_chat(waiting, Provider::Claude, || {
                // The trial ends while the provider is still connecting.
                let failures = taking.missing_adoptions(&[waiting.as_uuid(), missed.as_uuid()]);
                assert_eq!(
                    failures,
                    [
                        AdoptionFailure {
                            session: waiting.as_uuid(),
                            provider: Some(Provider::Claude),
                            step: Step::RestoreChat,
                            problem: Problem::NotFinished
                        },
                        AdoptionFailure {
                            session: missed.as_uuid(),
                            provider: None,
                            step: Step::TakeOver,
                            problem: Problem::NotFinished
                        },
                    ]
                );
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn a_paired_terminal_and_a_failed_retry_do_not_hide_a_chat_refusal() {
        let taking = TakingUp::default();
        let id = TerminalId::new();
        let key = Uuid::new_v4();
        let error = ProtocolError::new(
            ProtocolErrorCode::ManagedAccountRemoved(crate::terminal_ipc::RemovedAccount {
                provider: Provider::Codex,
                key,
                restorable_home: true,
            }),
            "private provider output",
            false,
        );
        let failure = taking.restoring_chat(id, Provider::Codex, || Err::<(), _>(error.clone()));
        assert_eq!(failure.unwrap_err(), error);
        taking.terminal_failed(
            id,
            Step::RestoreTerminal,
            &ProtocolError::new(ProtocolErrorCode::InvalidRequest, "private", false),
        );
        taking
            .inspect_helper(Kind::Native, id, Duration::ZERO, |_| {
                Err::<(), _>("private")
            })
            .unwrap_err();
        let failures = taking.missing_adoptions(&[id.as_uuid()]);
        assert_eq!(
            failures,
            [AdoptionFailure {
                session: id.as_uuid(),
                provider: Some(Provider::Codex),
                step: Step::RestoreChat,
                problem: Problem::AccountRemoved
            }]
        );
        let bytes = serde_json::to_string(&failures).unwrap();
        assert!(!bytes.contains("private"));
        assert!(!bytes.contains(&key.to_string()));
    }

    #[test]
    fn known_failures_and_new_progress_take_precedence() {
        let taking = TakingUp::default();
        let mut ids: Vec<_> = (0..Adoptions::LIMIT).map(|_| Uuid::new_v4()).collect();
        let last = TerminalId::new();
        ids.push(last.as_uuid());
        taking.note_adoption(
            last,
            Some(Provider::Claude),
            Step::RestoreChat,
            Problem::ChatCapacity,
        );
        let recorded = taking.missing_adoptions(&ids);
        assert_eq!(recorded.len(), Adoptions::LIMIT);
        assert_eq!(recorded[0].session, last.as_uuid());
        assert_eq!(recorded[0].problem, Problem::ChatCapacity);
        taking.note_adoption(
            last,
            Some(Provider::Claude),
            Step::ConfirmChat,
            Problem::NotFinished,
        );
        let updated = taking.missing_adoptions(&ids);
        assert_eq!(updated[0].problem, Problem::NotFinished);
        assert_eq!(updated[0].step, Step::ConfirmChat);
        taking.became(Kind::Native, last, None);
        assert!(taking.lock().adoptions.0.is_empty());
    }

    #[test]
    fn an_inspection_timeout_needs_no_provider_or_error_text() {
        let taking = TakingUp::default();
        let id = TerminalId::new();
        taking
            .inspect_helper(Kind::Terminal, id, Duration::ZERO, |_| {
                Err::<(), _>("private")
            })
            .unwrap_err();
        assert_eq!(
            taking.missing_adoptions(&[id.as_uuid()]),
            [AdoptionFailure {
                session: id.as_uuid(),
                provider: None,
                step: Step::InspectTerminal,
                problem: Problem::NoAnswer,
            }]
        );
        for _ in 0..Adoptions::LIMIT {
            taking.note_adoption(
                TerminalId::new(),
                None,
                Step::InspectChat,
                Problem::Unavailable,
            );
        }
        assert_eq!(taking.lock().adoptions.0.len(), Adoptions::LIMIT);
        assert_eq!(
            taking.missing_adoptions(&[id.as_uuid()])[0].step,
            Step::TakeOver
        );
    }
}
