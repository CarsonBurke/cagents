//! Which repositories a computer's projects come from, as it tells a window
//! that lists it beside others (#5592).
//!
//! The window decides from this which projects are one
//! ([`Catalog::groups`](crate::project_catalog::Catalog::groups)). It holds one
//! request open to each computer's daemon, which answers once something
//! changed: nothing is asked again and again.
//!
//! No address a project is configured with crosses the wire, as it can carry a
//! password. What does is made from the repository it was found to lead to, and
//! the window reads it as strictly as the daemon did, so that no reply can name
//! a repository the parser wouldn't.
//!
//! [`Request`] and [`Reply`] cross the wire as JSON inside
//! [`ProjectOrigins`](crate::terminal_ipc::named::ProjectOrigins).

use std::{
    collections::{BTreeSet, HashSet},
    path::PathBuf,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    device::DeviceId,
    project_catalog::{
        Checkout, Location,
        origin::{FetchUrl, MAX_URL_BYTES, OriginIdentity, RepositoryPath, Unproven},
    },
};

/// How long the daemon holds a [`Request`] that has nothing to report. The
/// window then asks again, which also finds out that the link is gone.
pub const HOLD: Duration = Duration::from_secs(120);

/// How long the daemon reads for before it answers with what it has.
pub const READING: Duration = Duration::from_secs(60);

/// The most projects a computer tells of. One with more tells of none: a second
/// clone could be among those left out.
pub const MAX_PROJECTS: usize = 1024;

/// The most first commits a history has here. One with more counts as unread.
pub const MAX_ROOTS: usize = 64;

/// Answered once the projects are other than those `seen` stands for, or after
/// [`hold`](Self::hold).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// The [`Reply::token`] last received. Without one the computer looks at
    /// everything again, also at what it can't watch.
    pub seen: Option<String>,
    /// The projects whose history the window needs, as few as decide something.
    /// Any that isn't a project of the computer's is ignored.
    pub histories: BTreeSet<PathBuf>,
    /// At most [`HOLD`].
    pub hold_seconds: u64,
}

/// What the computer knows of its projects, open and closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub token: String,
    pub projects: Vec<Project>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    /// The daemon's key for it.
    pub path: PathBuf,
    pub closed: bool,
    pub origin: Origin,
    pub history: History,
}

/// Where Git fetches a project from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    /// The address of a repository on a listed forge, made from its identity.
    Address(String),
    /// The path of a repository, on a server the computer's SSH configuration
    /// didn't name for certain.
    Unresolved(String),
    /// Somewhere else, which the reply doesn't say.
    Unlisted,
    NoOrigin,
    Submodule,
    Folder,
    Missing,
    Unread,
}

/// As [`project_catalog::History`](crate::project_catalog::History).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum History {
    /// Also of a project whose history wasn't asked for.
    Unread,
    Shallow,
    Roots(BTreeSet<String>),
}

impl Origin {
    pub fn of(origin: &Result<OriginIdentity, Unproven>) -> Self {
        match origin {
            Ok(origin) => {
                let address = origin.address();
                if address.len() > MAX_URL_BYTES {
                    // The window couldn't read it, so it can't be compared.
                    return Self::Unread;
                }
                Self::Address(address)
            }
            Err(Unproven::Unresolved { path }) => Self::Unresolved(path.as_str().to_owned()),
            Err(Unproven::Unread) => Self::Unread,
            Err(Unproven::Folder) => Self::Folder,
            Err(Unproven::Missing) => Self::Missing,
            Err(Unproven::Submodule) => Self::Submodule,
            Err(Unproven::NoOrigin) => Self::NoOrigin,
            Err(
                Unproven::Malformed
                | Unproven::Protocol
                | Unproven::SshUser
                | Unproven::Host
                | Unproven::Port
                | Unproven::Path,
            ) => Self::Unlisted,
        }
    }

    /// What this proves here. `None` for an address the daemon can't have made.
    fn proven(&self) -> Option<Result<OriginIdentity, Unproven>> {
        Some(match self {
            Self::Address(address) => {
                let origin = FetchUrl::parse(address).and_then(|url| url.identity(None));
                Ok(origin.ok().filter(|origin| origin.address() == *address)?)
            }
            Self::Unresolved(path) => Err(Unproven::Unresolved {
                path: (path.len() <= MAX_URL_BYTES)
                    .then(|| RepositoryPath::parse(path).ok())
                    .flatten()?,
            }),
            Self::Unlisted => Err(Unproven::Host),
            Self::NoOrigin => Err(Unproven::NoOrigin),
            Self::Submodule => Err(Unproven::Submodule),
            Self::Folder => Err(Unproven::Folder),
            Self::Missing => Err(Unproven::Missing),
            Self::Unread => Err(Unproven::Unread),
        })
    }
}

impl History {
    /// `None` for what no Git printed.
    fn proven(self) -> Option<crate::project_catalog::History> {
        use crate::project_catalog::History as Known;
        Some(match self {
            Self::Unread => Known::Unread,
            Self::Shallow => Known::Shallow,
            Self::Roots(roots) => {
                let whole = roots.len() <= MAX_ROOTS && roots.iter().all(|id| is_object_id(id));
                Known::Complete(whole.then_some(roots)?)
            }
        })
    }
}

/// Whether `id` is a full object ID as Git prints one.
pub fn is_object_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64)
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl Request {
    pub fn hold(&self) -> Duration {
        Duration::from_secs(self.hold_seconds).min(HOLD)
    }

    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| error.to_string())
    }

    pub fn decode(request: &str) -> Result<Self, String> {
        let request: Self = serde_json::from_str(request).map_err(|error| error.to_string())?;
        if request.histories.len() > MAX_PROJECTS {
            return Err(format!(
                "At most {MAX_PROJECTS} histories are read at once."
            ));
        }
        Ok(request)
    }
}

