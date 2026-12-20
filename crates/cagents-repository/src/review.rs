//! Exact GitHub review-request authority, independent of a provider session.

use crate::github_identity::GitHubRepoKey;
use serde::{Deserialize, Serialize};

fn valid_node(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'+' | b'/' | b'=')
        })
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ReviewRequest {
    pub host: String,
    pub port: Option<u16>,
    pub owner: String,
    pub repository: String,
    pub number: u64,
    pub viewer: String,
    pub request: String,
}

impl ReviewRequest {
    pub fn validate(&self) -> Result<(), String> {
        let component = |s: &str| {
            !s.is_empty()
                && s.len() <= 100
                && s != "."
                && s != ".."
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
        };
        if self.host.is_empty()
            || self.host.len() > 253
            || self.host != self.host.to_ascii_lowercase()
            || self.owner != self.owner.to_ascii_lowercase()
            || self.repository != self.repository.to_ascii_lowercase()
            || !component(&self.owner)
            || !component(&self.repository)
            || self.number == 0
            || self.number > i32::MAX as u64
            || !valid_node(&self.viewer)
            || !valid_node(&self.request)
        {
            return Err("Invalid review-request identity".into());
        }
        let url = url::Url::parse(&self.url()).map_err(|_| "Invalid review repository host")?;
        if url.host_str() != Some(self.host.as_str())
            || url.username() != ""
            || url.password().is_some()
            || url.port_or_known_default() != Some(self.port.unwrap_or(443))
        {
            return Err("Invalid review repository host".into());
        }
        Ok(())
    }

    pub fn url(&self) -> String {
        let authority = self
            .port
            .map_or_else(|| self.host.clone(), |port| format!("{}:{port}", self.host));
        format!(
            "https://{authority}/{}/{}/pull/{}",
            self.owner, self.repository, self.number
        )
    }

    /// Request IDs are immutable GitHub nodes. Route text may change (repository
    /// rename), but the same viewer/request must never be charged a second alert.
    #[doc(hidden)]
    pub fn storage_key(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        for part in [
            self.host.as_bytes(),
            self.viewer.as_bytes(),
            self.request.as_bytes(),
        ] {
            digest.update((part.len() as u64).to_le_bytes());
            digest.update(part);
        }
        digest.update(self.port.unwrap_or(443).to_le_bytes());
        format!(
            "review:{}",
            base16ct::lower::encode_string(&digest.finalize())
        )
    }

    pub fn repository_key(&self) -> GitHubRepoKey {
        GitHubRepoKey {
            host: self.host.clone(),
            port: self.port,
            owner: self.owner.clone(),
            name: self.repository.clone(),
        }
    }
}

/// The point in the credential-scoped shared cache that supplied evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanPoint {
    pub incarnation: String,
    pub revision: u64,
    pub at: u64,
}

impl ScanPoint {
    const CLOCK_ONLY: &str = "00000000-0000-0000-0000-000000000000";

    /// Older shared caches record when a settled scan began, but have no
    /// stored revision checkpoint for that start.
    #[cfg(any(feature = "ui", feature = "host"))]
    #[doc(hidden)]
    pub fn legacy_census(at: u64) -> Self {
        Self {
            incarnation: Self::CLOCK_ONLY.into(),
            revision: 0,
            at,
        }
    }

    fn valid(&self) -> bool {
        self.at > 0 && uuid::Uuid::parse_str(&self.incarnation).is_ok_and(|id| !id.is_nil())
    }

    fn valid_census(&self) -> bool {
        self.valid() || self.at > 0 && self.incarnation == Self::CLOCK_ONLY && self.revision == 0
    }

    pub fn precedes_census(&self, start: &Self) -> bool {
        if self.incarnation == start.incarnation && self.incarnation != Self::CLOCK_ONLY {
            self.revision <= start.revision
        } else {
            self.at < start.at
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedRequest {
    pub request: ReviewRequest,
    pub point: ScanPoint,
}

#[doc(hidden)]
pub fn validate_observed(requests: &[ReviewRequest]) -> Result<(), String> {
    validate_requests(requests, requests.len())
}

#[doc(hidden)]
pub fn validate_stamped(requests: &[ObservedRequest]) -> Result<(), String> {
    validate_requests(
        requests.iter().map(|request| &request.request),
        requests.len(),
    )?;
    if requests.iter().any(|request| !request.point.valid()) {
        return Err("Review observation has no cache identity".into());
    }
    Ok(())
}

fn validate_requests<'a>(
    requests: impl IntoIterator<Item = &'a ReviewRequest>,
    count: usize,
) -> Result<(), String> {
    if count > 50 {
        return Err("Review-request batch exceeds one page".into());
    }
    for request in requests {
        request.validate()?;
    }
    Ok(())
}

/// Complete GitHub pagination, cached in the same credential scope as its pages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Census {
    pub repository: GitHubRepoKey,
    pub start: ScanPoint,
    pub viewer: String,
    pub current: std::collections::BTreeMap<u64, String>,
}

impl Census {
    pub fn validate(&self) -> Result<(), String> {
        self.repository
            .validate()
            .map_err(|error| error.to_string())?;
        if !self.start.valid_census()
            || !valid_node(&self.viewer)
            || self.current.len() > 4096
            || self
                .current
                .iter()
                .any(|(&number, request)| number == 0 || !valid_node(request))
        {
            return Err("Review census has invalid cache, viewer or request identities".into());
        }
        Ok(())
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    fn request() -> ReviewRequest {
        ReviewRequest {
            host: "github.com".into(),
            port: None,
            owner: "owner".into(),
            repository: "repo".into(),
            number: 51,
            viewer: "viewer-node".into(),
            request: "request-node".into(),
        }
    }

    #[test]
    fn immutable_request_ledger_distinguishes_viewers_and_rerequests() {
        let original = request();
        let mut changed = original.clone();
        changed.repository = "renamed".into();
        assert_eq!(original.storage_key(), changed.storage_key());
        changed.request = "another-request".into();
        assert_ne!(original.storage_key(), changed.storage_key());
        changed = original.clone();
        changed.viewer = "another-viewer".into();
        assert_ne!(original.storage_key(), changed.storage_key());
        changed = original.clone();
        changed.host = "github.example.com".into();
        assert_ne!(original.storage_key(), changed.storage_key());
    }

    #[test]
    fn malformed_review_authority_is_rejected_before_delivery() {
        for host in [
            "github.com/other",
            "user@github.com",
            "github.com?x=1",
            "GITHUB.COM",
        ] {
            let mut invalid = request();
            invalid.host = host.into();
            assert!(invalid.validate().is_err(), "{host}");
        }
        let mut invalid = request();
        invalid.owner = "..".into();
        assert!(invalid.validate().is_err());
        invalid = request();
        invalid.viewer = "viewer\nnode".into();
        assert!(invalid.validate().is_err());
    }
}
