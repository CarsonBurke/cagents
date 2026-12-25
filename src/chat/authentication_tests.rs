use super::*;

#[test]
fn sign_in_recovery_requires_an_explicit_codex_authentication_failure() {
    for message in [
        "Your access token could not be refreshed because you have since logged out or signed in to another account. Please sign in again.",
        "Codex RPC error: refresh token has already been used",
        "Authentication token expired. Please sign in again.",
        "Codex RPC error: Not logged in",
    ] {
        assert!(requires_sign_in(Provider::Codex, message), "{message}");
    }
    for message in [
        "HTTP 401 from the deployment tool",
        "Connection refused",
        "Permission denied",
        "Please sign in again to the database",
        "Token budget exhausted",
    ] {
        assert!(!requires_sign_in(Provider::Codex, message), "{message}");
    }
    assert!(!requires_sign_in(Provider::Omp, "Not logged in"));
}

/// A first sign-in and a lost one need the same step, but only the words of
/// the second say that there was one.
#[test]
fn a_sign_in_lapsed_only_where_the_failure_speaks_of_one() {
    for message in [
        "Your access token could not be refreshed because you have since logged out or signed in to another account. Please sign in again.",
        "Codex RPC error: refresh token has already been used",
        "Authentication token expired. Please sign in again.",
        "Codex: unauthorized\nYour session was revoked.",
    ] {
        assert!(requires_sign_in(Provider::Codex, message), "{message}");
        assert!(sign_in_lapsed(Provider::Codex, message), "{message}");
    }
    let acp = format!("{ACP_SIGN_IN_PREFIX}: sign in to Antigravity, then try again.");
    for (provider, message) in [
        (
            Provider::Codex,
            "Codex is not logged in. Sign in, then send your message again.",
        ),
        (
            Provider::Codex,
            "Codex: unauthorized\nunexpected status 401 Unauthorized: Missing bearer",
        ),
        (Provider::Antigravity, acp.as_str()),
    ] {
        assert!(requires_sign_in(provider, message), "{message}");
        assert!(!sign_in_lapsed(provider, message), "{message}");
    }
}

#[test]
fn an_acp_provider_needs_sign_in_only_for_its_adapter_s_own_words() {
    let failure =
        format!("{ACP_SIGN_IN_PREFIX}: sign in to Antigravity, then try again. (log in first)");
    assert!(requires_sign_in(Provider::Antigravity, &failure));
    // The words a tool's output may quote are not the protocol's signal.
    for message in [
        "Not logged in",
        "The deployment said: Authentication required",
        "Please sign in again",
    ] {
        assert!(
            !requires_sign_in(Provider::Antigravity, message),
            "{message}"
        );
    }
}

/// Claude Code 2.1's own reports, as its stream words them, each with the
/// login it speaks of.
#[test]
fn claude_needs_sign_in_only_where_signing_in_replaces_what_was_refused() {
    use claude_login::ClaudeLogin::{self, *};
    #[derive(serde::Deserialize)]
    struct Refusal {
        login: String,
        text: String,
    }
    let refusals: Vec<Refusal> = serde_json::from_str(include_str!(
        "../../tests/fixtures/claude-login-refusals.json"
    ))
    .unwrap();
    for Refusal {
        login: name,
        text: message,
    } in &refusals
    {
        let login = [Expired, SignedOut, Refused, External, Unrenewed]
            .into_iter()
            .find(|login| format!("{login:?}") == *name)
            .unwrap_or_else(|| panic!("no such login: {name}"));
        assert_eq!(ClaudeLogin::parse(message), Some(login), "{message}");
        let report = failure::claude_error_report("authentication_failed", message);
        assert_eq!(ClaudeLogin::parse(&report), Some(login), "{report}");
        for text in [message, &report] {
            assert_eq!(
                requires_sign_in(Provider::Claude, text),
                matches!(login, Expired | SignedOut | Refused),
                "{text}"
            );
            let shown = failure::Failure::parse(Provider::Claude, text).unwrap();
            assert_eq!(shown.kind, failure::FailureKind::Authentication, "{text}");
            assert_eq!(shown.summary, login.summary(), "{text}");
            assert!(!shown.action.contains('`'), "no commands: {}", shown.action);
        }
        // Asked whether it works again, a login Claude couldn't renew just
        // then is neither accepted nor refused.
        if login == Unrenewed {
            let answer = crate::account::claude::login_accepted(Err(message));
            assert_eq!(answer, None, "{message}");
        }
    }
}

/// A release may word a refusal in a way this one doesn't know. The code
/// still says what it is, and the words whether signing in helps.
#[test]
fn claude_s_code_names_a_refused_login_in_words_not_seen_before() {
    use claude_login::ClaudeLogin::{External, Refused};
    let coded = |text: &str| {
        claude_login::ClaudeLogin::parse(&failure::claude_error_report(
            "authentication_failed",
            text,
        ))
    };
    assert_eq!(
        coded("Your account needs to sign in once more."),
        Some(Refused)
    );
    assert_eq!(coded(""), Some(Refused));
    for text in [
        "The API key in ANTHROPIC_API_KEY was rejected",
        "Could not load AWS credentials",
        "The gateway refused the token",
    ] {
        assert_eq!(coded(text), Some(External), "{text}");
    }
    // The adapter's own code for a key it knows Claude was given, which the
    // words don't tell from a login. Words that name the login still win.
    let given = |text: &str| {
        claude_login::ClaudeLogin::parse(&failure::claude_error_report(
            claude_login::EXTERNAL_REFUSED,
            text,
        ))
    };
    assert_eq!(
        given("Failed to authenticate. API Error: 401 Invalid credentials"),
        Some(External)
    );
    assert_eq!(
        given("Login expired · Please run /login"),
        Some(claude_login::ClaudeLogin::Expired)
    );
    assert_eq!(
        claude_login::ClaudeLogin::parse(&failure::claude_error_report(
            "invalid_request",
            "Your account needs to sign in once more."
        )),
        None
    );
}

#[test]
fn text_that_quotes_a_refused_login_is_not_claude_s_report_of_one() {
    for message in [
        "Not logged in",
        "gh: Not logged in · Please run /login",
        "HTTP 401 from the deployment tool",
        "The nested agent said: Failed to authenticate: OAuth session expired",
        "Exit code 1\nFailed to authenticate: this login reached its time limit",
        "authentication_failed",
        "API Error: 401 unauthorized",
    ] {
        assert!(!requires_sign_in(Provider::Claude, message), "{message}");
    }
    // Bounded, however much a report quotes, and safe to cut anywhere.
    let long = format!("Not logged in · Please run /login {}", "é".repeat(1 << 20));
    assert!(requires_sign_in(Provider::Claude, &long));
}