impl Reply {
    pub fn new(projects: Vec<Project>) -> Result<Self, String> {
        if projects.len() > MAX_PROJECTS {
            return Err(format!(
                "This computer has more than {MAX_PROJECTS} projects."
            ));
        }
        let told = serde_json::to_vec(&projects).map_err(|error| error.to_string())?;
        Ok(Self {
            token: crate::digest::hex(&Sha256::digest(told)),
            projects,
        })
    }

    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| error.to_string())
    }

    pub fn decode(reply: &str) -> Result<Self, String> {
        serde_json::from_str(reply).map_err(|error| error.to_string())
    }

    /// The projects as `device`'s. All of them or none: with one left out, a
    /// second clone would go unnoticed.
    pub fn checkouts(self, device: DeviceId) -> Result<Vec<Checkout>, String> {
        if self.projects.len() > MAX_PROJECTS {
            return Err("It told of too many projects.".into());
        }
        let mut told = HashSet::with_capacity(self.projects.len());
        self.projects
            .into_iter()
            .map(|project| {
                let Project {
                    path,
                    closed,
                    origin,
                    history,
                } = project;
                if !path.is_absolute() || !told.insert(path.clone()) {
                    return Err("It told of a project twice, or not where it is.".to_owned());
                }
                let unusable = || "It told of a repository in a way no daemon does.".to_owned();
                Ok(Checkout {
                    location: Location { device, path },
                    closed,
                    origin: origin.proven().ok_or_else(unusable)?,
                    history: history.proven().ok_or_else(unusable)?,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device() -> DeviceId {
        "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap()
    }

    fn project(path: &str, origin: Origin) -> Project {
        Project {
            path: path.into(),
            closed: false,
            origin,
            history: History::Unread,
        }
    }

    fn told(projects: Vec<Project>) -> Result<Vec<Checkout>, String> {
        let reply = Reply::new(projects).unwrap().encode().unwrap();
        Reply::decode(&reply).unwrap().checkouts(device())
    }

    /// The window learns the repository and not how the computer reaches it.
    #[test]
    fn a_password_in_an_address_stays_where_it_is() {
        let url = FetchUrl::parse("https://person:s3cret@github.com/Acme/App.git").unwrap();
        let origin = url.identity(None);
        let there = project("/app", Origin::of(&origin));
        assert_eq!(
            there.origin,
            Origin::Address("https://github.com/acme/app".into())
        );
        let here = told(vec![there]).unwrap();
        assert_eq!(here[0].origin, origin);
    }

    #[test]
    fn every_reason_means_the_same_to_the_window() {
        let path = RepositoryPath::parse("acme/app").unwrap();
        for reason in [
            Unproven::Unread,
            Unproven::Folder,
            Unproven::Missing,
            Unproven::Submodule,
            Unproven::NoOrigin,
            Unproven::Unresolved { path },
            Unproven::Host,
        ] {
            let there = project("/app", Origin::of(&Err(reason.clone())));
            assert_eq!(told(vec![there]).unwrap()[0].origin, Err(reason));
        }
        // Somewhere that is no listed forge is all it says of the rest.
        for reason in [Unproven::Protocol, Unproven::SshUser, Unproven::Port] {
            assert_eq!(Origin::of(&Err(reason)), Origin::Unlisted);
        }
    }

    /// One project told in a way the daemon wouldn't leaves the computer
    /// without evidence, rather than with less of it.
    #[test]
    fn a_reply_the_daemon_would_not_give_is_no_evidence() {
        let good = || project("/app", Origin::Folder);
        assert!(told(vec![good()]).is_ok());
        let roots = |roots: Vec<String>| Project {
            history: History::Roots(roots.into_iter().collect()),
            ..project("/other", Origin::Folder)
        };
        let id = |number: usize| format!("{number:040x}");
        for bad in [
            good(),
            project("app", Origin::Folder),
            project(
                "/other",
                Origin::Address("https://github.com/Acme/App".into()),
            ),
            project("/other", Origin::Address("git@github.com:acme/app".into())),
            project(
                "/other",
                Origin::Address("https://example.com/acme/app".into()),
            ),
            project("/other", Origin::Unresolved("../app".into())),
            roots(vec!["abc".into()]),
            roots(vec!["A".repeat(40)]),
            roots((0..=MAX_ROOTS).map(id).collect()),
        ] {
            assert!(told(vec![good(), bad.clone()]).is_err(), "{bad:?}");
        }
        assert!(told(vec![roots((0..MAX_ROOTS).map(id).collect())]).is_ok());
        let many = (0..=MAX_PROJECTS).map(|index| project(&format!("/{index}"), Origin::Folder));
        assert!(Reply::new(many.collect()).is_err());
    }

    #[test]
    fn a_token_stands_for_what_was_told() {
        let token = |origin| Reply::new(vec![project("/app", origin)]).unwrap().token;
        assert_eq!(token(Origin::Folder), token(Origin::Folder));
        assert_ne!(token(Origin::Folder), token(Origin::Missing));
    }

    #[test]
    fn a_window_holds_no_request_longer_than_the_daemon_does() {
        let asked = Request {
            hold_seconds: u64::MAX,
            ..Request::default()
        };
        assert_eq!(asked.hold(), HOLD);
        assert_eq!(Request::decode(&asked.encode().unwrap()), Ok(asked));
        let many = Request {
            histories: (0..=MAX_PROJECTS)
                .map(|index| format!("/{index}").into())
                .collect(),
            ..Request::default()
        };
        assert!(Request::decode(&many.encode().unwrap()).is_err());
    }
}
