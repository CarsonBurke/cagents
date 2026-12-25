//! Reading a release from where it is published: ordinary web downloads, or
//! a folder with the same layout for rehearsing one.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use ureq::{
    Agent, Body,
    http::{Response, StatusCode, header},
    tls::{RootCerts, TlsConfig},
};

const CONNECT: Duration = Duration::from_secs(30);
/// Notices a connection that has died, and lets a slow one finish.
const SILENCE: Duration = Duration::from_secs(60);
/// A repository that was renamed sends everybody to its new address first,
/// and that one to the release.
const HOPS: usize = 5;

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    /// The server has no such file.
    #[error("{0} is not there")]
    Missing(String),
    /// The server is there and says no, perhaps only for now.
    #[error("the server answered {status}")]
    Refused {
        status: u16,
        retry_after: Option<Duration>,
    },
    /// No connection, or one that broke.
    #[error("{0}")]
    Offline(String),
    #[error("{0}")]
    Unexpected(String),
}

impl FetchError {
    /// Whether the same request may work later.
    pub(crate) fn may_pass(&self) -> bool {
        match self {
            Self::Offline(_) => true,
            Self::Refused { status, .. } => matches!(status, 408 | 425 | 429 | 500..=599),
            Self::Missing(_) | Self::Unexpected(_) => false,
        }
    }
}

type Result<T> = std::result::Result<T, FetchError>;

/// Where releases are read from. `path` is relative to the feed, such as
/// `download/v0.2.21/cagents.pieces`.
pub trait Fetch {
    /// The version of the newest release, which carries `file`, or `None`
    /// before the first one.
    fn latest(&self, file: &str) -> Result<Option<String>>;

    /// A small file, whole.
    fn small(&self, path: &str, limit: u64) -> Result<Vec<u8>>;

    /// The bytes of a file from `start` up to, not including, `end`.
    fn range(&self, path: &str, start: u64, end: u64) -> Result<Box<dyn Read + '_>>;
}

/// A feed on the web, laid out as GitHub's releases are.
pub struct Web {
    base: String,
    usual: Agent,
    system: Agent,
    /// Set once this network has turned out to need the system's certificates.
    use_system: AtomicBool,
}

impl Web {
    pub fn new(base: &str, version: &str) -> Self {
        let agent = |roots: RootCerts| -> Agent {
            Agent::config_builder()
                .https_only(true)
                .http_status_as_error(false)
                .timeout_connect(Some(CONNECT))
                .timeout_recv_response(Some(SILENCE))
                .timeout_per_read(Some(SILENCE))
                .user_agent(format!("cagents/{version}"))
                .tls_config(TlsConfig::builder().root_certs(roots).build())
                .build()
                .into()
        };
        Self {
            base: base.trim_end_matches('/').to_owned(),
            usual: agent(RootCerts::WebPki),
            system: agent(RootCerts::PlatformVerifier),
            use_system: AtomicBool::new(false),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{path}", self.base)
    }

    fn get(&self, url: &str, range: Option<(u64, u64)>, follow: bool) -> Result<Response<Body>> {
        let send = |agent: &Agent| {
            let mut request = agent.get(url);
            if let Some((start, end)) = range {
                request = request.header(header::RANGE, format!("bytes={start}-{}", end - 1));
            }
            if !follow {
                request = request.config().max_redirects(0).build();
            }
            request.call()
        };
        let answer = if self.use_system.load(Ordering::Relaxed) {
            send(&self.system)
        } else {
            match send(&self.usual) {
                Err(error) if untrusted(&error) => {
                    let answer = send(&self.system);
                    if answer.is_ok() {
                        self.use_system.store(true, Ordering::Relaxed);
                    }
                    answer
                }
                answer => answer,
            }
        };
        let response = answer.map_err(|error| FetchError::Offline(error.to_string()))?;
        let status = response.status();
        if status.is_success() || (!follow && status.is_redirection()) {
            return Ok(response);
        }
        if matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE) {
            return Err(FetchError::Missing(url.to_owned()));
        }
        Err(FetchError::Refused {
            status: status.as_u16(),
            retry_after: text(&response, header::RETRY_AFTER)
                .and_then(|seconds| seconds.trim().parse().ok())
                .map(Duration::from_secs),
        })
    }
}

/// Whether the connection failed because of the server's certificate, as far
/// as that can be told: the handshake reports it as unusable data.
fn untrusted(error: &ureq::Error) -> bool {
    match error {
        ureq::Error::Rustls(_) => true,
        ureq::Error::Io(error) => error.kind() == io::ErrorKind::InvalidData,
        _ => false,
    }
}

/// The version in the address of a release's file.
fn version_in(address: &str) -> Option<&str> {
    let (_, rest) = address.split_once("/releases/download/v")?;
    rest.split_once('/').map(|(version, _)| version)
}

/// Whether an answer is the part of the file from `start` on, and not the
/// whole file from its beginning.
fn starts_at<T>(response: &Response<T>, start: u64) -> bool {
    let begins = format!("bytes {start}-");
    response.status() == StatusCode::PARTIAL_CONTENT
        && text(response, header::CONTENT_RANGE).is_some_and(|it| it.starts_with(&begins))
}

