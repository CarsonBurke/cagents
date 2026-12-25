//! A login Claude refused, and how the conversation finds that it works again.
//!
//! The process outlives its login: Claude Code reads the saved one again for
//! its next request, so signing in elsewhere mends the running conversation.
//! Asking for the account's usage is such a request, and one that sends no
//! prompt, so its answer says whether the login this conversation runs on is
//! accepted now.
use super::*;
use crate::chat::claude_login::{self, ClaudeLogin};

/// Marks a usage request that checks the login, on the retained copy only.
pub(super) const CHECKS: &str = "_cagents_login_check";

const STILL_REFUSED: &str =
    "Claude still can't use this account. Finish signing in, then try again";
const UNCONFIRMED: &str = "Claude couldn't confirm the sign-in just now. Try again in a moment";

/// How long a check may go unanswered before another may take its place.
const CHECK_GRACE: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Login {
    /// The launch gives Claude credentials of its own.
    launched_with: bool,
    /// Claude says that it uses a key that isn't from its login.
    keyed: bool,
    /// When Claude was last asked whether its login works.
    asked: Option<Instant>,
    /// The report of refused credentials, while it is the last thing the main
    /// conversation says.
    refused: Option<String>,
    /// Such a report that ends the history this process resumed, until the
    /// process is ready to be asked whether it still holds.
    reopened: Option<String>,
}

impl Login {
    pub(super) fn new(recipe: &crate::model::LaunchRecipe) -> Self {
        Self {
            launched_with: crate::account::credential_overrides(Provider::Claude)
                .iter()
                .any(|name| recipe.environment.contains_key(*name)),
            ..Self::default()
        }
    }

    /// When the answer to the last check no longer counts.
    pub(super) fn check_given_up_at(&self) -> Option<Instant> {
        self.asked.map(|asked| asked + CHECK_GRACE)
    }

    /// Where Claude says its key is from. A key that its own sign-in stored,
    /// or none, is its login's.
    pub(super) fn keyed_by(&mut self, source: &str) {
        self.keyed = matches!(source, "ANTHROPIC_API_KEY" | "apiKeyHelper");
    }

    /// The report of an assistant message marked with `code`. The code says
    /// only that credentials were refused, so it is told apart here where
    /// they weren't the saved login.
    pub(super) fn report(&self, code: &str, text: &str) -> String {
        let external = code == claude_login::REFUSED && (self.launched_with || self.keyed);
        chat::failure::claude_error_report(
            if external {
                claude_login::EXTERNAL_REFUSED
            } else {
                code
            },
            text,
        )
    }

    /// Records what the main conversation says next: `report` is the message
    /// when the API marked it as failed. Preserves both refused-login codes
    /// and `"rate_limit"` so neutral prose on the closing `result` retains
    /// the error classification.
    pub(super) fn said(&mut self, report: Option<&str>) {
        self.refused = report
            .filter(|report| {
                ClaudeLogin::parse(report).is_some()
                    || chat::failure::claude_error_parts(report)
                        .is_some_and(|(code, _)| code == "rate_limit")
            })
            .map(str::to_owned);
    }

    /// A turn's closing error repeats its last message without the code that
    /// says what failed, and would replace the report that has it.
    pub(super) fn closing(&mut self, error: Option<String>) -> Option<String> {
        let refused = self.refused.take();
        let error = error?;
        Some(
            refused
                .filter(|report| {
                    chat::failure::reported_text(report).trim()
                        == chat::failure::reported_text(&error).trim()
                })
                .unwrap_or(error),
        )
    }

    /// The conversation was cleared. What Claude signs in with, and a check
    /// under way, are the process's.
    pub(super) fn forget_refusal(&mut self) {
        self.refused = None;
        self.reopened = None;
    }

    /// The history the process resumed has been replayed.
    pub(super) fn resumed(&mut self) {
        self.reopened = self
            .refused
            .take()
            .filter(|report| chat::requires_sign_in(Provider::Claude, report));
    }
}

