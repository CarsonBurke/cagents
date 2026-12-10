//! Exact GitHub review-request authority, independent of a provider session.
pub use cagents_repository::review::{Census, ObservedRequest, ReviewRequest, ScanPoint};
use cagents_repository::review::{validate_observed, validate_stamped};
use serde::{Deserialize, Serialize};

use crate::github_identity::GitHubRepoKey;

// Kept at its original postcard shape for older carried clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedRequests {
    pub destination: super::Destination,
    pub requests: Vec<ReviewRequest>,
}

impl ObservedRequests {
    pub fn validate(&self) -> Result<(), String> {
        self.destination.validate()?;
        validate_observed(&self.requests)
    }

    pub fn events(self) -> impl Iterator<Item = super::Event> {
        self.requests
            .into_iter()
            .map(move |request| super::Event::review_requested(request, self.destination.clone()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StampedRequests {
    pub destination: super::Destination,
    pub requests: Vec<ObservedRequest>,
}

impl StampedRequests {
    pub fn validate(&self) -> Result<(), String> {
        self.destination.validate()?;
        validate_stamped(&self.requests)
    }

    pub fn events(self) -> impl Iterator<Item = (super::Event, ScanPoint)> {
        self.requests
            .into_iter()
            .map(move |ObservedRequest { request, point }| {
                (
                    super::Event::review_requested(request, self.destination.clone()),
                    point,
                )
            })
    }
}

/// Activation is a fresh authorization read, not a replay of notification
/// content under a potentially different GitHub account.
#[cfg(feature = "ui")]
fn verify_current(request: &ReviewRequest) -> Result<(), String> {
    request.validate()?;
    let key = crate::github::PullRequestKey {
        repository: request.repository_key(),
        number: request.number,
    };
    let page = crate::github::GitHubService::system("gh")
        .review_request_history_page(&key, None, &crate::repository::CancellationToken::new())
        .map_err(|error| error.to_string())?;
    if page.viewer.id != request.viewer {
        return Err("This review alert belongs to a different GitHub account. Refresh review requests with the intended account.".into());
    }
    if page
        .current
        .as_ref()
        .is_none_or(|current| current.id != request.request)
    {
        return Err(
            "This review request is no longer current. Refresh the repository's review requests."
                .into(),
        );
    }
    Ok(())
}

/// A monitor's scope is the repository behind the exact GitHub viewer,
/// independent of which window has the monitor open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MonitorUpdate {
    Watching(Vec<GitHubRepoKey>),
    Completed(Census),
    Observations(StampedRequests),
}

impl MonitorUpdate {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Watching(repositories) => {
                if repositories.len() > 256 {
                    return Err("Review watches exceed one batch".into());
                }
                for repository in repositories {
                    repository.validate().map_err(|error| error.to_string())?;
                }
            }
            Self::Observations(observed) => observed.validate()?,
            Self::Completed(census) => census.validate()?,
        }
        Ok(())
    }
}

#[cfg(feature = "ui")]
pub fn report_monitor(
    application: super::Application,
    update: MonitorUpdate,
) -> Result<(), String> {
    crate::terminal::connect_ready_daemon_for(application)
        .map_err(|error| error.to_string())?
        .client
        .observe_review_monitor(update)
        .map_err(|error| error.to_string())
}

#[cfg(feature = "ui")]
pub async fn report(observed: StampedRequests) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        observed.validate()?;
        crate::terminal::connect_ready_daemon_for(observed.destination.application)
            .map_err(|error| error.to_string())?
            .client
            .observe_review_monitor(MonitorUpdate::Observations(observed))
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())?
}

#[cfg(feature = "ui")]
pub async fn verify(request: ReviewRequest) -> Result<ReviewRequest, String> {
    tokio::task::spawn_blocking(move || {
        verify_current(&request)?;
        Ok(request)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[cfg(test)]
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

    fn observed(request: ReviewRequest) -> ObservedRequest {
        ObservedRequest {
            request,
            point: ScanPoint {
                incarnation: uuid::Uuid::new_v4().to_string(),
                revision: 1,
                at: 1,
            },
        }
    }

    #[test]
    fn exact_review_target_round_trips_without_process_context() {
        let batch = StampedRequests {
            destination: crate::notifications::Destination {
                application: crate::notifications::Application::Ceditor,
                window: "editor-window".into(),
            },
            requests: vec![observed(request())],
        };
        batch.validate().unwrap();
        let (event, _) = batch.events().next().unwrap();
        event.validate().unwrap();
        assert!(
            event.provider.is_none() && event.source_session.is_none() && event.directory.is_none()
        );
        let bytes = postcard::to_stdvec(&event).unwrap();
        assert_eq!(
            postcard::from_bytes::<crate::notifications::Event>(&bytes).unwrap(),
            event
        );
        assert_eq!(
            crate::notifications::Event::from_journal(&serde_json::to_string(&event).unwrap())
                .unwrap(),
            event
        );
        let mut malformed = event;
        malformed.source_session = Some(crate::model::TerminalId::new());
        assert!(malformed.validate().is_err());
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
        let too_many = StampedRequests {
            destination: crate::notifications::Destination {
                application: crate::notifications::Application::Cagents,
                window: "primary".into(),
            },
            requests: vec![observed(request()); 51],
        };
        assert!(too_many.validate().is_err());
    }
}
