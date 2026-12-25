//! The list of files a release publishes for each platform, and every
//! version on disk keeps as `.cagents-files.json`.
//!
//! The release's signed metadata carries the list's own hash, so a file that
//! matches the list is a file the release's signer published.

use crate::{Result, invalid};
use cagents_os::digest;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{
    collections::HashSet,
    fmt,
    path::{Component, Path},
};

/// Where a version keeps its list, at the top of its own folder.
pub const LIST_NAME: &str = ".cagents-files.json";

/// Ends the name of a version's folder that has only [`Part::Base`].
pub(crate) const BASE_ONLY: &str = "-base";
const HASH_IN_NAME: usize = 12;

/// The newest shape this build reads.
const SCHEMA: u32 = 1;
/// Many times what a release holds. Beyond these a list is not one of ours.
const MAX_FILES: usize = 20_000;
const MAX_TOTAL: u64 = 8 << 30;
const MAX_FIELD: usize = 128;

/// A SHA-256, written as 64 lowercase hex digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Digest([u8; 32]);

impl Digest {
    pub fn of(bytes: &[u8]) -> Self {
        Self::parse(&digest::sha256_hex(bytes)).expect("a hash is 64 lowercase hex digits")
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn parse(text: &str) -> Option<Self> {
        let text = text.as_bytes();
        if text.len() != 64 {
            return None;
        }
        let digit = |byte: u8| match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        };
        let mut bytes = [0; 32];
        for (byte, pair) in bytes.iter_mut().zip(text.chunks_exact(2)) {
            *byte = digit(pair[0])? << 4 | digit(pair[1])?;
        }
        Some(Self(bytes))
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&digest::hex(&self.0))
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| de::Error::custom("not a SHA-256"))
    }
}

/// Everything one release installs on one platform. Fields a newer release
/// adds are ignored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileList {
    schema: u32,
    product: String,
    pub version: String,
    pub target: String,
    pub source_commit: String,
    /// The protocol this version's service speaks,
    pub protocol: u32,
    /// and the oldest one it still answers, where that is an older one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_protocol: Option<u32>,
    pub pieces: Pieces,
    pub files: Vec<Entry>,
}

/// The release asset that holds every file's compressed bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pieces {
    pub name: String,
    pub size: u64,
    pub sha256: Digest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Relative to the version's folder, with `/` between its parts.
    pub path: String,
    pub mode: u32,
    pub size: u64,
    pub sha256: Digest,
    pub part: Part,
    /// The whole file as one zstd frame.
    pub piece: Span,
    /// Ways to make it from a file of an earlier release.
    #[serde(default)]
    pub patches: Vec<Patch>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Part {
    /// The service, the command line and what a computer without a screen
    /// needs.
    Base,
    /// The window, the editor and dictation.
    Desktop,
    /// Chromium.
    Browser,
    /// Something a newer release has. It belongs to a complete installation.
    #[serde(other)]
    Other,
}

/// Where compressed bytes lie in [`Pieces`], and their own hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub offset: u64,
    pub size: u64,
    pub sha256: Digest,
}

/// One zstd frame made with the older file as its prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Patch {
    pub from: Digest,
    #[serde(flatten)]
    pub span: Span,
}

