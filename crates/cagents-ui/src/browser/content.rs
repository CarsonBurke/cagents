//! Files the browser reached but could not render inline.

use std::cell::RefCell;

use crossbeam_channel::Sender;
use tokio::sync::oneshot;
use url::Url;

pub(crate) type Slot = RefCell<Option<servo::UnrenderableNavigation>>;

/// A page the browser loaded and could not show.
#[derive(Debug, Clone)]
pub struct UnrenderableDocument {
    pub url: Url,
    pub content_type: String,
    pub(super) user_agent: String,
    pub(super) cookies: Option<Sender<CookieRequest>>,
    /// The Servo document and the cookie policy of its original request.
    pub(super) navigation: Option<servo::UnrenderableNavigation>,
    /// A CEF agent's file must still resolve to a PDF when fetched without
    /// access to the agent's browser profile.
    pub(super) only_pdf: bool,
}

impl UnrenderableDocument {
    pub(super) fn servo(
        navigation: servo::UnrenderableNavigation,
        cookies: Sender<CookieRequest>,
    ) -> Self {
        Self {
            url: navigation.url.as_url().clone(),
            content_type: navigation.content_type.clone(),
            user_agent: servo::pref!(user_agent),
            cookies: Some(cookies),
            navigation: Some(navigation),
            only_pdf: false,
        }
    }

    pub(crate) fn agent_pdf(url: Url, content_type: String, user_agent: String) -> Self {
        Self {
            url,
            content_type,
            user_agent,
            navigation: None,
            cookies: None,
            only_pdf: true,
        }
    }

    /// PDF bytes are checked again after the download.
    pub fn is_pdf(&self) -> bool {
        is_pdf_type(&self.content_type)
    }

    /// Whether the CEF host fetches this document itself (in the agent
    /// pane's own request context) rather than the UI re-fetching it.
    pub fn fetched_by_host(&self) -> bool {
        self.only_pdf
    }

    /// The `User-Agent` header the navigation request sent, when known.
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }
}

pub fn is_pdf_type(content_type: &str) -> bool {
    content_type.parse::<mime::Mime>().is_ok_and(|mime| {
        mime.essence_str() == "application/pdf" || mime.essence_str() == "application/x-pdf"
    })
}

/// A lookup on the Servo thread for one hop of a file fetch.
pub(super) struct CookieRequest {
    pub url: Url,
    pub navigation: Option<servo::UnrenderableNavigation>,
    pub reply: oneshot::Sender<Option<String>>,
}
