//! Reading a release and making sure its publisher signed it.
//!
//! Only the signature is trusted. The signed metadata names the hash of the
//! list of files, and the list the hash of every file and of every piece they
//! are made from.

use crate::{Error, Fetch, FetchError, Folder, Patience, Result, Web};
use cagents_install::{
    Digest, FileList, Withdrawn,
    network::{SENTENCE, plain},
    signature::{self, Purpose, TrustedKey},
};
use serde::Deserialize;
use std::collections::BTreeMap;

const METADATA_LIMIT: u64 = 4 << 20;
const LIST_LIMIT: u64 = 16 << 20;
const SIGNATURE_LIMIT: u64 = 64 << 10;
const STATUS_LIMIT: u64 = 256 << 10;
const SCHEMA: u32 = 2;
const STATUS_SCHEMA: u32 = 1;
/// The one address of the status, whichever version is the newest.
const STATUS: &str = "download/update-status/cagents-update-status.json";
/// The one address of the newest nightly's name.
const NIGHTLY: &str = "download/nightly/cagents-nightly.json";
const NIGHTLY_LIMIT: u64 = 4 << 10;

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

/// What is said about the nightlies.
#[derive(Deserialize)]
pub(crate) struct Nightly {
    /// The one that is offered.
    pub(crate) version: String,
    /// The last one not to be offered any more, nor any before it but
    /// `version`.
    #[serde(default)]
    pub(crate) withheld: Option<String>,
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

/// The status as published: in one file, so that nobody ever sees a new one
/// beside the signature of the one before.
#[derive(Deserialize)]
struct Envelope {
    /// The status itself, exactly as it was signed.
    signed: String,
    signatures: String,
    /// The [`StatusKey`] that signed it, unless a release key did.
    #[serde(default)]
    key: Option<serde_json::Value>,
}

/// The word of a release key that another key signs the status: one that is at
/// hand whenever a version has to be taken back, and good for nothing else.
#[derive(Deserialize)]
struct StatusKey {
    product: String,
    schema: u32,
    turn: u64,
    key: String,
}

/// Which versions their publisher took back. Every newer status has a higher
/// number, so that an old one cannot be passed off as the newest.
#[derive(Debug, Deserialize)]
pub(crate) struct Status {
    product: String,
    schema: u32,
    /// Counts before the number, and only a release key can raise it. So
    /// whoever got hold of the status key cannot have the last word.
    #[serde(default)]
    turn: u64,
    number: u64,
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
    /// A status is newer than those with a lower age.
    pub(crate) fn age(&self) -> (u64, u64) {
        (self.turn, self.number)
    }