impl Claude {
    /// Asks whether the login that failed this conversation is accepted now.
    /// Nothing is sent again.
    pub(super) fn verify_login(&mut self, failure: String) -> Result<Step, String> {
        let asking = self
            .controls
            .values()
            .any(|request| request.get(CHECKS).is_some())
            && self
                .login
                .asked
                .is_some_and(|asked| asked.elapsed() < CHECK_GRACE);
        if self.activity.is_busy() || asking {
            return Err("Finish the active turn or login verification before resuming".into());
        }
        if !chat::requires_sign_in(Provider::Claude, &failure) {
            return Err("This conversation has no recognized sign-in failure".into());
        }
        self.ask_login(failure, false)
    }

    /// A resumed conversation that ends in a refused login may have been
    /// signed in since. It is asked rather than assumed, and says so again
    /// only if the login is still refused.
    pub(super) fn check_reopened_login(&mut self, step: &mut Step) {
        if let Some(failure) = self.login.reopened.take()
            && let Ok(asked) = self.ask_login(failure, true)
        {
            step.writes.extend(asked.writes);
        }
    }

    fn ask_login(&mut self, failure: String, reopened: bool) -> Result<Step, String> {
        // One whose answer was lost gives way.
        self.controls
            .retain(|_, request| request.get(CHECKS).is_none());
        self.login.asked = Some(Instant::now());
        self.control(json!({
            "subtype": "get_usage",
            CHECKS: {
                "failure": failure,
                "reopened": reopened,
                "generation": self.attention_generation,
            },
        }))
    }

