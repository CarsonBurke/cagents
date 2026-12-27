//! Where releases are published, and how an installed build reads them.
//!
//! Each release carries its signed metadata, `release-metadata-2.json` and its
//! signature. The latest one is read through github.com's public download
//! redirect (`releases/latest/download/…`), and assets from
//! `releases/download/v…/…`. Those are ordinary web downloads, so a check costs
//! no GitHub API quota and needs no sign-in. Trust comes from the signature
//! alone: the metadata names the SHA-256 of every file the updater downloads,
//! including the installer.
//!
//! Releases belong to trust generations, each with its own metadata name. A
//! build reads its own generation's name. A new generation begins when the
//! keys change in a way older builds could not follow, such as dropping a key
//! they rely on. Its first release is signed by a key every release of the
//! previous generation trusts, and every later release keeps that first
//! release's metadata under each older name. Builds of an older generation are
//! offered that release, which they can verify, and from it reach the rest.
//! Generation 1, up to 0.2.3, reads `release-metadata.json` and accepts one
//! signature; 0.2.4 begins generation 2.
use super::*;
use crate::install::signature::{self, Purpose};
use std::{collections::BTreeMap, os::unix::net::UnixStream};

pub(super) struct VerifiedAssets {
    pub installer: File,
    pub archive: File,
    pub checksums: File,
}

pub(super) const PUBLIC_FEED: &str = "https://github.com/CarsonBurke/cagents/releases";
/// This build's trust generation. `scripts/publish-release` reads it from
/// this line; a new generation adds its names to `GENERATIONS`.
const GENERATION: usize = 2;
/// The metadata and signature names of each generation, oldest first.
const GENERATIONS: [(&str, &str); GENERATION] = [
    ("release-metadata.json", "release-metadata.json.sig"),
    ("release-metadata-2.json", "release-metadata-2.json.sig"),
];
/// The one address of the newest nightly's name.
const NIGHTLY: &str = "download/nightly/cagents-nightly.json";
const NIGHTLY_LIMIT: u64 = 4 << 10;
const SCHEMA: u32 = 2;
const PRODUCT: &str = "cagents";
#[derive(Clone, Copy)]
struct Platform {
    target: &'static str,
    installer: &'static str,
    checksums: &'static str,
}

const APPLE_SILICON: Platform = Platform {
    target: "aarch64-apple-darwin",
    installer: "install-macos.sh",
    checksums: "SHA256SUMS-macos",
};
#[cfg(not(target_os = "macos"))]
const NATIVE: Platform = Platform {
    target: "x86_64-unknown-linux-gnu",
    installer: "install.sh",
    checksums: "SHA256SUMS",
};
#[cfg(target_os = "macos")]
const NATIVE: Platform = APPLE_SILICON;

#[cfg(test)]
const TARGET: &str = NATIVE.target;
#[cfg(test)]
const INSTALLER: &str = NATIVE.installer;
#[cfg(test)]
const CHECKSUMS: &str = NATIVE.checksums;
/// A private feed for rehearsing updates: an `https://` URL or `file://`
/// directory with the public layout. Only development and rehearsal builds
/// read it, so the environment cannot redirect a published build's updates.
const FEED_OVERRIDE: &str = "CAGENTS_UPDATE_FEED";

pub(super) struct Feed {
    base: String,
    local: bool,
    keys: Vec<signature::TrustedKey>,
}

/// Where this build's updates come from and whose signatures it trusts, for
/// the service, which reads the feed in its own way.
pub struct Source {
    /// An `https://` address or a `file:///` folder with the public layout.
    pub base: String,
    /// The name of the signed metadata this build reads.
    pub metadata: &'static str,
    pub repository: &'static str,
    pub target: &'static str,
    pub keys: Vec<signature::TrustedKey>,
}

/// # Errors
///
/// Why this build cannot update itself, as a sentence for a person.
pub fn source() -> Result<Source, String> {
    Ok(Source {
        keys: trusted_keys()?,
        base: base()?,
        metadata: GENERATIONS[GENERATION - 1].0,
        repository: REPOSITORY,
        target: NATIVE.target,
    })
}

fn trusted_keys() -> Result<Vec<signature::TrustedKey>, String> {
    let keys = signature::trusted_keys().map_err(|error| error.to_string())?;
    if keys.is_empty() {
        return Err("This build cannot verify releases, so it does not offer updates.".into());
    }
    Ok(keys)
}

fn base() -> Result<String, String> {
    let base = match std::env::var(FEED_OVERRIDE) {
        Ok(base) if cfg!(feature = "development") || signature::rehearsal_build() => base,
        _ => PUBLIC_FEED.to_owned(),
    };
    let base = base.trim_end_matches('/');
    if base.starts_with("file:///") || base.starts_with("https://") {
        Ok(base.to_owned())
    } else {
        Err(format!(
            "{FEED_OVERRIDE} must be an https:// or file:/// URL."
        ))
    }
}

#[derive(Deserialize)]
struct Metadata {
    schema_version: u32,
    repository: String,
    version: String,
    protocol: Option<u16>,
    #[serde(default)]
    notes: String,
    assets: BTreeMap<String, AssetDigest>,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct AssetDigest {
    size: u64,
    sha256: String,
}

#[derive(Deserialize)]
struct Target {
    target: String,
    products: BTreeMap<String, Product>,
}

#[derive(Deserialize)]
struct Product {
    archive: String,
    #[serde(default)]
    installer: Option<String>,
    checksums: String,
}

impl Feed {
    /// The feed this build reads, or why it cannot update itself: a plain
    /// sentence for the About page rather than a failure to retry.
    pub(super) fn configured() -> Result<Self, String> {
        let keys = trusted_keys()?;
        if !curl_available() {
            return Err("Install curl to receive updates.".into());
        }
        let base = base()?;
        let local = base.starts_with("file:///");
        Ok(Self { base, local, keys })
    }

    /// The newest published release, verified, when `newer` says it is an
    /// update. Its version is read before anything else, so a routine check
    /// that finds nothing new makes one small request, and a release from
    /// before signed metadata reads as nothing new rather than a failure.
    pub(super) fn latest(
        &self,
        newer: impl FnOnce(&str) -> Result<bool, UpdateError>,
        cancellation: &CancellationToken,
    ) -> Result<Option<Release>, UpdateError> {
        let (metadata, _) = self
            .fetch_metadata("latest/download", cancellation)?
            .ok_or(UpdateError::NoPublishedRelease)?;
        #[derive(Deserialize)]
        struct Announced {
            version: String,
        }
        let announced: Announced = serde_json::from_slice(&metadata)?;
        if !newer(&announced.version)? {
            return Ok(None);
        }
        // The tagged copy, so a release published between two requests
        // cannot pair one release's metadata with another's signature.
        self.release(&announced.version, cancellation).map(Some)
    }

