//! Reading a release and making sure its publisher signed it.
//!
//! Only the signature is trusted. The signed metadata names the hash of the
//! list of files, and the list the hash of every file and of every piece they
//! are made from.

use crate::{Error, Fetch, FetchError, Folder, Patience, Result, Web};
use cagents_install::{
    Digest, FileList, Withdrawn,
    signature::{self, Purpose, TrustedKey},
};
use serde::Deserialize;
use std::collections::BTreeMap;

const METADATA_LIMIT: u64 = 4 << 20;
const LIST_LIMIT: u64 = 16 << 20;
const SIGNATURE_LIMIT: u64 = 64 << 10;
const STATUS_LIMIT: u64 = 256 << 10;
const SCHEMA: u32 = 2;
const STATUS: &str = "release-status.json";

/// Where new versions come from, and whose signature makes them trusted.
pub struct Feed {
    pub fetch: Box<dyn Fetch>,
    /// The name of the signed metadata this build reads. A release may carry
    /// others, for builds that trust other keys.
    pub metadata: &'static str,
    pub repository: &'static str,
    /// The platform whose files are wanted.
    pub target: &'static str,
    pub keys: Vec<TrustedKey>,
}

/// A release's list of files for this platform, signed.
#[derive(Debug)]
pub struct Release {
    pub list: FileList,
    /// The list as published, which its hash and its folder's name are for.
    pub bytes: Vec<u8>,
}

#[derive(Deserialize)]
struct Metadata {
    schema_version: u32,
    repository: String,
    version: String,
    assets: BTreeMap<String, Asset>,
}

#[derive(Deserialize)]
struct Asset {
    size: u64,
    sha256: Digest,
}

/// Which versions their publisher took back. Every newer one has a higher
/// number, so that an old one cannot be passed off as the newest.
#[derive(Debug, Deserialize)]
pub(crate) struct Status {
    pub(crate) number: u64,
    #[serde(default)]
    withdrawn: Vec<TakenBack>,
}

#[derive(Debug, Deserialize)]
struct TakenBack {
    #[serde(flatten)]
    withdrawn: Withdrawn,
    /// For these platforms only; without any, for all.
    #[serde(default)]
    targets: Vec<String>,
}

impl Status {
    /// What was taken back for `target`.
    pub(crate) fn withdrawn(self, target: &str) -> Vec<Withdrawn> {
        self.withdrawn
            .into_iter()
            .filter(|it| it.targets.is_empty() || it.targets.iter().any(|it| it == target))
            .map(|it| it.withdrawn)
            .collect()
    }
}

impl Feed {
    /// Reads from `base`, an `https://` address or a `file:///` folder laid
    /// out in the same way, as `version` of cagents.
    pub fn new(
        base: &str,
        version: &str,
        metadata: &'static str,
        repository: &'static str,
        target: &'static str,
        keys: Vec<TrustedKey>,
    ) -> Self {
        let fetch: Box<dyn Fetch> = match base.strip_prefix("file://") {
            Some(folder) => Box::new(Folder::new(folder.into())),
            None => Box::new(Web::new(base, version)),
        };
        Self {
            fetch,
            metadata,
            repository,
            target,
            keys,
        }
    }

    pub(crate) fn latest(&self) -> Result<Option<String>, FetchError> {
        self.fetch.latest(self.metadata)
    }

    /// The release `version`, or the one it sends this build to first: when
    /// the signing keys change, a release carries the metadata of the one
    /// that introduced the new keys for everybody who does not know them yet.
    pub(crate) fn release(&self, version: &str, patience: &mut Patience) -> Result<Release> {
        let mut metadata = self.metadata(version, patience)?;
        if metadata.version != version {
            let first = metadata.version;
            metadata = self.metadata(&first, patience)?;
            if metadata.version != first {
                return Err(invalid("the release names a different version"));
            }
        }
        let version = &metadata.version;
        let name = format!("cagents-{version}-{}.files.json", self.target);
        let asset = metadata
            .assets
            .get(&name)
            .ok_or_else(|| invalid(format!("cagents {version} cannot be prepared in advance")))?;
        if asset.size > LIST_LIMIT {
            return Err(invalid("the release's list of files is too large"));
        }
        let path = format!("download/v{version}/{name}");
        let bytes = patience.persist(|| {
            let bytes = self.fetch.small(&path, asset.size)?;
            if Digest::of(&bytes) != asset.sha256 {
                return Err(FetchError::Unexpected(format!(
                    "{name} is not the signed one"
                )));
            }
            Ok(bytes)
        })?;
        let list = FileList::parse(&bytes)?;
        if list.version != *version || list.target != self.target {
            return Err(invalid("the release's list of files is another one's"));
        }
        // The list says where the bytes are; the metadata has the last word on
        // what was published.
        if !metadata
            .assets
            .get(&list.pieces.name)
            .is_some_and(|it| it.size == list.pieces.size && it.sha256 == list.pieces.sha256)
        {
            return Err(invalid("the release lacks the files its list is made from"));
        }
        Ok(Release { list, bytes })
    }

    fn metadata(&self, version: &str, patience: &mut Patience) -> Result<Metadata> {
        let bytes = self.signed(
            Purpose::Release,
            version,
            self.metadata,
            METADATA_LIMIT,
            patience,
        )?;
        let metadata: Metadata = serde_json::from_slice(&bytes)
            .map_err(|error| invalid(format!("unreadable release metadata: {error}")))?;
        if metadata.schema_version != SCHEMA || metadata.repository != self.repository {
            return Err(invalid(
                "the release metadata is not one this version reads",
            ));
        }
        Ok(metadata)
    }

    /// What `latest` says about itself and the releases before it. One this
    /// version cannot use is none: a later release may sign it with a key that
    /// is not known here, and still lead to the version that knows it. Whoever
    /// could spoil it could also leave it out.
    pub(crate) fn status(&self, latest: &str, patience: &mut Patience) -> Result<Option<Status>> {
        let status = self
            .signed(Purpose::Status, latest, STATUS, STATUS_LIMIT, patience)
            .and_then(|bytes| {
                serde_json::from_slice(&bytes)
                    .map_err(|error| invalid(format!("unreadable release status: {error}")))
            });
        match status {
            Ok(status) => Ok(Some(status)),
            Err(Error::Fetch(FetchError::Missing(_))) => Ok(None),
            Err(error) if error.offline() => Err(error),
            Err(error) => {
                tracing::warn!(%error, latest, "ignored the status of a release");
                Ok(None)
            }
        }
    }

    fn signed(
        &self,
        purpose: Purpose,
        version: &str,
        name: &str,
        limit: u64,
        patience: &mut Patience,
    ) -> Result<Vec<u8>> {
        if !semver::Version::parse(version).is_ok_and(|parsed| parsed.to_string() == version) {
            return Err(invalid(format!("{version:?} is not a version of cagents")));
        }
        let path = format!("download/v{version}/{name}");
        let bytes = patience.persist(|| self.fetch.small(&path, limit))?;
        let armored =
            patience.persist(|| self.fetch.small(&format!("{path}.sig"), SIGNATURE_LIMIT))?;
        let armored =
            String::from_utf8(armored).map_err(|_| invalid("the signature is malformed"))?;
        signature::verify(purpose, &bytes, &armored, &self.keys)?;
        Ok(bytes)
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}
