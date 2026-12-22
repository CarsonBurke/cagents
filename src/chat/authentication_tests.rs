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

/// Claude Code 2.1's own reports, as its stream words them.
#[test]
fn claude_needs_sign_in_only_where_signing_in_replaces_what_was_refused() {
    use claude_login::ClaudeLogin::{self, *};
    let limit = "Failed to authenticate: this login reached its time limit and cannot be renewed. Run `claude auth login` to sign in again, or use `claude setup-token` and set CLAUDE_CODE_OAUTH_TOKEN for unattended jobs";
    for (message, login) in [
        (limit, Expired),
        (
            "Failed to authenticate: this login reached its time limit · Sign in again to continue",
            Expired,
        ),
        (
            "Failed to authenticate: OAuth session expired and could not be refreshed",
            Expired,
        ),
        ("Login expired · Please run /login", Expired),
        ("Not logged in · Please run /login", SignedOut),
        ("Not logged in\nPlease run /login", SignedOut),
        (
            "Failed to authenticate: OAuth token revoked. Log in again.",
            Refused,
        ),
        ("OAuth token revoked · Please run /login", Refused),
        ("Invalid API key · Please run /login", Refused),
        (
            r#"Failed to authenticate. API Error: 401 {"type":"error","error":{"type":"authentication_error","message":"OAuth token has expired"}}"#,
            Refused,
        ),
        ("Invalid API key · Fix external API key", External),
        (
            "Failed to authenticate: OAuth token revoked. Set CLAUDE_CODE_OAUTH_TOKEN to a new token from `claude setup-token`, or unset it and run `claude auth login`.",
            External,
        ),
        (
            "OAuth access token could not be refreshed: the keychain is locked",
            Unrenewed,
        ),
    ] {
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
