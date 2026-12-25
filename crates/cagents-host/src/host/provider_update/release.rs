use crate::digest::{DigestWriter, hex};
use std::{
    ffi::OsStr,
    fs::{self, File},
    io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::process::Command;

use crate::account::{
    probe::{find_executable, run_provider_command, run_provider_download},
    provider_install::managed::Method,
};
use crate::control::RELEASE_DOWNLOAD_TIMEOUT;

const RELEASES: &str = "https://downloads.claude.ai/claude-code-releases";
// Anthropic's published Claude Code release key, fingerprint
// 31DD DE24 DDFA B679 F42D 7BD2 BAA9 29FF 1A7E CACE.
const SIGNING_KEY: &[u8] = include_bytes!("claude-code.gpg");
const MAX_BINARY_BYTES: u64 = 768 * 1024 * 1024;

/// How long curl may take. A release is hundreds of megabytes, so a slow line
/// that keeps moving gets an hour; one that stalls is given up after a minute.
#[derive(Clone, Copy)]
pub(super) enum Patience {
    Seconds(u64),
    Release,
}

/// curl's own status for a transfer that ran out of time or fell too slow.
const CURL_TIMED_OUT: i32 = 28;

pub(super) struct Source {
    curl: PathBuf,
    gpgv: PathBuf,
    target: &'static str,
}

impl Source {
    pub(super) fn discover(path: Option<&OsStr>) -> Result<Self, String> {
        let target = match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") if cfg!(target_env = "gnu") => "linux-x64",
            ("linux", "aarch64") if cfg!(target_env = "gnu") => "linux-arm64",
            ("macos", "aarch64") => "darwin-arm64",
            ("macos", "x86_64") => "darwin-x64",
            _ => return Err("Managed Claude Code updates are unavailable on this platform".into()),
        };
        let tool = |name| {
            find_executable(name, path)
                .ok_or_else(|| format!("{name} is required to verify Claude Code releases"))
        };
        Ok(Self {
            curl: tool("curl")?,
            gpgv: tool("gpgv")?,
            target,
        })
    }

    pub(super) async fn version(&self, channel: &str, stage: &Path) -> Result<Version, String> {
        let path = stage.join("channel");
        self.fetch(channel, &path, 256, Patience::Seconds(12))
            .await?;
        let text = fs::read_to_string(path).map_err(|error| error.to_string())?;
        Method::Claude.parse_version(text.trim())
    }

    pub(super) async fn artifact(
        &self,
        version: &Version,
        stage: &Path,
    ) -> Result<Artifact, String> {
        let manifest = stage.join("manifest.json");
        let signature = stage.join("manifest.json.sig");
        let key = stage.join("claude-code.gpg");
        self.fetch(
            &format!("{version}/manifest.json"),
            &manifest,
            64 * 1024,
            Patience::Seconds(12),
        )
        .await?;
        self.fetch(
            &format!("{version}/manifest.json.sig"),
            &signature,
            8 * 1024,
            Patience::Seconds(12),
        )
        .await?;
        fs::write(&key, SIGNING_KEY).map_err(|error| error.to_string())?;
        let mut verify = Command::new(&self.gpgv);
        verify
            .arg("--homedir")
            .arg(stage)
            .arg("--keyring")
            .arg(key)
            .arg(signature)
            .arg(&manifest);
        let (status, _) = run_provider_command(verify, Duration::from_secs(5)).await?;
        if !status.success() {
            return Err(format!(
                "Claude Code {version} has an invalid release signature"
            ));
        }
        artifact(&manifest, version, self.target)
    }

    pub(super) async fn download(
        &self,
        version: &Version,
        stage: &Path,
        artifact: &Artifact,
    ) -> Result<PathBuf, String> {
        let binary = stage.join("claude");
        self.fetch(
            &format!("{version}/{}/claude", self.target),
            &binary,
            artifact.size,
            Patience::Release,
        )
        .await?;
        artifact.verify(&binary)?;
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o500))
            .map_err(|error| error.to_string())?;
        Ok(binary)
    }

    async fn fetch(
        &self,
        release_path: &str,
        output: &Path,
        max_bytes: u64,
        patience: Patience,
    ) -> Result<(), String> {
        fetch(
            &self.curl,
            &format!("{RELEASES}/{release_path}"),
            output,
            max_bytes,
            patience,
            true,
        )
        .await
        .map_err(|error| format!("Could not download Claude Code {release_path}: {error}"))
    }
}

pub(super) async fn fetch(
    curl: &Path,
    url: &str,
    output: &Path,
    max_bytes: u64,
    patience: Patience,
    redirects: bool,
) -> Result<(), String> {
    let mut command = Command::new(curl);
    command.args(["-q", "--fail", "--silent", "--proto", "=https"]);
    if redirects {
        command.args(["--location", "--proto-redir", "=https", "--max-redirs", "3"]);
    }
    let seconds = match patience {
        Patience::Seconds(seconds) => seconds,
        Patience::Release => {
            // Less than 1 KiB a second for a minute.
            command.args(["--speed-limit", "1024", "--speed-time", "60"]);
            RELEASE_DOWNLOAD_TIMEOUT.as_secs()
        }
    };
    command
        .arg("--max-time")
        .arg(seconds.to_string())
        .args(["--connect-timeout", "5", "--max-filesize"])
        .arg(max_bytes.to_string())
        .arg(url);
    let status =
        run_provider_download(command, Duration::from_secs(seconds + 1), output, max_bytes).await?;
    if status.code() == Some(CURL_TIMED_OUT) {
        return Err("The connection is too slow, or stopped answering".into());
    }
    if !status.success() {
        return Err(format!("Download exited with {status}"));
    }
    Ok(())
}