    pub(super) fn login_checked(&mut self, request: &Value, response: &Value, step: &mut Step) {
        let check = &request[CHECKS];
        // A turn begun since says for itself whether the login works.
        if self.activity.is_busy() || check["generation"] != json!(self.attention_generation) {
            return;
        }
        let failure = string(check, "failure").to_owned();
        let accepted =
            crate::account::claude::login_accepted(if string(response, "subtype") == "error" {
                Err(string(response, "error"))
            } else {
                Ok(&response["response"])
            });
        step.events
            .push(match (accepted, check["reopened"] == true) {
                (Some(false), true) => Event::Error {
                    message: failure,
                    fatal: false,
                },
                (_, true) => return,
                (Some(true), false) => Event::LoginRecovered { failure },
                (accepted, false) => Event::LoginVerificationFailed {
                    failure,
                    detail: if accepted.is_some() {
                        STILL_REFUSED
                    } else {
                        UNCONFIRMED
                    }
                    .into(),
                },
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: &str = "Failed to authenticate: this login reached its time limit and cannot be renewed. Run `claude auth login` to sign in again";

    fn report() -> String {
        chat::failure::claude_error_report("authentication_failed", LIMIT)
    }

    fn refused(uuid: &str) -> Value {
        json!({"type":"assistant","uuid":uuid,"error":"authentication_failed","message":{"id":uuid,"role":"assistant","model":"<synthetic>","content":[{"type":"text","text":LIMIT}]}})
    }

    fn result(uuid: &str, text: &str) -> Value {
        json!({"type":"result","uuid":uuid,"subtype":"success","is_error":true,"result":text})
    }

    fn errors(step: &Step) -> Vec<&str> {
        step.events
            .iter()
            .filter_map(|event| match event {
                Event::Error { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect()
    }

    fn answer(asked: &Step, response: Value) -> Value {
        let request = &asked.writes[0];
        assert_eq!(request["request"], json!({"subtype":"get_usage"}));
        let mut response = response;
        response["request_id"] = request["request_id"].clone();
        json!({"type":"control_response","response":response})
    }

    #[test]
    fn a_turn_s_closing_error_keeps_the_code_of_the_login_it_repeats() {
        let mut adapter = Claude::default();
        let said = adapter.receive(refused("a")).unwrap();
        assert_eq!(errors(&said), [report()]);
        let closed = adapter.receive(result("r", LIMIT)).unwrap();
        assert_eq!(errors(&closed), [report()]);

        // Another failure since is the one the turn ended on.
        adapter.receive(refused("b")).unwrap();
        let closed = adapter.receive(result("s", "Something else")).unwrap();
        assert_eq!(errors(&closed), ["Something else"]);
        // And the code belongs to one turn.
        let closed = adapter.receive(result("t", LIMIT)).unwrap();
        assert_eq!(errors(&closed), [LIMIT]);
    }

    #[test]
    fn a_turn_s_closing_error_keeps_rate_limit_code_for_neutral_prose() {
        const NEUTRAL: &str = "Please try again later";
        let expected = chat::failure::claude_error_report("rate_limit", NEUTRAL);
        let limited = json!({"type":"assistant","uuid":"rl","error":"rate_limit","message":{"id":"rl","role":"assistant","model":"<synthetic>","content":[{"type":"text","text":NEUTRAL}]}});
        let mut adapter = Claude::default();
        let said = adapter.receive(limited.clone()).unwrap();
        assert_eq!(errors(&said), [expected.as_str()]);
        let closed = adapter.receive(result("r1", NEUTRAL)).unwrap();
        assert_eq!(errors(&closed), [expected.as_str()]);
        assert_eq!(
            chat::failure::Failure::parse(Provider::Claude, errors(&closed)[0])
                .map(|failure| failure.kind),
            Some(chat::failure::FailureKind::AccountLimit)
        );

        // Replaying a rate-limit error in history never triggers a sign-in check.
        let mut reopened = Claude::default();
        reopened
            .message_with_tools(&limited, &mut Step::default(), true)
            .unwrap();
        reopened.login.resumed();
        let mut asked = Step::default();
        reopened.check_reopened_login(&mut asked);
        assert!(asked.writes.is_empty());
    }

    /// Claude words a refused key and a refused login the same, and only the
    /// second is answered by signing in.
    #[test]
    fn a_refused_key_from_the_environment_is_not_a_login_to_renew() {
        const BARE: &str = "Failed to authenticate. API Error: 401 Invalid credentials";
        let refused = json!({"type":"assistant","uuid":"a","error":"authentication_failed","message":{"id":"a","role":"assistant","model":"<synthetic>","content":[{"type":"text","text":BARE}]}});
        let ends = |mut adapter: Claude| {
            adapter.receive(refused.clone()).unwrap();
            let closed = adapter.receive(result("r", BARE)).unwrap();
            let [error] = errors(&closed)[..] else {
                panic!("one closing error")
            };
            ClaudeLogin::parse(error)
        };
        let keyed = |source: &str| {
            let mut adapter = Claude::default();
            adapter
                .receive(json!({"type":"system","subtype":"init","session_id":uuid::Uuid::new_v4().to_string(),"apiKeySource":source}))
                .unwrap();
            adapter
        };
        assert_eq!(ends(Claude::default()), Some(ClaudeLogin::Refused));
        assert_eq!(ends(keyed("none")), Some(ClaudeLogin::Refused));
        assert_eq!(
            ends(keyed("/login managed key")),
            Some(ClaudeLogin::Refused)
        );
        assert_eq!(ends(keyed("apiKeyHelper")), Some(ClaudeLogin::External));
        assert_eq!(
            ends(keyed("ANTHROPIC_API_KEY")),
            Some(ClaudeLogin::External)
        );
        let launched = || Claude {
            login: Login {
                launched_with: true,
                ..Login::default()
            },
            ..Claude::default()
        };
        assert_eq!(ends(launched()), Some(ClaudeLogin::External));
        // `/clear` starts another conversation in the same process.
        let mut cleared = launched();
        cleared.login.said(Some(&report()));
        cleared
            .receive(json!({"type":"conversation_reset"}))
            .unwrap();
        assert!(cleared.login.refused.is_none());
        assert_eq!(ends(cleared), Some(ClaudeLogin::External));
    }

    #[test]
    fn a_check_whose_answer_was_lost_gives_way_to_the_next() {
        let mut adapter = Claude {
            ready: true,
            ..Claude::default()
        };
        let command = || Command::ResumeAfterLogin {
            failure: report(),
            expected: None,
        };
        let lost = adapter.command(command()).unwrap();
        adapter.login.asked = Instant::now().checked_sub(CHECK_GRACE);
        let asked = adapter.command(command()).unwrap();
        let accepted = json!({"subtype":"success","response":{"rate_limits_available":false}});
        let late = adapter.receive(answer(&lost, accepted.clone())).unwrap();
        assert!(late.events.is_empty());
        let checked = adapter.receive(answer(&asked, accepted)).unwrap();
        assert_eq!(
            checked.events,
            [Event::LoginRecovered { failure: report() }]
        );
    }

    #[test]
    fn signing_in_is_verified_on_the_running_process_without_a_prompt() {
        let quota = json!({"subtype":"success","response":{"rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":12.0,"resets_at":"2026-12-23T00:00:00Z"}}}});
        for (response, expected) in [
            (quota, None),
            (
                json!({"subtype":"error","error":"Not logged in"}),
                Some(STILL_REFUSED),
            ),
            (
                json!({"subtype":"error","error":"overloaded"}),
                Some(UNCONFIRMED),
            ),
            (
                json!({"subtype":"error","error":"OAuth access token could not be refreshed: another Claude Code process is holding the refresh lock"}),
                Some(UNCONFIRMED),
            ),
            (
                json!({"subtype":"success","response":{"rate_limits_available":true}}),
                Some(UNCONFIRMED),
            ),
            // Billed for what it uses, with no plan limits to read.
            (
                json!({"subtype":"success","response":{"rate_limits_available":false}}),
                None,
            ),
        ] {
            let mut adapter = Claude {
                ready: true,
                ..Claude::default()
            };
            let command = || Command::ResumeAfterLogin {
                failure: report(),
                expected: None,
            };
            let asked = adapter.command(command()).unwrap();
            assert!(adapter.command(command()).is_err(), "one check at a time");
            let checked = adapter.receive(answer(&asked, response)).unwrap();
            assert_eq!(
                checked.events,
                [match expected {
                    None => Event::LoginRecovered { failure: report() },
                    Some(detail) => Event::LoginVerificationFailed {
                        failure: report(),
                        detail: detail.into(),
                    },
                }]
            );
            assert!(checked.writes.is_empty(), "nothing is sent again");
        }
        let mut adapter = Claude::default();
        assert!(
            adapter
                .command(Command::ResumeAfterLogin {
                    failure: "Invalid API key · Fix external API key".into(),
                    expected: None,
                })
                .is_err()
        );
    }

    #[test]
    fn a_reopened_conversation_asks_whether_its_last_refusal_still_holds() {
        let refused_again = json!({"subtype":"error","error":"Not logged in"});
        let mut adapter = Claude::default();
        adapter
            .message_with_tools(&refused("a"), &mut Step::default(), true)
            .unwrap();
        adapter.login.resumed();
        let mut asked = Step::default();
        adapter.check_reopened_login(&mut asked);
        let checked = adapter
            .receive(answer(&asked, refused_again.clone()))
            .unwrap();
        assert_eq!(errors(&checked), [report()]);

        // Not answered plainly, it is left to the next message.
        adapter.login.reopened = Some(report());
        let mut asked = Step::default();
        adapter.check_reopened_login(&mut asked);
        let checked = adapter
            .receive(answer(
                &asked,
                json!({"subtype":"error","error":"overloaded"}),
            ))
            .unwrap();
        assert!(checked.events.is_empty());

        // A message after the refusal means it was dealt with.
        adapter
            .message_with_tools(&refused("b"), &mut Step::default(), true)
            .unwrap();
        adapter
            .message_with_tools(
                &json!({"type":"user","uuid":"u","message":{"role":"user","content":"again"}}),
                &mut Step::default(),
                true,
            )
            .unwrap();
        adapter.login.resumed();
        let mut asked = Step::default();
        adapter.check_reopened_login(&mut asked);
        assert!(asked.writes.is_empty());
    }
}
