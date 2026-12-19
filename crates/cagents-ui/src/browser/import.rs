//! An import of the person's sign-ins from another browser, as the
//! application hands it to the browser engine, and what comes back.
//!
//! The CEF host sets the cookies in the person's own profile, where they
//! persist; the cookies travel to it in a sealed memfd and never enter a
//! message or a log (see [`cagents_browser::cookies`]).

use std::sync::{Arc, atomic::AtomicBool};

use cagents_browser::cookies as wire;
use cagents_browser_import::{Cookie, SameSite};

/// Why the profile asks for the import to be offered.
pub use cagents_browser::protocol::ImportOffer;

#[derive(Clone, Debug, Default)]
pub struct ImportReport {
    pub cookies: usize,
    pub sites: usize,
    pub skipped: usize,
    pub cancelled: bool,
}

pub struct ImportRequest {
    pub cookies: Vec<Cookie>,
    /// Stops the import after the cookies already set.
    pub cancel: Arc<AtomicBool>,
    pub result: crossbeam_channel::Sender<Result<ImportReport, String>>,
}

impl std::fmt::Debug for ImportRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportRequest")
            .field("count", &self.cookies.len())
            .finish_non_exhaustive()
    }
}

/// The cookies laid out for the CEF host. Values are moved, not copied.
pub(super) fn to_wire(cookies: Vec<Cookie>) -> Vec<wire::Cookie> {
    cookies
        .into_iter()
        .map(|cookie| wire::Cookie {
            host: cookie.host,
            domain: cookie.domain,
            path: cookie.path,
            name: cookie.name,
            value: cookie.value,
            secure: cookie.secure,
            http_only: cookie.http_only,
            same_site: match cookie.same_site {
                SameSite::None => wire::SameSite::None,
                SameSite::Lax => wire::SameSite::Lax,
                SameSite::Strict => wire::SameSite::Strict,
            },
            expires: cookie.expires_unix,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroize::Zeroizing;

    #[test]
    fn a_cookie_value_never_reaches_debug_output_or_a_message() {
        const SECRET: &str = "hunter2-sign-in";
        let cookie = || Cookie {
            host: "example.test".into(),
            domain: true,
            path: "/".into(),
            name: "sid".into(),
            value: Zeroizing::new(SECRET.into()),
            secure: true,
            http_only: true,
            same_site: SameSite::Lax,
            expires_unix: Some(4_102_444_800),
        };
        let (result, _) = crossbeam_channel::bounded(1);
        let request = ImportRequest {
            cookies: vec![cookie()],
            cancel: Arc::default(),
            result,
        };
        let command = super::super::handle::Command::Import(request);
        let wire = to_wire(vec![cookie()]);
        let message =
            serde_json::to_string(&cagents_browser::protocol::Request::ImportCookies { job: 1 })
                .unwrap();
        let rendered = format!("{command:?} {command:#?} {wire:?} {wire:#?} {message}");
        assert!(!rendered.contains(SECRET), "{rendered}");
        assert_eq!(wire[0].value.as_str(), SECRET, "the value itself travels");
        assert_eq!(wire[0].same_site, wire::SameSite::Lax);
        assert_eq!(wire[0].expires, Some(4_102_444_800));
    }
}