pub(super) fn verify_file(file: &Path, size: u64, checksum: &str) -> io::Result<bool> {
    let mut file = File::open(file)?;
    if file.metadata()?.len() != size {
        return Ok(false);
    }
    let mut digest = DigestWriter(Sha256::new());
    let found = io::copy(&mut file, &mut digest)?;
    Ok(found == size && hex(&digest.0.finalize()).eq_ignore_ascii_case(checksum))
}

#[derive(Deserialize)]
struct Manifest {
    version: String,
    platforms: std::collections::BTreeMap<String, Artifact>,
}

#[derive(Deserialize)]
pub(super) struct Artifact {
    binary: String,
    checksum: String,
    pub(super) size: u64,
}

fn artifact(path: &Path, version: &Version, target: &str) -> Result<Artifact, String> {
    let manifest: Manifest =
        serde_json::from_reader(File::open(path).map_err(|error| error.to_string())?)
            .map_err(|_| "Invalid Claude Code release manifest")?;
    if Method::Claude.parse_version(&manifest.version)? != *version {
        return Err("Claude Code release manifest names a different version".into());
    }
    let entry = manifest
        .platforms
        .into_iter()
        .find_map(|(platform, entry)| (platform == target).then_some(entry))
        .ok_or_else(|| format!("Claude Code {version} has no artifact for {target}"))?;
    if entry.binary != "claude"
        || entry.size == 0
        || entry.size > MAX_BINARY_BYTES
        || entry.checksum.len() != 64
        || !entry.checksum.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("Invalid Claude Code artifact in the release manifest".into());
    }
    Ok(entry)
}

impl Artifact {
    pub(super) fn verify(&self, binary: &Path) -> Result<(), String> {
        if !verify_file(binary, self.size, &self.checksum).map_err(|error| error.to_string())? {
            return Err("Claude Code download does not match its signed manifest".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_download_cannot_write_past_its_limit() {
        let stage = tempfile::tempdir().unwrap();
        let curl = stage.path().join("curl");
        let body = stage.path().join("body");
        let output = stage.path().join("download");
        // Model curl without a known transfer size. The fixture accepts both
        // the old explicit output path and the new stdout stream.
        fs::write(
            &curl,
            r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
    if [ "$1" = --output ]; then
        exec /bin/cat "${0%/*}/body" > "$2"
    fi
    shift
done
exec /bin/cat "${0%/*}/body"
"#,
        )
        .unwrap();
        fs::set_permissions(&curl, fs::Permissions::from_mode(0o700)).unwrap();
        let source = Source {
            curl,
            gpgv: PathBuf::new(),
            target: "linux-x64",
        };
        fs::write(&body, b"1234").unwrap();
        source
            .fetch("stable", &output, 4, Patience::Seconds(2))
            .await
            .unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"1234");

        fs::write(&body, b"12345").unwrap();
        let error = source
            .fetch("stable", &output, 4, Patience::Seconds(2))
            .await
            .unwrap_err();
        assert!(fs::metadata(&output).unwrap().len() <= 4);
        assert!(error.contains("exceeded its size limit"), "{error}");
    }

    #[tokio::test]
    async fn a_slow_line_may_finish_a_release_and_a_stalled_one_is_named() {
        let stage = tempfile::tempdir().unwrap();
        let curl = stage.path().join("curl");
        // Model a line that needs most of an hour and doesn't stall.
        fs::write(
            &curl,
            r#"#!/bin/sh
total= stall=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --max-time) total=$2 ;;
        --speed-time) stall=$2 ;;
    esac
    shift
done
[ "$total" -ge 3600 ] && [ -n "$stall" ] || exit 28
printf hello
"#,
        )
        .unwrap();
        fs::set_permissions(&curl, fs::Permissions::from_mode(0o700)).unwrap();
        let source = Source {
            curl,
            gpgv: PathBuf::new(),
            target: "linux-x64",
        };
        let artifact = Artifact {
            binary: "claude".into(),
            checksum: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824".into(),
            size: 5,
        };
        let binary = source
            .download(&Version::new(2, 0, 1), stage.path(), &artifact)
            .await
            .unwrap();
        assert_eq!(fs::read(binary).unwrap(), b"hello");

        let error = source
            .fetch(
                "stable",
                &stage.path().join("channel"),
                256,
                Patience::Seconds(12),
            )
            .await
            .unwrap_err();
        assert!(error.contains("too slow"), "{error}");
    }

    #[test]
    fn manifest_binds_the_requested_version_platform_and_bytes() {
        let stage = tempfile::tempdir().unwrap();
        let manifest = stage.path().join("manifest.json");
        let binary = stage.path().join("claude");
        fs::write(&binary, b"hello").unwrap();
        fs::write(
            &manifest,
            r#"{"version":"2.0.1","platforms":{"linux-x64":{"binary":"claude","size":5,"checksum":"2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"}}}"#,
        )
        .unwrap();
        let version = Version::new(2, 0, 1);
        assert!(artifact(&manifest, &Version::new(2, 0, 2), "linux-x64").is_err());
        assert!(artifact(&manifest, &version, "darwin-arm64").is_err());
        let artifact = artifact(&manifest, &version, "linux-x64").unwrap();
        artifact.verify(&binary).unwrap();
        fs::write(&binary, b"world").unwrap();
        assert!(artifact.verify(&binary).is_err());
    }
}