impl FileList {
    /// Reads and checks a list. Its paths can then be joined to a folder
    /// without leaving it or meeting each other.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        #[derive(Deserialize)]
        struct Head {
            schema: u32,
        }
        let unreadable =
            |error: serde_json::Error| invalid(format!("unreadable file list: {error}"));
        let head: Head = serde_json::from_slice(bytes).map_err(unreadable)?;
        if head.schema != SCHEMA {
            return Err(invalid(format!(
                "this cagents cannot read file lists of kind {}",
                head.schema
            )));
        }
        let list: Self = serde_json::from_slice(bytes).map_err(unreadable)?;
        list.check()?;
        Ok(list)
    }

    /// The name of the folder this list's version lives in: its version and
    /// enough of the list's hash that two builds of one version differ. One
    /// with only the base part says so, since it has the same list.
    pub fn tree_name(&self, bytes: &[u8], base_only: bool) -> String {
        let hash = Digest::of(bytes).to_string();
        let suffix = if base_only { BASE_ONLY } else { "" };
        format!("{}-{}{suffix}", self.version, &hash[..HASH_IN_NAME])
    }

    fn check(&self) -> Result<()> {
        let refuse = |what: &str| Err(invalid(format!("the file list {what}")));
        if self.product != "cagents" {
            return refuse("is not for cagents");
        }
        for field in [&self.version, &self.target, &self.pieces.name] {
            if !plain_name(field) {
                return refuse("names something that cannot be a file");
            }
        }
        if self.files.is_empty() || self.files.len() > MAX_FILES {
            return refuse("has no files, or too many");
        }
        let mut folders = HashSet::new();
        let mut before: Option<&str> = None;
        let mut total = 0_u64;
        for file in &self.files {
            if !safe_path(&file.path) {
                return refuse("has an unsafe path");
            }
            if before.is_some_and(|before| before >= file.path.as_str()) {
                return refuse("is not in order");
            }
            before = Some(&file.path);
            if !matches!(file.mode, 0o644 | 0o755) {
                return refuse("has a file with unusual permissions");
            }
            total = total.saturating_add(file.size);
            let spans = std::iter::once(&file.piece).chain(file.patches.iter().map(|it| &it.span));
            for span in spans {
                if span
                    .offset
                    .checked_add(span.size)
                    .is_none_or(|end| end > self.pieces.size)
                {
                    return refuse("points outside its pieces");
                }
            }
            folders.extend(
                Path::new(&file.path)
                    .ancestors()
                    .skip(1)
                    .filter_map(Path::to_str),
            );
        }
        if total > MAX_TOTAL {
            return refuse("is for something far too large");
        }
        if self
            .files
            .iter()
            .any(|file| folders.contains(file.path.as_str()))
        {
            return refuse("has a file where it needs a folder");
        }
        Ok(())
    }
}

/// Whether `byte` may be in a [`plain_name`].
pub(crate) fn plain(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b".+-_~".contains(&byte)
}

