//! Browser panes an agent session opened, as the host sees them.
//!
//! Each agent lineage's panes run in an in-memory profile of their own, never
//! the person's, so an agent starts signed out and its cookies, storage and
//! service workers stay apart from the person's and from other agents'. The UI
//! names the profile in [`crate::protocol::Request::Open`]; the host keeps one
//! request context per profile for its life and refuses navigation in it to
//! anything but web pages.

use serde::{Deserialize, Serialize};

/// The longest profile key the host accepts.
const MAX_PROFILE: usize = 64;

/// The agent profile a pane runs in: the lineage that opened it, as the UI
/// names it. Keys are short and use only ASCII letters, digits and `-`, so
/// the host can name a directory after one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Profile(String);

impl Profile {
    pub fn new(key: impl Into<String>) -> Option<Self> {
        let key = key.into();
        (!key.is_empty()
            && key.len() <= MAX_PROFILE
            && key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'))
        .then_some(Self(key))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Profile {
    type Error = String;

    fn try_from(key: String) -> Result<Self, Self::Error> {
        Self::new(key).ok_or_else(|| "a browser profile key is ASCII letters, digits and -".into())
    }
}

impl From<Profile> for String {
    fn from(profile: Profile) -> Self {
        profile.0
    }
}

/// Whether a frame in an agent's pane may navigate to `url`: http, https and
/// `data:` pages and exactly `about:blank`, as
/// `cagents::browser_agent::refused_url` allows the address an agent opens,
/// which this crate can't depend on. Change the two together. A local file,
/// the browser's own pages, DevTools, a page's source, `javascript:` and
/// `blob:` URLs would reach beyond the web an agent drives.
///
/// A subframe may also load `about:srcdoc`, the document of an inline frame
/// its page wrote, which never leaves that page.
pub fn navigation_allowed(url: &str, main_frame: bool) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" | "data" => true,
        "about" => rest == "blank" || (!main_frame && rest == "srcdoc"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_keys_name_a_directory_and_nothing_else() {
        let lineage = "0b8f3a52-5f0c-4a8e-9d7e-2c1f6a3b4d5e";
        assert_eq!(Profile::new(lineage).unwrap().as_str(), lineage);
        for refused in ["", "..", "a/b", "a b", "ä", &"a".repeat(MAX_PROFILE + 1)] {
            assert!(Profile::new(refused).is_none(), "{refused:?}");
        }
        assert!(serde_json::from_str::<Profile>(r#""../person""#).is_err());
        let profile = Profile::new(lineage).unwrap();
        let json = serde_json::to_string(&profile).unwrap();
        assert_eq!(serde_json::from_str::<Profile>(&json).unwrap(), profile);
    }

    #[test]
    fn agent_frames_navigate_only_to_the_web() {
        for allowed in [
            "https://example.com/",
            "http://localhost:3000/a?b#c",
            "HTTPS://EXAMPLE.COM/",
            "about:blank",
            "data:text/html,hi",
        ] {
            assert!(navigation_allowed(allowed, true), "{allowed}");
            assert!(navigation_allowed(allowed, false), "{allowed}");
        }
        assert!(navigation_allowed("about:srcdoc", false));
        assert!(!navigation_allowed("about:srcdoc", true));
        for refused in [
            "file:///etc/passwd",
            "chrome://settings/",
            "chrome-untrusted://terminal/",
            "devtools://devtools/bundled/inspector.html",
            "view-source:https://example.com/",
            "about:settings",
            "about:blank#top",
            "javascript:alert(1)",
            "blob:https://example.com/0b8f3a52",
            "filesystem:https://example.com/temporary/a",
            "",
            "example.com",
        ] {
            assert!(!navigation_allowed(refused, true), "{refused}");
            assert!(!navigation_allowed(refused, false), "{refused}");
        }
    }
}