    /// What was taken back for `target`.
    pub(crate) fn withdrawn(&self, target: &str) -> Vec<Withdrawn> {
        self.withdrawn
            .iter()
            .filter(|it| it.targets.is_empty() || it.targets.iter().any(|it| it == target))
            .map(|it| it.withdrawn.clone())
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

    /// The nightly that is offered to those who want them. As with the latest
    /// release, nobody signs which one it is, only the release itself. A name
    /// that is not there, as while it is replaced, or cannot be read now is none,
    /// and keeps nobody from what everybody is offered.
    pub(crate) fn nightly(&self, patience: &mut Patience) -> Option<Nightly> {
        let bytes = match patience.persist(|| self.fetch.small(NIGHTLY, NIGHTLY_LIMIT)) {
            Ok(bytes) => bytes,
            Err(Error::Fetch(FetchError::Missing(_))) => return None,
            Err(error) => {
                tracing::warn!(%error, "could not read the name of the newest nightly");
                return None;
            }
        };
        match serde_json::from_slice(&bytes) {
            Ok(Nightly { version, withheld })
                if crate::is_version(&version)
                    && withheld.as_deref().is_none_or(crate::is_version) =>
            {
                Some(Nightly { version, withheld })
            }
            _ => {
                tracing::warn!("ignored a name of the newest nightly that is no version");
                None
            }
        }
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
        if !crate::is_version(version) {
            return Err(invalid(format!("{version:?} is not a version of cagents")));
        }
        let path = format!("download/v{version}/{}", self.metadata);
        let bytes = patience.persist(|| self.fetch.small(&path, METADATA_LIMIT))?;
        let armored =
            patience.persist(|| self.fetch.small(&format!("{path}.sig"), SIGNATURE_LIMIT))?;
        let armored =
            String::from_utf8(armored).map_err(|_| invalid("the signature is malformed"))?;
        signature::verify(Purpose::Release, &bytes, &armored, &self.keys)?;
        let metadata: Metadata = serde_json::from_slice(&bytes)
            .map_err(|error| invalid(format!("unreadable release metadata: {error}")))?;
        if metadata.schema_version != SCHEMA || metadata.repository != self.repository {
            return Err(invalid(
                "the release metadata is not one this version reads",
            ));
        }
        Ok(metadata)
    }

    /// What the publisher says about the releases. One that is not there or
    /// that this version cannot use is none, and changes nothing: whoever could
    /// spoil it could also keep it away.
    pub(crate) fn status(&self, patience: &mut Patience) -> Result<Option<Status>> {
        match self.signed_status(patience) {
            Ok(status) => Ok(Some(status)),
            Err(Error::Fetch(FetchError::Missing(_))) => Ok(None),
            Err(error) if error.offline() => Err(error),
            Err(error) => {
                tracing::warn!(%error, "ignored the status of the releases");
                Ok(None)
            }
        }
    }

    fn signed_status(&self, patience: &mut Patience) -> Result<Status> {
        let unreadable = |error: serde_json::Error| invalid(format!("unreadable status: {error}"));
        let bytes = patience.persist(|| self.fetch.small(STATUS, STATUS_LIMIT))?;
        let envelope: Envelope = serde_json::from_slice(&bytes).map_err(unreadable)?;
        let signed_by = |keys: &[TrustedKey]| {
            let (signed, signatures) = (envelope.signed.as_bytes(), &envelope.signatures);
            signature::verify(Purpose::Status, signed, signatures, keys)
        };
        let turn = match (signed_by(&self.keys), &envelope.key) {
            (Ok(()), _) => None,
            (Err(error), None) => return Err(error.into()),
            (Err(_), Some(key)) => {
                let (turn, key) = self.status_key(key)?;
                signed_by(&[key])?;
                Some(turn)
            }
        };
        let mut status: Status = serde_json::from_str(&envelope.signed).map_err(unreadable)?;
        if status.product != "cagents" || status.schema != STATUS_SCHEMA {
            return Err(invalid("the status is not one this version reads"));
        }
        if turn.is_some_and(|turn| turn != status.turn) {
            return Err(invalid("the status is signed with the key of another turn"));
        }
        for TakenBack { withdrawn, .. } in &mut status.withdrawn {
            // People read it in cagents' own words.
            withdrawn.reason = plain(&withdrawn.reason, SENTENCE);
            // Offering a version less takes nothing away. Leaving the one that
            // runs does, so that needs a release key's word.
            withdrawn.go_back &= turn.is_none();
        }
        Ok(status)
    }

    /// The key that a release key lets sign the status, and in which turn.
    fn status_key(&self, envelope: &serde_json::Value) -> Result<(u64, TrustedKey)> {
        let unreadable =
            |error: serde_json::Error| invalid(format!("unreadable status key: {error}"));
        let envelope = Envelope::deserialize(envelope).map_err(unreadable)?;
        signature::verify(
            Purpose::StatusKey,
            envelope.signed.as_bytes(),
            &envelope.signatures,
            &self.keys,
        )?;
        let key: StatusKey = serde_json::from_str(&envelope.signed).map_err(unreadable)?;
        if key.product != "cagents" || key.schema != STATUS_SCHEMA {
            return Err(invalid("the status key is not one this version reads"));
        }
        Ok((key.turn, TrustedKey::parse(&key.key)?))
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}
