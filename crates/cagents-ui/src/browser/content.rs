//! Files an agent's browser pane reached that Chromium's PDF viewer cannot
//! open inline, which the CEF host fetches for the in-app PDF viewer.

use url::Url;

/// A document the browser reached that the UI shows in its own document view.
#[derive(Debug, Clone)]
pub struct UnrenderableDocument {
    pub url: Url,
    pub content_type: String,
    user_agent: String,
}

impl UnrenderableDocument {
    pub(crate) fn agent_pdf(url: Url, content_type: String, user_agent: String) -> Self {
        Self {
            url,
            content_type,
            user_agent,
        }
    }

    /// PDF bytes are checked again after the download.
    pub fn is_pdf(&self) -> bool {
        is_pdf_type(&self.content_type)
    }

    /// The `User-Agent` header the navigation request sent, when known.
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }
}

pub fn is_pdf_type(content_type: &str) -> bool {
    let essence = content_type
        .split(';')
        .next()
        .map(str::trim)
        .unwrap_or_default();
    essence.eq_ignore_ascii_case("application/pdf")
        || essence.eq_ignore_ascii_case("application/x-pdf")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_pdf_media_types_with_parameters_and_case() {
        assert!(is_pdf_type("application/pdf"));
        assert!(is_pdf_type("APPLICATION/PDF; charset=utf-8"));
        assert!(is_pdf_type(" application/x-pdf ; name=paper.pdf "));
        assert!(!is_pdf_type("text/html"));
        assert!(!is_pdf_type("application/pdf+xml"));
        assert!(!is_pdf_type(""));
    }
}