fn text<T>(response: &Response<T>, name: header::HeaderName) -> Option<&str> {
    response.headers().get(name)?.to_str().ok()
}

impl Fetch for Web {
    fn latest(&self, file: &str) -> Result<Option<String>> {
        // The answer is only the address of the newest release's own copy, so
        // a routine look costs one request without a body.
        let mut url = self.url(&format!("latest/download/{file}"));
        for _ in 0..HOPS {
            let response = match self.get(&url, None, false) {
                Err(FetchError::Missing(_)) => return Ok(None),
                answer => answer?,
            };
            let Some(address) = text(&response, header::LOCATION) else {
                break;
            };
            if let Some(version) = version_in(address) {
                return Ok(Some(version.to_owned()));
            }
            if !address.starts_with("https://") {
                break;
            }
            url = address.to_owned();
        }
        Err(FetchError::Unexpected(
            "the answer did not come from the release server".into(),
        ))
    }

    fn small(&self, path: &str, limit: u64) -> Result<Vec<u8>> {
        let answer = self.get(&self.url(path), None, true)?;
        let body = answer.into_body().into_reader();
        read_whole(body, path, limit)
    }

    fn range(&self, path: &str, start: u64, end: u64) -> Result<Box<dyn Read + '_>> {
        let response = self.get(&self.url(path), Some((start, end)), true)?;
        if !starts_at(&response, start) {
            return Err(FetchError::Unexpected(
                "the server did not send the part that was asked for".into(),
            ));
        }
        Ok(Box::new(
            response.into_body().into_reader().take(end - start),
        ))
    }
}

/// A folder with the feed's layout, for rehearsing a release.
pub struct Folder {
    root: PathBuf,
}

impl Folder {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn open(&self, path: &str) -> Result<File> {
        File::open(self.root.join(path)).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => FetchError::Missing(path.to_owned()),
            _ => FetchError::Unexpected(format!("{path}: {error}")),
        })
    }
}

impl Fetch for Folder {
    fn latest(&self, file: &str) -> Result<Option<String>> {
        #[derive(serde::Deserialize)]
        struct Announced {
            version: String,
        }
        match self.small(&format!("latest/download/{file}"), 4 << 20) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(|it: Announced| Some(it.version))
                .map_err(|error| FetchError::Unexpected(format!("{file}: {error}"))),
            Err(FetchError::Missing(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn small(&self, path: &str, limit: u64) -> Result<Vec<u8>> {
        read_whole(self.open(path)?, path, limit)
    }

    fn range(&self, path: &str, start: u64, end: u64) -> Result<Box<dyn Read + '_>> {
        let mut file = self.open(path)?;
        file.seek(SeekFrom::Start(start))
            .map_err(|error| FetchError::Unexpected(format!("{path}: {error}")))?;
        Ok(Box::new(file.take(end - start)))
    }
}

fn read_whole(reader: impl Read, path: &str, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| FetchError::Offline(error.to_string()))?;
    if bytes.len() as u64 > limit {
        return Err(FetchError::Unexpected(format!("{path} is too large")));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn the_newest_version_is_in_the_address_it_leads_to() {
        let address = "https://example.com/o/r/releases/download/v0.2.21/release-metadata-2.json";
        assert_eq!(version_in(address), Some("0.2.21"));
        assert_eq!(version_in("https://example.com/sign-in"), None);
    }

    #[test]
    fn a_whole_file_is_not_taken_for_a_part() {
        let answer = |status: u16, range: Option<&str>| {
            let mut answer = Response::builder().status(status);
            if let Some(range) = range {
                answer = answer.header(header::CONTENT_RANGE, range);
            }
            starts_at(&answer.body(()).unwrap(), 5)
        };
        assert!(answer(206, Some("bytes 5-9/20")));
        assert!(!answer(200, None));
        assert!(!answer(206, None));
        assert!(!answer(206, Some("bytes 0-9/20")));
        assert!(!answer(206, Some("bytes 50-59/200")));
    }

    #[test]
    fn a_folder_is_a_feed() {
        let folder = tempfile::tempdir().unwrap();
        let feed = Folder::new(folder.path().to_owned());
        assert_eq!(feed.latest("m.json").unwrap(), None);
        fs::create_dir_all(folder.path().join("latest/download")).unwrap();
        fs::write(
            folder.path().join("latest/download/m.json"),
            r#"{"version":"0.2.21","more":1}"#,
        )
        .unwrap();
        assert_eq!(feed.latest("m.json").unwrap().unwrap(), "0.2.21");
        fs::write(folder.path().join("pieces"), "0123456789").unwrap();
        let mut part = String::new();
        let mut range = feed.range("pieces", 3, 7).unwrap();
        range.read_to_string(&mut part).unwrap();
        assert_eq!(part, "3456");
        assert!(feed.small("pieces", 9).is_err());
        assert!(matches!(feed.small("x", 9), Err(FetchError::Missing(_))));
    }

    #[test]
    fn only_what_may_pass_is_worth_another_request() {
        let refused = |status| FetchError::Refused {
            status,
            retry_after: None,
        };
        assert!(refused(503).may_pass() && refused(429).may_pass());
        assert!(!refused(403).may_pass());
        assert!(FetchError::Offline(String::new()).may_pass());
        assert!(!FetchError::Missing(String::new()).may_pass());
    }
}
