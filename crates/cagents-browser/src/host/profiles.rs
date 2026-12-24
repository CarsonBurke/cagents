//! Agent profiles: one in-memory CEF request context per agent lineage.
//!
//! A context created with an empty `cache_path` is CEF's "incognito mode":
//! its cookies, storage, cache and service workers live in memory only and
//! go with the host. CEF shares a context between requests only when they
//! name the same non-empty `cache_path`; each empty one is a profile of its
//! own. That was checked on CEF 158 by setting a cookie in one agent's pane
//! and loading the same site in another agent's and in the person's: neither
//! sent it. The host keeps each lineage's context while a pane runs in it
//! and for a grace after the UI releases it (see
//! [`cagents_browser::agent::Releases`]), so the lineage's later panes share
//! its sign-ins; a pane opened after that, and every pane of a restarted
//! host, starts signed out.

use cagents_browser::agent::Profile;
use cef::*;

/// A new in-memory request context for `profile`, which trusts no server the
/// person let stand unverified.
pub fn create(profile: &Profile) -> Option<RequestContext> {
    let settings = RequestContextSettings::default();
    let context = request_context_create_context(Some(&settings), None)
        .filter(|context| keep_exceptions_out(context).is_some());
    if context.is_none() {
        eprintln!(
            "cagents-browser: could not create the request context for agent profile {}",
            profile.as_str()
        );
    }
    context
}

/// Has `context` find a decision of its own for the certificate of any server.
/// Chromium has an in-memory profile inherit the person's where it has none:
/// `SSL_CERT_DECISIONS` is `INHERIT_IN_INCOGNITO`. It reads a decision that
/// isn't a dictionary as a refusal and, unlike a dictionary it finds expired
/// or malformed, leaves it in place.
fn keep_exceptions_out(context: &RequestContext) -> Option<()> {
    let mut refused = value_create()?;
    (refused.set_bool(0) == 1).then_some(())?;
    // Without addresses it is for every server.
    context.set_website_setting(
        None,
        None,
        ContentSettingTypes::SSL_CERT_DECISIONS,
        Some(&mut refused),
    );
    Some(())
}
