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

use crate::host;

/// A new in-memory request context for `profile`, which trusts no server the
/// person let stand unverified.
pub fn create(profile: &Profile) -> Option<RequestContext> {
    let settings = RequestContextSettings::default();
    let context = request_context_create_context(Some(&settings), None).filter(|context| {
        host::excepted_names()
            .iter()
            .all(|name| keep_exception_out(context, name))
    });
    if context.is_none() {
        eprintln!(
            "cagents-browser: could not create the request context for agent profile {}",
            profile.as_str()
        );
    }
    context
}

/// Has `context` refuse the certificates of servers called `name`, whatever
/// the person let stand there. Chromium has an in-memory profile inherit the
/// person's decision where it has none of its own: `SSL_CERT_DECISIONS` is
/// `INHERIT_IN_INCOGNITO`. It takes no decision for every name at once in
/// such a profile, and says nothing of it. One that isn't a dictionary it
/// reads as a refusal and, unlike a dictionary it finds expired or malformed,
/// leaves in place.
pub fn keep_exception_out(context: &RequestContext, name: &str) -> bool {
    let Some(mut refused) = value_create().filter(|value| value.set_bool(0) == 1) else {
        return false;
    };
    // As Chromium's `StatefulSSLHostStateDelegate` files one, by name.
    context.set_website_setting(
        Some(&CefString::from(format!("https://{name}").as_str())),
        None,
        ContentSettingTypes::SSL_CERT_DECISIONS,
        Some(&mut refused),
    );
    true
}