    /// The version of the nightly offered to those who want them, if there is
    /// one and it was not withheld. As with the latest release, nobody signs
    /// which one it is, only the release itself.
    pub(super) fn nightly(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, UpdateError> {
        #[derive(Deserialize)]
        struct Named {
            version: String,
            #[serde(default)]
            withheld: Option<String>,
        }
        let named = match self.fetch(
            NIGHTLY,
            "checking for a nightly version",
            NIGHTLY_LIMIT,
            Duration::from_secs(60),
            cancellation,
        ) {
            Ok(file) => read_all(file)?,
            Err(UpdateError::ReleaseAssetMissing(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        match serde_json::from_slice(&named) {
            Ok(Named { version, withheld })
                if stable_version(&version).is_ok()
                    && withheld
                        .as_deref()
                        .is_none_or(|it| stable_version(it).is_ok()) =>
            {
                Ok(Some(version).filter(|version| withheld.as_ref() != Some(version)))
            }
            _ => {
                tracing::warn!("ignored a name of the newest nightly that is no version");
                Ok(None)
            }
        }
    }

    /// The release tagged `v{version}`, verified.
    pub(super) fn release(
        &self,
        version: &str,
        cancellation: &CancellationToken,
    ) -> Result<Release, UpdateError> {
        self.release_for(version, NATIVE, None, cancellation)
    }

    pub(super) fn macos_for_protocol(
        &self,
        version: &str,
        protocol: u16,
        cancellation: &CancellationToken,
    ) -> Result<Release, UpdateError> {
        self.release_for(version, APPLE_SILICON, Some(protocol), cancellation)
    }

    fn release_for(
        &self,
        version: &str,
        platform: Platform,
        required_protocol: Option<u16>,
        cancellation: &CancellationToken,
    ) -> Result<Release, UpdateError> {
        let directory = format!("download/v{version}");
        let (metadata, signature) = self
            .fetch_metadata(&directory, cancellation)?
            .ok_or_else(|| UpdateError::Unpublished(version.to_owned()))?;
        let signature = match self.fetch(
            &format!("{directory}/{signature}"),
            "reading the release's signature",
            SMALL_ASSET_LIMIT,
            Duration::from_secs(60),
            cancellation,
        ) {
            Ok(file) => read_all(file)?,
            // Its metadata was just read from the same place, so a missing
            // signature is a release published without one.
            Err(UpdateError::ReleaseAssetMissing(_)) => {
                return Err(invalid(format!(
                    "cagents {version} is not signed, so this build will not install it."
                )));
            }
            Err(error) => return Err(error),
        };
        let signature = String::from_utf8(signature)
            .map_err(|_| invalid("the release signature is malformed"))?;
        signature::verify(Purpose::Release, &metadata, &signature, &self.keys)?;
        let release = self.parse_for(&metadata, platform, required_protocol)?;
        if release.version != version {
            return Err(UpdateError::OtherVersion);
        }
        Ok(release)
    }

    /// The metadata in `directory`, and the name of the signature that goes
    /// with it: this generation's, or what a release of an older generation
    /// carries instead.
    fn fetch_metadata(
        &self,
        directory: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<(Vec<u8>, &'static str)>, UpdateError> {
        Self::fetch_metadata_with(directory, |path| {
            self.fetch(
                path,
                "checking for a new release",
                METADATA_LIMIT,
                Duration::from_secs(60),
                cancellation,
            )
        })
    }

    fn fetch_metadata_with(
        directory: &str,
        mut fetch: impl FnMut(&str) -> Result<File, UpdateError>,
    ) -> Result<Option<(Vec<u8>, &'static str)>, UpdateError> {
        for (metadata, signature) in GENERATIONS.into_iter().rev() {
            match fetch(&format!("{directory}/{metadata}")) {
                Ok(file) => return Ok(Some((read_all(file)?, signature))),
                Err(UpdateError::ReleaseAssetMissing(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    #[cfg(test)]
    fn parse(&self, bytes: &[u8]) -> Result<Release, UpdateError> {
        self.parse_for(bytes, NATIVE, None)
    }

    fn parse_for(
        &self,
        bytes: &[u8],
        platform: Platform,
        required_protocol: Option<u16>,
    ) -> Result<Release, UpdateError> {
        let metadata: Metadata = serde_json::from_slice(bytes)?;
        if metadata.schema_version != SCHEMA {
            return Err(invalid(format!(
                "release metadata schema {} is not one this build reads",
                metadata.schema_version
            )));
        }
        if metadata.repository != REPOSITORY {
            return Err(invalid("release metadata names another repository"));
        }
        let version = metadata.version;
        stable_version(&version)?;
        if let Some(expected) = required_protocol
            && metadata.protocol != Some(expected)
        {
            let actual = metadata.protocol.map_or_else(
                || "no background service protocol".to_owned(),
                |n| format!("background service protocol {n}"),
            );
            return Err(invalid(format!(
                "The signed release for cagents {version} declares {actual}; this computer needs protocol {expected}"
            )));
        }
        let Platform {
            target,
            installer,
            checksums,
        } = platform;
        let product = metadata
            .targets
            .iter()
            .find(|entry| entry.target == target)
            .and_then(|target| target.products.get(PRODUCT))
            .ok_or_else(|| invalid(format!("the release has no {target} build")))?;
        let archive_name = format!("{PRODUCT}-{version}-{target}.tar.gz");
        if product.archive != archive_name
            || product.installer.as_deref() != Some(installer)
            || product.checksums != checksums
        {
            return Err(invalid("release metadata names unexpected files"));
        }
        let asset = |name: &str, limit: u64| -> Result<Asset, UpdateError> {
            let digest = metadata
                .assets
                .get(name)
                .ok_or_else(|| invalid(format!("release metadata lacks {name}")))?;
            if digest.size == 0 || digest.size > limit {
                return Err(invalid(format!("release asset {name} has an invalid size")));
            }
            Ok(Asset {
                name: name.to_owned(),
                size: digest.size,
                sha256: parse_digest(&digest.sha256)?,
            })
        };
        Ok(Release {
            url: if self.base == PUBLIC_FEED {
                format!("{PUBLIC_FEED}/tag/v{version}")
            } else {
                format!("{}/download/v{version}", self.base)
            },
            notes: metadata.notes,
            metadata: Sha256::digest(bytes).into(),
            required_protocol,
            archive: asset(&archive_name, ARCHIVE_LIMIT)?,
            checksums: asset(checksums, SMALL_ASSET_LIMIT)?,
            installer: asset(installer, SMALL_ASSET_LIMIT)?,
            nightly: false,
            version,
        })
    }

    /// Download one exact release and check that its installer and the signed
    /// metadata agree on the archive before returning any installation input.
    pub(super) fn verified_assets(
        &self,
        release: &Release,
        cancellation: &CancellationToken,
    ) -> Result<VerifiedAssets, UpdateError> {
        let mut checksums = self.download(release, &release.checksums, cancellation)?;
        let mut manifest = String::new();
        checksums.read_to_string(&mut manifest)?;
        checksums.seek(SeekFrom::Start(0))?;
        if checksum_for(&manifest, &release.archive.name)? != release.archive.sha256
            || checksum_for(&manifest, &release.installer.name)? != release.installer.sha256
        {
            return Err(invalid(
                "the release's checksum file disagrees with its signed metadata",
            ));
        }
        Ok(VerifiedAssets {
            installer: self.download(release, &release.installer, cancellation)?,
            archive: self.download(release, &release.archive, cancellation)?,
            checksums,
        })
    }

    /// One of `release`'s assets, sealed, after its size and SHA-256 match
    /// what the signed metadata says.
    pub(super) fn download(
        &self,
        release: &Release,
        asset: &Asset,
        cancellation: &CancellationToken,
    ) -> Result<File, UpdateError> {
        let path = format!("download/v{}/{}", release.version, asset.name);
        let operation = "downloading the release";
        let mut file = keep_receiving(
            asset.size,
            download_time(asset.size),
            RECONNECT,
            cancellation,
            |received, timeout, file| {
                self.fetch_into(
                    &mut self.request(&path, asset.size, received),
                    &path,
                    operation,
                    asset.size - received,
                    timeout,
                    cancellation,
                    file,
                )
            },
        )?;
        if file.metadata()?.len() != asset.size {
            return Err(invalid(format!("download size differs for {}", asset.name)));
        }
        verify_digest(&mut file, &asset.sha256)?;
        Ok(file)
    }

    fn fetch(
        &self,
        path: &str,
        operation: &'static str,
        limit: u64,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<File, UpdateError> {
        self.fetch_command(
            &mut self.request(path, limit, 0),
            path,
            operation,
            limit,
            timeout,
            cancellation,
        )
    }

    /// Asks for `path`, of at most `limit` bytes, without its first `received`.
    fn request(&self, path: &str, limit: u64, received: u64) -> Command {
        let mut command = Command::new("curl");
        // `--disable` must come first: it keeps a ~/.curlrc out of the request.
        command
            .args([
                "--disable",
                "--silent",
                "--fail",
                "--write-out",
                "%{stderr}%{http_code}",
                "--location",
                "--max-redirs",
                "10",
                "--proto",
                if self.local { "=file" } else { "=https" },
                "--proto-redir",
                "=https",
                "--connect-timeout",
                "30",
                // Under a kilobyte a second for two minutes: stalled, whatever
                // time the download has left.
                "--speed-limit",
                "1024",
                "--speed-time",
                "120",
                "--user-agent",
                "cagents-updater",
                "--max-filesize",
            ])
            .arg(limit.to_string());
        if received > 0 {
            command.arg("--continue-at").arg(received.to_string());
        }
        command
            .arg("--")
            .arg(format!("{}/{path}", self.base))
            .env_remove("CURL_HOME");
        command
    }

    fn fetch_command(
        &self,
        command: &mut Command,
        path: &str,
        operation: &'static str,
        limit: u64,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<File, UpdateError> {
        let file = anonymous_file()?;
        self.fetch_into(command, path, operation, limit, timeout, cancellation, file)
    }

    #[allow(clippy::too_many_arguments)]
    fn fetch_into(
        &self,
        command: &mut Command,
        path: &str,
        operation: &'static str,
        limit: u64,
        timeout: Duration,
        cancellation: &CancellationToken,
        file: File,
    ) -> Result<File, UpdateError> {
        // Curl remains silent except for its three-digit write-out. Keep it
        // off the streamed body, and bound the read after the child exits.
        let (read_status, write_status) = UnixStream::pair()?;
        read_status.set_nonblocking(true)?;
        let outcome = bounded_command_into(
            command,
            operation,
            limit,
            timeout,
            cancellation,
            Stdio::from(OwnedFd::from(write_status)),
            file,
        );
        // Command retains its stderr descriptor for possible reuse.
        command.stderr(Stdio::null());
        let Err(UpdateError::Exited { status, .. }) = outcome else {
            return outcome;
        };
        let http_status = (status.code() == Some(22))
            .then(|| read_http_status(read_status))
            .flatten();
        if self.local && status.code() == Some(37) {
            let absent = url::Url::parse(&format!("{}/{path}", self.base))
                .ok()
                .and_then(|url| url.to_file_path().ok())
                .is_some_and(|file| {
                    fs::metadata(file).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
                });
            return Err(if absent {
                UpdateError::ReleaseAssetMissing(path.to_owned())
            } else {
                invalid(format!("The local release asset {path} could not be read."))
            });
        }
        if !self.local && http_status == Some(404) {
            return Err(UpdateError::ReleaseAssetMissing(path.to_owned()));
        }
        let host = url::Url::parse(&self.base)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .filter(|host| !host.is_empty())
            .unwrap_or_else(|| "the release server".into());
        Err(curl_failure(operation, status, http_status, &host))
    }
}

/// How long a download goes on without a single byte, as while Wi-Fi changes
/// networks, before it is given up.
const OFFLINE: Duration = Duration::from_secs(2 * 60);
const RECONNECT: Duration = Duration::from_secs(5);

/// Receives `size` bytes with as many calls to `fetch` as it takes, waiting
/// `pause` after a lost connection. Each is told how much is here already, the
/// time left, and the file to add the rest to.
fn keep_receiving(
    size: u64,
    timeout: Duration,
    pause: Duration,
    cancellation: &CancellationToken,
    mut fetch: impl FnMut(u64, Duration, File) -> Result<File, UpdateError>,
) -> Result<File, UpdateError> {
    let started = Instant::now();
    let file = anonymous_file()?;
    let mut received = 0;
    let mut moved = started;
    loop {
        let left = timeout.saturating_sub(started.elapsed());
        // A duplicate shares its position, so the next bytes follow these.
        let error = match fetch(received, left, file.try_clone()?) {
            Ok(whole) => return Ok(whole),
            Err(error @ (UpdateError::Disconnected(_) | UpdateError::Timeout(_))) => error,
            Err(error) => return Err(error),
        };
        let now = file.metadata()?.len();
        if now > received {
            received = now;
            moved = Instant::now();
        }
        if received >= size {
            // The connection broke after the last byte.
            let mut whole = seal_file(file)?;
            whole.seek(SeekFrom::Start(0))?;
            return Ok(whole);
        }
        if moved.elapsed() >= OFFLINE || started.elapsed() >= timeout {
            return Err(error);
        }
        let again = Instant::now() + pause;
        while Instant::now() < again {
            if cancellation.cancelled() {
                return Err(UpdateError::Cancelled);
            }
            thread::sleep(Duration::from_millis(100).min(pause));
        }
    }
}

fn read_http_status(status: UnixStream) -> Option<u16> {
    let mut response = Vec::new();
    match status.take(4).read_to_end(&mut response) {
        Ok(_) => {}
        // The curl process has exited. A concurrent fork could still hold
        // a close-on-exec copy of its descriptor without writing to it.
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(_) => return None,
    }
    if response.len() != 3 || !response.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(&response).ok()?.parse().ok()
}

/// curl's failures, in words for the person checking for an update.
fn curl_failure(
    operation: &'static str,
    status: std::process::ExitStatus,
    http_status: Option<u16>,
    host: &str,
) -> UpdateError {
    match (status.code(), http_status) {
        (Some(5..=7), _) => UpdateError::Disconnected(format!(
            "{host} is unreachable. Check your network connection."
        )),
        (Some(22), Some(code)) => {
            invalid(format!("{host} returned HTTP {code} while {operation}."))
        }
        (Some(28), _) => UpdateError::Timeout(operation),
        (Some(35), _) => UpdateError::Disconnected(format!(
            "A secure connection to {host} could not be established."
        )),
        (Some(51 | 53 | 54 | 58 | 59 | 60 | 77 | 80 | 83 | 90 | 91), _) => invalid(format!(
            "A secure connection to {host} could not be established."
        )),
        (Some(18 | 52 | 55 | 56 | 92), _) => {
            UpdateError::Disconnected(format!("The connection to {host} broke off. Try again."))
        }
        (Some(63), _) => invalid(format!("{operation} exceeds its size limit")),
        _ => UpdateError::Exited { operation, status },
    }
}

fn read_all(mut file: File) -> Result<Vec<u8>, UpdateError> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(super) fn parse_digest(text: &str) -> Result<[u8; 32], UpdateError> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return Err(invalid("invalid SHA-256 digest"));
    }
    let mut digest = [0u8; 32];
    for (index, pair) in bytes.chunks_exact(2).enumerate() {
        let high = (pair[0] as char).to_digit(16);
        let low = (pair[1] as char).to_digit(16);
        let (Some(high), Some(low)) = (high, low) else {
            return Err(invalid("invalid SHA-256 digest"));
        };
        digest[index] = ((high << 4) | low) as u8;
    }
    Ok(digest)
}

fn curl_available() -> bool {
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|directory| {
            fs::metadata(directory.join("curl"))
                .is_ok_and(|metadata| metadata.is_file() && metadata.mode() & 0o111 != 0)
        })
    })
}

/// How long a release asset of `size` bytes may take to download: a
/// quarter hour, or longer for an asset that takes longer than that at
/// half a megabit per second. A release that carries the browser runtime
/// is a few hundred megabytes, and a slow connection must still finish it;
/// a stalled one is ended by curl's own low-speed limit long before this.
fn download_time(size: u64) -> Duration {
    const SLOWEST: u64 = 64 * 1024;
    Duration::from_secs((15 * 60).max(size.div_ceil(SLOWEST)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::digest::sha256_hex;

    #[test]
    fn other_computers_are_told_the_platform_that_releases_are_named_for() {
        assert_eq!(NATIVE.target, crate::install::network::TARGET);
    }

    #[test]
    fn a_large_release_gets_time_for_a_slow_connection() {
        assert_eq!(download_time(40 << 20), Duration::from_secs(15 * 60));
        // 256 MiB at 64 KiB/s.
        assert_eq!(download_time(256 << 20), Duration::from_secs(4096));
        assert_eq!(
            download_time(ARCHIVE_LIMIT),
            Duration::from_secs(ARCHIVE_LIMIT / (64 * 1024))
        );
    }
    /// This build's own generation's names.
    const METADATA: &str = GENERATIONS[GENERATION - 1].0;
    const SIGNATURE: &str = GENERATIONS[GENERATION - 1].1;

    /// The release scripts publish generation G's metadata as
    /// `release-metadata.json` for 1 and `release-metadata-G.json` after; a
    /// build that spelled its own name otherwise would never find it.
    #[test]
    fn each_generation_reads_the_name_the_release_scripts_publish() {
        for (index, (metadata, signature)) in GENERATIONS.into_iter().enumerate() {
            let expected = match index + 1 {
                1 => "release-metadata.json".to_owned(),
                generation => format!("release-metadata-{generation}.json"),
            };
            assert_eq!(metadata, expected);
            assert_eq!(signature, format!("{expected}.sig"));
        }
    }

    fn feed() -> Feed {
        Feed {
            base: PUBLIC_FEED.into(),
            local: false,
            keys: Vec::new(),
        }
    }

    /// Metadata as a release carrying both platforms publishes it.
    fn metadata(version: &str) -> serde_json::Value {
        let digest = |size: u64| serde_json::json!({ "size": size, "sha256": "ab".repeat(32) });
        let platforms = [
            ("x86_64-unknown-linux-gnu", "install.sh", "SHA256SUMS"),
            (
                "aarch64-apple-darwin",
                "install-macos.sh",
                "SHA256SUMS-macos",
            ),
        ];
        let mut assets = serde_json::Map::new();
        let mut targets = Vec::new();
        for (target, installer, checksums) in platforms {
            let archive = format!("cagents-{version}-{target}.tar.gz");
            assets.insert(archive.clone(), digest(100));
            assets.insert(checksums.into(), digest(200));
            assets.insert(installer.into(), digest(300));
            targets.push(serde_json::json!({
                "target": target,
                "products": {
                    "cagents": { "archive": archive, "installer": installer, "checksums": checksums }
                }
            }));
        }
        serde_json::json!({
            "schema_version": 2,
            "repository": "CarsonBurke/cagents",
            "version": version,
            "source_commit": "0".repeat(40),
            "protocol": 195,
            "notes": "- Updates install with one click",
            "assets": assets,
            "targets": targets,
        })
    }

    /// The metadata entry of the platform this build updates.
    fn this_target(value: &mut serde_json::Value) -> &mut serde_json::Value {
        value["targets"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|target| target["target"] == TARGET)
            .unwrap()
    }

    fn parse(value: &serde_json::Value) -> Result<Release, UpdateError> {
        feed().parse(&serde_json::to_vec(value).unwrap())
    }

    #[test]
    fn signed_metadata_names_every_file_the_update_downloads() {
        let release = parse(&metadata("0.2.0")).unwrap();
        assert_eq!(release.version, "0.2.0");
        assert_eq!(release.url, format!("{PUBLIC_FEED}/tag/v0.2.0"));
        assert_eq!(release.notes, "- Updates install with one click");
        assert_eq!(
            release.archive.name,
            format!("cagents-0.2.0-{TARGET}.tar.gz")
        );
        assert_eq!(release.installer.name, INSTALLER);
        assert_eq!(release.checksums.name, CHECKSUMS);
        assert_eq!(release.archive.size, 100);
        assert_eq!(release.installer.size, 300);
        assert_eq!(release.checksums.sha256, [0xab; 32]);
    }

    #[test]
    fn apple_silicon_device_release_requires_the_signed_desktop_protocol_and_mac_assets() {
        let parse = |value: &serde_json::Value| {
            feed().parse_for(
                &serde_json::to_vec(value).unwrap(),
                APPLE_SILICON,
                Some(195),
            )
        };
        let mut value = metadata("0.2.0");
        assert_eq!(
            parse(&value).unwrap().installer.name,
            APPLE_SILICON.installer
        );
        value["protocol"] = 194.into();
        assert!(
            parse(&value)
                .unwrap_err()
                .to_string()
                .contains("protocol 194")
        );
        value.as_object_mut().unwrap().remove("protocol");
        assert!(parse(&value).is_err());
        value["protocol"] = 195.into();
        value["assets"]
            .as_object_mut()
            .unwrap()
            .remove(APPLE_SILICON.installer);
        assert!(
            parse(&value)
                .unwrap_err()
                .to_string()
                .contains("install-macos.sh")
        );
    }

    #[test]
    fn metadata_for_another_schema_repository_target_or_file_set_is_refused() {
        let cases: [(&str, fn(&mut serde_json::Value)); 7] = [
            ("schema", |value| value["schema_version"] = 1.into()),
            ("repository", |value| {
                value["repository"] = "someone/else".into()
            }),
            ("prerelease", |value| value["version"] = "0.2.0-rc.1".into()),
            ("target", |value| {
                this_target(value)["target"] = "riscv64gc-unknown-linux-gnu".into()
            }),
            ("installer", |value| {
                this_target(value)["products"]["cagents"]["installer"] = "other.sh".into()
            }),
            ("missing digest", |value| {
                value["assets"].as_object_mut().unwrap().remove(INSTALLER);
            }),
            ("oversized", |value| {
                value["assets"][CHECKSUMS]["size"] = (SMALL_ASSET_LIMIT + 1).into()
            }),
        ];
        for (case, change) in cases {
            let mut value = metadata("0.2.0");
            change(&mut value);
            assert!(parse(&value).is_err(), "{case} was accepted");
        }
    }

    #[test]
    fn a_release_without_this_platforms_build_is_refused_by_name() {
        let mut value = metadata("0.2.0");
        value["targets"]
            .as_array_mut()
            .unwrap()
            .retain(|target| target["target"] != TARGET);
        let error = parse(&value).unwrap_err().to_string();
        assert!(error.contains(TARGET), "{error}");
    }

    /// A `file://` feed holding one signed release, read through real curl.
    #[test]
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos")),
        ignore = "self-update runs only on Linux and macOS"
    )]
    fn a_signed_release_is_discovered_and_downloaded_and_tampering_is_refused() {
        if !curl_available() {
            eprintln!("skipping: curl is not installed");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let version = "0.2.0";
        let files: [(String, &[u8]); 3] = [
            (
                format!("cagents-{version}-{TARGET}.tar.gz"),
                b"archive bytes",
            ),
            (CHECKSUMS.into(), b"checksum bytes"),
            (INSTALLER.into(), b"installer bytes"),
        ];
        let mut value = metadata(version);
        let release_dir = root.path().join(format!("download/v{version}"));
        let latest_dir = root.path().join("latest/download");
        fs::create_dir_all(&release_dir).unwrap();
        fs::create_dir_all(&latest_dir).unwrap();
        for (name, bytes) in &files {
            fs::write(release_dir.join(name), bytes).unwrap();
            value["assets"][name] = serde_json::json!({
                "size": bytes.len(),
                "sha256": sha256_hex(bytes),
            });
        }
        let bytes = serde_json::to_vec(&value).unwrap();
        let signer = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        let (key, signature) = signature::sign_for_test(Purpose::Release, &signer, &bytes);
        for directory in [&release_dir, &latest_dir] {
            fs::write(directory.join(METADATA), &bytes).unwrap();
            fs::write(directory.join(SIGNATURE), &signature).unwrap();
        }
        let feed = Feed {
            base: format!("file://{}", root.path().display()),
            local: true,
            keys: vec![key],
        };
        let cancellation = CancellationToken::new();
        let newer = |version: &str| -> Result<bool, UpdateError> { Ok(version == "0.2.0") };
        let latest = feed.latest(newer, &cancellation).unwrap().unwrap();
        assert_eq!(latest.version, version);
        assert_eq!(feed.release(version, &cancellation).unwrap(), latest);
        let mut archive = feed
            .download(&latest, &latest.archive, &cancellation)
            .unwrap();
        let mut downloaded = Vec::new();
        archive.read_to_end(&mut downloaded).unwrap();
        assert_eq!(downloaded, b"archive bytes");
        // A sealed memfd refuses the write; on Darwin the descriptor is a
        // read-only one.
        let sealed = if cfg!(target_os = "macos") {
            libc::EBADF
        } else {
            libc::EPERM
        };
        assert_eq!(
            archive
                .write_all(b"unverified bytes")
                .unwrap_err()
                .raw_os_error(),
            Some(sealed)
        );

        // Same size, different bytes: the signed digests refuse them.
        fs::write(release_dir.join(&latest.archive.name), b"archive bytez").unwrap();
        assert_eq!(
            feed.download(&latest, &latest.archive, &cancellation)
                .unwrap_err()
                .to_string(),
            "release SHA-256 verification failed; installation was not changed"
        );
        fs::write(release_dir.join(INSTALLER), b"installer bytez").unwrap();
        assert!(
            feed.download(&latest, &latest.installer, &cancellation)
                .is_err()
        );
        // Metadata changed after signing is refused before anything downloads.
        let mut forged = value.clone();
        forged["notes"] = "forged".into();
        fs::write(
            release_dir.join(METADATA),
            serde_json::to_vec(&forged).unwrap(),
        )
        .unwrap();
        assert!(feed.latest(newer, &cancellation).is_err());
        // A release published without a signature says so.
        fs::write(release_dir.join(METADATA), &bytes).unwrap();
        fs::remove_file(release_dir.join(SIGNATURE)).unwrap();
        assert_eq!(
            feed.latest(newer, &cancellation).unwrap_err().to_string(),
            "cagents 0.2.0 is not signed, so this build will not install it."
        );
        fs::write(release_dir.join(SIGNATURE), &signature).unwrap();
        // Nothing newer is decided from the version alone: a release from
        // before signed metadata, with no signature, is simply not an update.
        fs::write(
            latest_dir.join(METADATA),
            br#"{"schema_version":1,"version":"0.1.3"}"#,
        )
        .unwrap();
        fs::remove_file(latest_dir.join(SIGNATURE)).unwrap();
        assert_eq!(feed.latest(newer, &cancellation).unwrap(), None);
        // Signed metadata served under another release's tag is not that release.
        let replayed = root.path().join("download/v0.2.1");
        fs::create_dir_all(&replayed).unwrap();
        fs::write(replayed.join(METADATA), &bytes).unwrap();
        fs::write(replayed.join(SIGNATURE), &signature).unwrap();
        assert!(
            feed.release("0.2.1", &cancellation)
                .unwrap_err()
                .to_string()
                .contains("different version")
        );
        let untrusted = Feed {
            keys: vec![
                signature::sign_for_test(
                    Purpose::Release,
                    &ed25519_dalek::SigningKey::from_bytes(&[8; 32]),
                    b"",
                )
                .0,
            ],
            ..feed
        };
        assert!(untrusted.release(version, &cancellation).is_err());
    }

    /// Writes a signed release of `version` into `root/download/v{version}`
    /// under `names`, signed by `signers`, and returns its metadata.
    fn publish(
        root: &std::path::Path,
        version: &str,
        names: &[(&str, &str)],
        signers: &[&ed25519_dalek::SigningKey],
    ) -> Vec<u8> {
        let directory = root.join(format!("download/v{version}"));
        fs::create_dir_all(&directory).unwrap();
        let mut value = metadata(version);
        let archive = format!("cagents-{version}-{TARGET}.tar.gz");
        for (name, bytes) in [
            (archive.as_str(), &b"archive"[..]),
            (CHECKSUMS, b"sums"),
            (INSTALLER, b"installer"),
        ] {
            fs::write(directory.join(name), bytes).unwrap();
            value["assets"][name] = serde_json::json!({
                "size": bytes.len(),
                "sha256": sha256_hex(bytes),
            });
        }
        let bytes = serde_json::to_vec(&value).unwrap();
        let signature: String = signers
            .iter()
            .map(|signer| signature::sign_for_test(Purpose::Release, signer, &bytes).1)
            .collect();
        for (metadata, sig) in names {
            fs::write(directory.join(metadata), &bytes).unwrap();
            fs::write(directory.join(sig), &signature).unwrap();
        }
        bytes
    }

    fn file_feed(root: &std::path::Path, signer: &ed25519_dalek::SigningKey) -> Feed {
        Feed {
            base: format!("file://{}", root.display()),
            local: true,
            keys: vec![signature::sign_for_test(Purpose::Release, signer, b"").0],
        }
    }

    /// The published layout from 0.2.5 on: the release's own metadata as
    /// `release-metadata-2.json`, and 0.2.4's, signed by the key 0.2.3
    /// trusts, as `release-metadata.json`.
    #[test]
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos")),
        ignore = "self-update runs only on Linux and macOS"
    )]
    fn builds_that_trust_only_the_old_key_are_led_to_the_release_that_trusts_the_new_one() {
        if !curl_available() {
            eprintln!("skipping: curl is not installed");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let old = ed25519_dalek::SigningKey::from_bytes(&[21; 32]);
        let new = ed25519_dalek::SigningKey::from_bytes(&[22; 32]);
        let both = [(METADATA, SIGNATURE), GENERATIONS[0]];
        let bridge = publish(root.path(), "0.2.4", &both, &[&old]);
        publish(root.path(), "0.2.5", &[(METADATA, SIGNATURE)], &[&new]);
        let latest = root.path().join("latest/download");
        fs::create_dir_all(&latest).unwrap();
        let current = root.path().join("download/v0.2.5");
        for name in [METADATA, SIGNATURE] {
            fs::copy(current.join(name), latest.join(name)).unwrap();
        }
        let bridged = root.path().join("download/v0.2.4");
        for name in [GENERATIONS[0].0, GENERATIONS[0].1] {
            fs::copy(bridged.join(name), current.join(name)).unwrap();
            fs::copy(bridged.join(name), latest.join(name)).unwrap();
        }
        let cancellation = CancellationToken::new();
        let newer = |installed: &'static str| {
            move |version: &str| -> Result<bool, UpdateError> {
                Ok(version_key(version) > version_key(installed))
            }
        };

        // What 0.2.3 reads: only the legacy names, only the old key.
        let legacy = fs::read(latest.join(GENERATIONS[0].0)).unwrap();
        assert_eq!(legacy, bridge);
        let announced: serde_json::Value = serde_json::from_slice(&legacy).unwrap();
        assert_eq!(announced["version"], "0.2.4");
        let tagged = root.path().join("download/v0.2.4");
        signature::verify(
            Purpose::Release,
            &fs::read(tagged.join(GENERATIONS[0].0)).unwrap(),
            &fs::read_to_string(tagged.join(GENERATIONS[0].1)).unwrap(),
            &[signature::sign_for_test(Purpose::Release, &old, b"").0],
        )
        .unwrap();

        // 0.2.4, which trusts the new key, finds 0.2.5.
        let feed = file_feed(root.path(), &new);
        let found = feed.latest(newer("0.2.4"), &cancellation).unwrap().unwrap();
        assert_eq!(found.version, "0.2.5");
        assert_eq!(feed.latest(newer("0.2.5"), &cancellation).unwrap(), None);
    }

    /// The job of an update compares what it reads of the release with what is
    /// written down here.
    #[test]
    fn what_a_job_is_told_does_not_say_that_the_release_is_a_nightly() {
        let release = parse(&metadata("0.2.22")).unwrap();
        let nightly = Release {
            nightly: true,
            ..release.clone()
        };
        let told = serde_json::to_string(&nightly).unwrap();
        assert_eq!(told, serde_json::to_string(&release).unwrap());
        assert_eq!(serde_json::from_str::<Release>(&told).unwrap(), release);
    }

    /// A nightly is found only by those who want them, and only while it is
    /// newer than what they have and than what everybody is offered.
    #[test]
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos")),
        ignore = "self-update runs only on Linux and macOS"
    )]
    fn a_window_finds_the_nightly_for_those_who_want_them() {
        if !curl_available() {
            eprintln!("skipping: curl is not installed");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let key = ed25519_dalek::SigningKey::from_bytes(&[23; 32]);
        let own = [GENERATIONS[GENERATION - 1]];
        for version in ["0.2.21", "0.2.22"] {
            publish(root.path(), version, &own, &[&key]);
        }
        let latest = root.path().join("latest/download");
        fs::create_dir_all(&latest).unwrap();
        for name in [METADATA, SIGNATURE] {
            let tagged = root.path().join("download/v0.2.21").join(name);
            fs::copy(tagged, latest.join(name)).unwrap();
        }
        let feed = file_feed(root.path(), &key);
        let cancellation = CancellationToken::new();
        let found = |nightlies: bool, installed: &str| {
            super::super::newest(
                &feed,
                nightlies,
                |version| is_newer(version, installed),
                &cancellation,
            )
            .unwrap()
            .map(|release| {
                assert_eq!(release.nightly, release.version == "0.2.22");
                release.version
            })
        };
        assert_eq!(found(true, "0.2.20").as_deref(), Some("0.2.21"));
        let name = |named: &str| {
            let path = root.path().join(NIGHTLY);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, named).unwrap();
        };
        name(r#"{"version":"0.2.22"}"#);
        assert_eq!(found(false, "0.2.20").as_deref(), Some("0.2.21"));
        assert_eq!(found(true, "0.2.20").as_deref(), Some("0.2.22"));
        // Also for somebody who has what everybody is offered already.
        assert_eq!(found(true, "0.2.21").as_deref(), Some("0.2.22"));
        assert_eq!(found(true, "0.2.22"), None);
        // One before it that was withheld makes no difference to it.
        name(r#"{"version":"0.2.22","withheld":"0.2.21"}"#);
        assert_eq!(found(true, "0.2.20").as_deref(), Some("0.2.22"));
        // An older, withheld, unpublished or unreadable one leaves what everybody
        // gets.
        for named in [
            r#"{"version":"0.2.19"}"#,
            r#"{"version":"0.2.22","withheld":"0.2.22"}"#,
            r#"{"version":"0.2.22","withheld":22}"#,
            r#"{"version":"0.2.22","withheld":"all"}"#,
            r#"{"version":"0.2.23"}"#,
            "{",
        ] {
            name(named);
            assert_eq!(found(true, "0.2.20").as_deref(), Some("0.2.21"), "{named}");
        }
    }

    /// Whoever has what everybody is offered is not told of an error because of
    /// a nightly that nobody can go to from there.
    #[test]
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos")),
        ignore = "self-update runs only on Linux and macOS"
    )]
    fn a_nightly_out_of_reach_is_no_error_on_the_latest_release() {
        if !curl_available() {
            eprintln!("skipping: curl is not installed");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let key = ed25519_dalek::SigningKey::from_bytes(&[24; 32]);
        let own = [GENERATIONS[GENERATION - 1]];
        for version in ["0.2.21", "0.2.22"] {
            publish(root.path(), version, &own, &[&key]);
        }
        let folder = |path: &str| {
            let folder = root.path().join(path);
            fs::create_dir_all(&folder).unwrap();
            folder
        };
        let copy = |from: &str, to: &str| {
            for name in [METADATA, SIGNATURE] {
                fs::copy(folder(from).join(name), folder(to).join(name)).unwrap();
            }
        };
        copy("download/v0.2.21", "latest/download");
        // The first release of a new trust generation, which has this one go to
        // the last of its own.
        copy("download/v0.2.21", "download/v0.2.23");
        let feed = file_feed(root.path(), &key);
        let newest = |named: &str, installed: &str| {
            let named = format!(r#"{{"version":"{named}"}}"#);
            fs::write(
                folder("download/nightly").join("cagents-nightly.json"),
                named,
            )
            .unwrap();
            let newer = |version: &str| is_newer(version, installed);
            super::super::newest(&feed, true, newer, &CancellationToken::new())
                .map(|release| release.map(|release| release.version))
        };
        for unreachable in ["0.2.24", "0.2.23"] {
            assert_eq!(newest(unreachable, "0.2.21").unwrap(), None);
            let everybody = newest(unreachable, "0.2.20").unwrap();
            assert_eq!(everybody.as_deref(), Some("0.2.21"));
        }
        assert_eq!(newest("0.2.22", "0.2.21").unwrap().unwrap(), "0.2.22");
        // One that no release key signed is still an error, and not offered.
        fs::write(folder("download/v0.2.22").join(SIGNATURE), "unsigned").unwrap();
        newest("0.2.22", "0.2.21").unwrap_err();
    }

    /// A feed whose newest release predates `release-metadata-2.json` still
    /// reads, through the name that release carries.
    #[test]
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos")),
        ignore = "self-update runs only on Linux and macOS"
    )]
    fn a_release_from_before_generation_2_metadata_still_reads() {
        if !curl_available() {
            eprintln!("skipping: curl is not installed");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let key = ed25519_dalek::SigningKey::from_bytes(&[23; 32]);
        publish(root.path(), "0.2.3", &[GENERATIONS[0]], &[&key]);
        let latest = root.path().join("latest/download");
        fs::create_dir_all(&latest).unwrap();
        for name in [GENERATIONS[0].0, GENERATIONS[0].1] {
            fs::copy(
                root.path().join("download/v0.2.3").join(name),
                latest.join(name),
            )
            .unwrap();
        }
        let feed = file_feed(root.path(), &key);
        let cancellation = CancellationToken::new();
        let found = feed
            .latest(|version| Ok(version == "0.2.3"), &cancellation)
            .unwrap()
            .unwrap();
        assert_eq!(found.version, "0.2.3");
    }

    fn version_key(version: &str) -> Vec<u32> {
        version
            .split('.')
            .map(|part| part.parse().unwrap())
            .collect()
    }

    #[test]
    fn only_http_404_falls_back_to_older_metadata() {
        let feed = Feed {
            base: "https://updates.example.test/releases".into(),
            ..feed()
        };
        let cancellation = CancellationToken::new();
        for status in ["404", "403", "429", "500", "503", "", "404error"] {
            let mut paths = Vec::new();
            let result = Feed::fetch_metadata_with("latest/download", |path| {
                let mut command = Command::new("sh");
                if paths.is_empty() {
                    command.args(["-c", "printf %s \"$1\" >&2; exit 22", "curl-stub", status]);
                } else {
                    command.args(["-c", "printf %s bridge; printf 200 >&2"]);
                }
                paths.push(path.to_owned());
                feed.fetch_command(
                    &mut command,
                    path,
                    "checking for a new release",
                    6,
                    Duration::from_secs(5),
                    &cancellation,
                )
            });
            assert_eq!(paths[0], format!("latest/download/{METADATA}"));
            if status == "404" {
                assert_eq!(paths[1], format!("latest/download/{}", GENERATIONS[0].0));
                assert_eq!(
                    result.unwrap(),
                    Some((b"bridge".to_vec(), GENERATIONS[0].1))
                );
            } else {
                assert_eq!(paths.len(), 1, "{status}");
                let error = result.unwrap_err();
                if status.len() == 3 {
                    assert!(
                        error
                            .to_string()
                            .contains(&format!("updates.example.test returned HTTP {status}")),
                        "HTTP {status}: {error}"
                    );
                } else {
                    assert!(matches!(error, UpdateError::Exited { .. }), "{error}");
                }
            }
        }
    }

    #[test]
    fn missing_latest_metadata_and_a_removed_tag_are_distinct() {
        if !curl_available() {
            eprintln!("skipping: curl is not installed");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("latest/download")).unwrap();
        let key = ed25519_dalek::SigningKey::from_bytes(&[23; 32]);
        let feed = file_feed(root.path(), &key);
        let cancellation = CancellationToken::new();
        assert!(matches!(
            feed.latest(|_| panic!("no release version to compare"), &cancellation),
            Err(UpdateError::NoPublishedRelease)
        ));
        assert_eq!(
            feed.release("0.2.5", &cancellation)
                .unwrap_err()
                .to_string(),
            "cagents 0.2.5 is no longer published. Check for updates again."
        );
    }

    #[test]
    fn a_file_that_curl_cannot_open_does_not_trigger_metadata_fallback() {
        let root = tempfile::tempdir().unwrap();
        let local = file_feed(
            root.path(),
            &ed25519_dalek::SigningKey::from_bytes(&[23; 32]),
        );
        let latest = root.path().join("latest/download");
        fs::create_dir_all(&latest).unwrap();
        fs::write(latest.join(METADATA), b"exists").unwrap();
        let result = Feed::fetch_metadata_with("latest/download", |path| {
            assert!(
                path.ends_with(METADATA),
                "the older generation must not be fetched"
            );
            // curl reports exit 37 when it cannot read a file, regardless
            // of whether it exists. Exercise the status without chmod or UID.
            local.fetch_command(
                Command::new("sh").args(["-c", "exit 37"]),
                path,
                "checking for a new release",
                METADATA_LIMIT,
                Duration::from_secs(5),
                &CancellationToken::new(),
            )
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("could not be read")
        );
    }

    #[test]
    fn curl_network_errors_use_the_feed_host() {
        use std::os::unix::process::ExitStatusExt;
        let status = |code: i32| std::process::ExitStatus::from_raw(code << 8);
        let operation = "checking for a new release";
        let host = "updates.example.test";
        assert_eq!(
            curl_failure(operation, status(6), None, host).to_string(),
            "updates.example.test is unreachable. Check your network connection."
        );
        assert!(matches!(
            curl_failure(operation, status(28), None, host),
            UpdateError::Timeout("checking for a new release")
        ));
        assert_eq!(
            curl_failure(operation, status(60), None, host).to_string(),
            "A secure connection to updates.example.test could not be established."
        );
    }

    #[test]
    fn a_download_goes_on_where_its_connection_broke_off() {
        let feed = Feed {
            base: "https://updates.example.test/releases".into(),
            ..feed()
        };
        let cancellation = CancellationToken::new();
        let receive = |scripts: &[&str]| {
            let mut asked = Vec::new();
            let result = keep_receiving(
                10,
                Duration::from_secs(30),
                Duration::from_millis(1),
                &cancellation,
                |received, timeout, file| {
                    let script = scripts[asked.len()];
                    asked.push(received);
                    feed.fetch_into(
                        Command::new("sh").args(["-c", script]),
                        "asset",
                        "downloading the release",
                        10 - received,
                        timeout,
                        &cancellation,
                        file,
                    )
                },
            );
            (result.map(|file| read_all(file).unwrap()), asked)
        };
        let (whole, asked) = receive(&[
            "printf 0123; exit 18",
            "exit 6",
            "printf 456; exit 28",
            "printf 789",
        ]);
        assert_eq!(whole.unwrap(), b"0123456789");
        assert_eq!(asked, [0, 4, 4, 7]);

        let (whole, asked) = receive(&["printf 0123456789; exit 56"]);
        assert_eq!(whole.unwrap(), b"0123456789");
        assert_eq!(asked, [0]);

        // Asking again wouldn't change these.
        let (refused, asked) = receive(&["printf 0123; exit 60"]);
        assert!(refused.unwrap_err().to_string().contains("secure"));
        assert_eq!(asked, [0]);
        let (longer, _) = receive(&["printf 0123; exit 18", "printf 456789x"]);
        assert!(longer.unwrap_err().to_string().contains("size limit"));
    }

    #[test]
    fn a_resumed_request_asks_for_what_is_missing() {
        let command = feed().request("download/v1.0.0/asset", 10, 4);
        let args: Vec<_> = command.get_args().collect();
        let at = args.iter().position(|arg| *arg == "--continue-at").unwrap();
        assert_eq!(args[at + 1], "4");
        assert_eq!(args[at + 2], "--");
        assert!(
            !feed()
                .request("asset", 10, 0)
                .get_args()
                .any(|arg| arg == "--continue-at")
        );
    }

    #[test]
    fn a_digest_must_be_exactly_sixty_four_hex_digits() {
        assert_eq!(parse_digest(&"0f".repeat(32)).unwrap(), [0x0f; 32]);
        assert!(parse_digest(&"0f".repeat(31)).is_err());
        assert!(parse_digest(&"zz".repeat(32)).is_err());
    }
}
