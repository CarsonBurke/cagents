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
    assert!(!requires_sign_in(Provider::Claude, "Not logged in"));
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