/// The version in a [`FileList::tree_name`], or the whole name: the installers
/// name the folder after its version. This is for a folder that may be gone;
/// for one that is there, ask [`Tree::version`](crate::Tree::version).
pub fn version_in(name: &str) -> &str {
    name.strip_suffix(BASE_ONLY)
        .unwrap_or(name)
        .rsplit_once('-')
        .filter(|(_, hash)| {
            hash.len() == HASH_IN_NAME
                && hash
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
        .map_or(name, |(version, _)| version)
}

/// A single file name made of the characters releases use.
pub(crate) fn plain_name(name: &str) -> bool {
    name.len() <= MAX_FIELD
        && name.starts_with(|first: char| first.is_ascii_alphanumeric())
        && !name.contains("..")
        && name.bytes().all(plain)
}

fn safe_path(path: &str) -> bool {
    // Spelled one way only, so that sorting and comparing see equal paths as
    // equal: `Path` would quietly forgive `a//b` and `a/./b`.
    let parts = Path::new(path)
        .components()
        .map(|part| match part {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>();
    path.len() <= 1024
        && !path.bytes().any(|byte| byte.is_ascii_control())
        && parts.is_some_and(|parts| {
            parts.first().is_some_and(|first| *first != LIST_NAME) && parts.join("/") == path
        })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::{Value, json};

    pub(crate) fn sample(version: &str, files: &[(&str, &[u8])]) -> Value {
        let files: Vec<_> = files
            .iter()
            .map(|(path, bytes)| {
                json!({"path": path, "mode": 0o755, "size": bytes.len(),
                       "sha256": Digest::of(bytes), "part": "base",
                       "piece": {"offset": 0, "size": 4, "sha256": Digest::of(b"piece")}})
            })
            .collect();
        json!({"schema": 1, "product": "cagents", "version": version,
               "target": "x86_64-unknown-linux-gnu", "source_commit": "0123abc", "protocol": 332,
               "oldest_protocol": 331,
               "pieces": {"name": "cagents.pieces", "size": 10, "sha256": Digest::of(b"pieces")},
               "files": files})
    }

    fn parse(value: &Value) -> Result<FileList> {
        FileList::parse(&serde_json::to_vec(value).unwrap())
    }

    #[test]
    fn a_list_from_a_newer_release_is_read_past_what_is_new() {
        let mut value = sample("0.2.21", &[("bin/cagents", b"a"), ("bin/cagentsd", b"b")]);
        value["later"] = json!({"anything": true});
        value["files"][0]["later"] = json!(1);
        value["files"][0]["part"] = json!("phone");
        value["files"][1]["patches"] = json!([{"from": Digest::of(b"old"), "offset": 4, "size": 6, "sha256": Digest::of(b"p")}]);
        let list = parse(&value).unwrap();
        assert_eq!(list.files[0].part, Part::Other);
        assert_eq!(list.files[1].part, Part::Base);
        assert_eq!(list.files[1].patches[0].span.offset, 4);
        value["schema"] = json!(2);
        assert!(parse(&value).unwrap_err().to_string().contains("kind 2"));
    }

    #[test]
    fn a_list_cannot_name_anything_outside_its_own_folder() {
        for path in [
            "/etc/passwd",
            "../a",
            "bin/../../a",
            "",
            "bin//a",
            "bin/./a",
            "./a",
            "bin/",
            ".",
            "a\nb",
            LIST_NAME,
            ".cagents-files.json/a",
        ] {
            assert!(parse(&sample("1", &[(path, b"")])).is_err(), "{path:?}");
        }
        for version in ["", "../1", "1/2", ".1", "1..2", "a b"] {
            assert!(
                parse(&sample(version, &[("a", b"")])).is_err(),
                "{version:?}"
            );
        }
    }

    #[test]
    fn files_that_would_meet_are_refused() {
        let refused = |files: &[(&str, &[u8])]| parse(&sample("1", files)).is_err();
        assert!(refused(&[("a", b""), ("a", b"")]));
        assert!(refused(&[("b", b""), ("a", b"")]));
        assert!(refused(&[("a", b""), ("a-b", b""), ("a/b", b"")]));
        assert!(refused(&[]));
        assert!(!refused(&[("a", b""), ("a-b", b""), ("ab/b", b"")]));
    }

    #[test]
    fn modes_sizes_and_spans_are_checked() {
        let good = sample("1", &[("a", b"")]);
        for (pointer, value) in [
            ("/files/0/mode", json!(0o4755)),
            ("/files/0/mode", json!(0o777)),
            ("/files/0/size", json!(MAX_TOTAL + 1)),
            ("/files/0/piece/offset", json!(7)),
            ("/files/0/piece/offset", json!(u64::MAX)),
            ("/files/0/sha256", json!("AB")),
            ("/product", json!("other")),
        ] {
            let mut bad = good.clone();
            *bad.pointer_mut(pointer).unwrap() = value;
            assert!(parse(&bad).is_err(), "{pointer}");
        }
        parse(&good).unwrap();
    }

    #[test]
    fn two_builds_of_one_version_get_different_folders() {
        let one = serde_json::to_vec(&sample("0.2.21", &[("a", b"1")])).unwrap();
        let two = serde_json::to_vec(&sample("0.2.21", &[("a", b"2")])).unwrap();
        let name = |bytes: &[u8]| FileList::parse(bytes).unwrap().tree_name(bytes, false);
        assert_ne!(name(&one), name(&two));
        assert!(name(&one).starts_with("0.2.21-"));
        assert_eq!(name(&one).len(), "0.2.21-".len() + 12);
        assert!(plain_name(&name(&one)));
    }
}
