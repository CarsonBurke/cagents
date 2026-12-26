use std::{
    ffi::OsStr,
    fs::{self, File},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use semver::Version;
use serde::Deserialize;
use url::Url;

use crate::account::{probe, provider_install::managed::Method};

use super::release::{Patience, fetch, verify_file};

const RELEASES: &str =
    "https://build.stencil.so/api/products/omp/latest/linux-x86_64?channel=stable";
const MAX_BINARY_BYTES: u64 = 768 * 1024 * 1024;
// This release recognizes the manager marker both from PATH and from execPath.
const MINIMUM_VERSION: Version = Version::new(19, 3, 0);

pub(super) struct Source {
    curl: PathBuf,
}

impl Source {
    pub(super) fn supported() -> bool {
        cfg!(all(
            target_os = "linux",
            target_env = "gnu",
            target_arch = "x86_64"
        ))
    }

    pub(super) fn discover(path: Option<&OsStr>) -> Result<Self, String> {
        let curl = probe::find_executable("curl", path)
            .ok_or("curl is required to download Oh My Pi releases")?;
        Ok(Self { curl })
    }

    pub(super) async fn release(&self, stage: &Path) -> Result<(Version, Artifact), String> {
        let metadata = stage.join("release.json");
        fetch(
            &self.curl,
            RELEASES,
            &metadata,
            64 * 1024,
            Patience::Seconds(15),
            false,
        )
        .await?;
        parse_release(&metadata)
    }

    pub(super) async fn download(
        &self,
        stage: &Path,
        artifact: &Artifact,
    ) -> Result<PathBuf, String> {
        let binary = stage.join("omp");
        fetch(
            &self.curl,
            artifact.download.as_str(),
            &binary,
            artifact.size,
            Patience::Release,
            false,
        )
        .await
        .map_err(|error| format!("Could not download Oh My Pi: {error}"))?;
        artifact.verify(&binary)?;
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o500))
            .map_err(|error| error.to_string())?;
        Ok(binary)
    }
}

#[derive(Deserialize)]
struct Release {
    build: Build,
    file: FileEntry,
    download: Url,
}

#[derive(Deserialize)]
struct Build {
    version: String,
    product: String,
    channel: String,
}

#[derive(Deserialize)]
struct FileEntry {
    name: String,
    platform: String,
    arch: String,
    size: u64,
    sha256: String,
}

pub(super) struct Artifact {
    download: Url,
    pub(super) size: u64,
    sha256: String,
}

fn parse_release(path: &Path) -> Result<(Version, Artifact), String> {
    let release: Release =
        serde_json::from_reader(File::open(path).map_err(|error| error.to_string())?)
            .map_err(|_| "Invalid Oh My Pi release metadata")?;
    let version = Method::Omp.parse_version(&release.build.version)?;
    let FileEntry {
        name,
        platform,
        arch,
        size,
        sha256,
    } = release.file;
    let download = release.download;
    if version < MINIMUM_VERSION
        || release.build.product != "omp"
        || release.build.channel != "stable"
        || name != "omp-linux-x64"
        || platform != "linux"
        || arch != "x86_64"
        || size == 0
        || size > MAX_BINARY_BYTES
        || sha256.len() != 64
        || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        || download.scheme() != "https"
        || download.host_str() != Some("dl.stencil.so")
        || download.port().is_some()
        || !download.username().is_empty()
        || download.password().is_some()
    {
        return Err("Invalid Oh My Pi artifact in the stable release metadata".into());
    }
    Ok((
        version,
        Artifact {
            download,
            size,
            sha256,
        },
    ))
}

impl Artifact {
    pub(super) fn verify(&self, binary: &Path) -> Result<(), String> {
        if !verify_file(binary, self.size, &self.sha256).map_err(|error| error.to_string())? {
            return Err("Oh My Pi download does not match the release checksum".into());
        }
        Ok(())
    }
}
