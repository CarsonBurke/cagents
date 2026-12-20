//! Probe the executable that will actually be installed, from verified bytes.
mod archive;
use super::*;

const EXECUTABLE_LIMIT: u64 = 512 * 1024 * 1024;
const EXTRACTION_TIMEOUT: Duration = Duration::from_secs(120);

pub(super) struct Staged {
    pub identity: impact::Candidate,
    executable: Executable,
}

enum Executable {
    Sealed(File),
    #[cfg(target_os = "macos")]
    Installed {
        path: PathBuf,
        original: fs::Metadata,
    },
}

/// The installer consumes the same sealed archive. Extract a single executable
/// without consulting the installed selector or reopening the download path.
pub(super) fn archive_binary(
    release: &Release,
    archive: &File,
    binary: &str,
    cancellation: &CancellationToken,
) -> Result<File, UpdateError> {
    let archive_fd = archive.as_raw_fd();
    let mut extract = Command::new("tar");
    extract
        .args(["-xOz", "--file"])
        .arg(format!("/proc/self/fd/{archive_fd}"))
        .arg("--")
        .arg(format!("cagents-{}/bin/{binary}", release.version));
    inherit(&mut extract, archive_fd);
    bounded_command(
        &mut extract,
        "candidate executable extraction",
        EXECUTABLE_LIMIT,
        EXTRACTION_TIMEOUT,
        cancellation,
    )
}

/// Open a binary from an already-prepared private candidate directory, verify
/// private ownership and optional expected SHA-256 digest, and return a sealed
/// copy along with its hex SHA-256 digest without re-extracting the tarball.
pub(super) fn open_prepared_binary(
    path: &Path,
    expected_digest: Option<&str>,
) -> Result<(File, String), UpdateError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    if !path.is_absolute() {
        return Err(invalid(
            "the prepared candidate binary path is not absolute",
        ));
    }
    let source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let metadata = source.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.permissions().mode() & 0o022 != 0
        || metadata.len() == 0
        || metadata.len() > EXECUTABLE_LIMIT
    {
        return Err(invalid(
            "the prepared candidate executable has unsafe ownership, permissions, or size",
        ));
    }
    let mut sealed = anonymous_file()?;
    let mut reader = (&source).take(EXECUTABLE_LIMIT + 1);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let count = reader.read(&mut buf)?;
        if count == 0 {
            break;
        }
        total += count as u64;
        if total > EXECUTABLE_LIMIT {
            return Err(invalid(
                "prepared candidate binary exceeds update size limit",
            ));
        }
        hasher.update(&buf[..count]);
        sealed.write_all(&buf[..count])?;
    }
    let digest = base16ct::lower::encode_string(&hasher.finalize());
    if total == 0 {
        return Err(invalid("the prepared candidate executable is empty"));
    }
    if let Some(expected) = expected_digest
        && digest != expected
    {
        return Err(invalid(
            "the prepared candidate executable changed before verification",
        ));
    }
    sealed.rewind()?;
    Ok((seal_file(sealed)?, digest))
}

impl Staged {
    pub fn preview(&self, policy: impact::Policy) -> Result<impact::Preview, UpdateError> {
        match observe_impact(&self.identity, policy) {
            Ok(preview) => Ok(preview),
            Err(original) => {
                // A local install may already have replaced the daemon. Its
                // actual candidate handshake proves that only this old UI
                // needs replacement; the old CLI's mismatch is not an outage.
                if self
                    .verify_compatible_handshake(&CancellationToken::new())
                    .is_ok()
                {
                    Ok(impact::Preview {
                        from_version: String::new(),
                        windows: 0,
                        stopped: Vec::new(),
                        stopped_windows: Vec::new(),
                        labels: Default::default(),
                        editors: crate::install_guard::editor_companions(),
                        candidate: self.identity.clone(),
                        replaces_daemon: false,
                        daemon: None,
                    })
                } else {
                    Err(original)
                }
            }
        }
    }
    pub fn from_archive(
        release: &Release,
        archive: &File,
        cancellation: &CancellationToken,
    ) -> Result<(Self, String), UpdateError> {
        let (cli, daemon_digest) = archive::extract(archive, &release.version, cancellation)?;
        let staged = Self::from_file(
            cli,
            release.version.clone(),
            release
                .archive
                .sha256
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
            cancellation,
        )?;
        Ok((staged, daemon_digest))
    }

    pub(super) fn from_file(
        executable: File,
        version: String,
        digest: String,
        cancellation: &CancellationToken,
    ) -> Result<Self, UpdateError> {
        if cancellation.cancelled() {
            return Err(UpdateError::Cancelled);
        }
        // This is a private anonymous file populated only from checksum-verified
        // release bytes. Its content is already sealed against replacement.
        if unsafe { libc::fchmod(executable.as_raw_fd(), 0o700) } == -1 {
            return Err(io::Error::last_os_error().into());
        }
        Self::probe_protocol(
            Executable::Sealed(executable),
            version,
            digest,
            cancellation,
        )
    }

    pub(super) fn from_installed(
        executable: PathBuf,
        version: String,
        digest: String,
        cancellation: &CancellationToken,
    ) -> Result<Self, UpdateError> {
        if !executable.is_absolute() {
            return Err(invalid("the staged candidate CLI path is not absolute"));
        }
        // Darwin cannot exec a descriptor path. Use the exact owned, staged
        // CLI there without consulting the public selector or PATH.
        #[cfg(target_os = "macos")]
        {
            let original = fs::symlink_metadata(&executable)?;
            Self::probe_protocol(
                Executable::Installed {
                    path: executable,
                    original,
                },
                version,
                digest,
                cancellation,
            )
        }

        #[cfg(not(target_os = "macos"))]
        {
            let source = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(executable)?;
            let mut sealed = anonymous_file()?;
            io::copy(&mut source.take(EXECUTABLE_LIMIT + 1), &mut sealed)?;
            if sealed.metadata()?.len() > EXECUTABLE_LIMIT {
                return Err(invalid("installed CLI exceeds update size limit"));
            }
            Self::from_file(seal_file(sealed)?, version, digest, cancellation)
        }
    }

    fn probe_protocol(
        executable: Executable,
        version: String,
        digest: String,
        cancellation: &CancellationToken,
    ) -> Result<Self, UpdateError> {
        let envelope = executable.probe(
            &["--json", "daemon", "protocol-version"],
            "candidate protocol probe",
            cancellation,
        )?;
        let protocol = envelope
            .get("data")
            .and_then(|data| data.get("protocol_version"))
            .and_then(serde_json::Value::as_u64)
            .and_then(|value| u16::try_from(value).ok())
            .filter(|value| *value > 0)
            .ok_or_else(|| invalid("candidate did not report a valid daemon protocol"))?;
        Ok(Self {
            identity: impact::Candidate {
                version,
                protocol,
                digest,
            },
            executable,
        })
    }

    pub fn verify_compatible_handshake(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<(), UpdateError> {
        self.daemon_running(cancellation).map(|_| ())
    }

    pub fn daemon_running(&self, cancellation: &CancellationToken) -> Result<bool, UpdateError> {
        let envelope = self.executable.probe(
            &["--json", "daemon", "status"],
            "candidate daemon handshake",
            cancellation,
        )?;
        let data = envelope
            .get("data")
            .ok_or_else(|| invalid("candidate did not return a valid daemon status"))?;
        let running = data
            .get("running")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| invalid("candidate did not return a valid daemon status"))?;
        // Candidates predating the presence field report only whether they
        // can reach a serving daemon.
        let daemon_present = match data.get("daemon_present") {
            Some(value) => value
                .as_bool()
                .ok_or_else(|| invalid("candidate did not return a valid daemon status"))?,
            None => running,
        };
        if daemon_present && !running {
            return Err(invalid(
                "The terminal service is starting or stopping; wait before updating",
            ));
        }
        if running
            && data
                .get("daemon_version")
                .and_then(serde_json::Value::as_str)
                .is_none()
        {
            return Err(invalid(
                "The terminal service is starting; wait for its compatibility handshake before updating",
            ));
        }
        Ok(running)
    }
}

impl Executable {
    fn probe(
        &self,
        arguments: &[&str],
        operation: &'static str,
        cancellation: &CancellationToken,
    ) -> Result<serde_json::Value, UpdateError> {
        match self {
            Self::Sealed(executable) => {
                let fd = executable.as_raw_fd();
                let mut command = Command::new(format!("/proc/self/fd/{fd}"));
                inherit(&mut command, fd);
                command.args(arguments);
                let output = bounded_command(
                    &mut command,
                    operation,
                    SMALL_ASSET_LIMIT,
                    Duration::from_secs(10),
                    cancellation,
                )?;
                Ok(serde_json::from_reader(output)?)
            }
            #[cfg(target_os = "macos")]
            Self::Installed { path, original } => {
                let mut command = Command::new(path);
                command.args(arguments);
                companion_read(
                    command,
                    "The staged candidate CLI",
                    operation,
                    cancellation,
                    Some(original),
                )
            }
        }
    }
}

pub(super) fn inherit(command: &mut Command, fd: i32) {
    // SAFETY: the caller keeps the File alive through spawn; only an
    // async-signal-safe descriptor operation executes in the child.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn installed_candidate_probes_its_owned_physical_cli() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let cli = directory.path().join("cagents");
        fs::write(
            &cli,
            r#"#!/bin/sh
case "$*" in
    '--json daemon protocol-version') printf '%s\n' '{"data":{"protocol_version":123}}' ;;
    '--json daemon status') printf '%s\n' '{"data":{"running":false}}' ;;
    *) exit 42 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let cancellation = CancellationToken::new();
        let staged = Staged::from_installed(
            cli.clone(),
            "9.8.7".into(),
            "bound digest".into(),
            &cancellation,
        )
        .unwrap();
        assert_eq!(staged.identity.protocol, 123);
        assert_eq!(staged.identity.digest, "bound digest");
        assert!(!staged.daemon_running(&cancellation).unwrap());
        cancellation.cancel();
        assert!(matches!(
            staged.daemon_running(&cancellation),
            Err(UpdateError::Cancelled)
        ));

        let other = directory.path().join("other");
        fs::rename(&cli, &other).unwrap();
        fs::copy(&other, &cli).unwrap();
        assert!(staged.daemon_running(&CancellationToken::new()).is_err());
        fs::remove_file(&cli).unwrap();
        std::os::unix::fs::symlink("other", cli).unwrap();
        assert!(staged.daemon_running(&CancellationToken::new()).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn candidate_status_distinguishes_stopped_from_starting_or_stopping() {
        let cancellation = CancellationToken::new();
        for (status, expected_running) in [
            (r#"{"running":false}"#, Some(false)),
            (r#"{"running":false,"daemon_present":false}"#, Some(false)),
            (
                r#"{"running":true,"daemon_present":true,"daemon_version":"9.8.7"}"#,
                Some(true),
            ),
            (r#"{"running":false,"daemon_present":true}"#, None),
            (r#"{"running":false,"daemon_present":null}"#, None),
        ] {
            let mut executable = anonymous_file().unwrap();
            write!(
                executable,
                r#"#!/bin/sh
case "$*" in
    '--json daemon protocol-version') printf '%s\n' '{{"data":{{"protocol_version":123}}}}' ;;
    '--json daemon status') printf '%s\n' '{{"data":{status}}}' ;;
    *) exit 42 ;;
esac
"#,
            )
            .unwrap();
            let candidate = Staged::from_file(
                seal_file(executable).unwrap(),
                "9.8.7".into(),
                "fixture digest".into(),
                &cancellation,
            )
            .unwrap();
            assert_eq!(
                candidate.daemon_running(&cancellation).ok(),
                expected_running,
                "{status}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    mod archive_probe {
        use super::*;

        const CLI: &str = "cagents-9.8.7/bin/cagents";
        const DAEMON: &str = "cagents-9.8.7/bin/cagentsd";
        const DAEMON_BYTES: &[u8] = b"verified candidate daemon";

        fn member(tar: &mut tar::Builder<Vec<u8>>, path: &str, bytes: &[u8]) {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o755);
            header.set_size(bytes.len() as u64);
            tar.append_data(&mut header, path, bytes).unwrap();
        }

        fn verified_fixture(tar: &[u8], truncate_gzip: bool) -> (Release, File) {
            let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            gzip.write_all(tar).unwrap();
            let mut bytes = gzip.finish().unwrap();
            if truncate_gzip {
                bytes.pop();
            }
            let digest = Sha256::digest(&bytes).into();
            let mut archive = anonymous_file().unwrap();
            archive.write_all(&bytes).unwrap();
            let mut archive = seal_file(archive).unwrap();
            verify_digest(&mut archive, &digest).unwrap();
            let asset = Asset {
                name: "fixture".into(),
                size: bytes.len() as u64,
                sha256: digest,
            };
            let release = Release {
                version: "9.8.7".into(),
                url: String::new(),
                notes: String::new(),
                metadata: [1; 32],
                required_protocol: None,
                archive: asset.clone(),
                installer: asset.clone(),
                checksums: asset,
            };
            (release, archive)
        }

        #[test]
        fn probes_the_verified_cli_and_hashes_the_exact_daemon() {
            let mut tar = tar::Builder::new(Vec::new());
            member(
                &mut tar,
                CLI,
                b"#!/bin/sh\n[ \"$*\" = '--json daemon protocol-version' ] || exit 42\nprintf '%s\\n' '{\"data\":{\"protocol_version\":123}}'\n",
            );
            member(&mut tar, "cagents-9.8.70/bin/cagentsd", b"wrong version");
            member(&mut tar, DAEMON, DAEMON_BYTES);
            member(
                &mut tar,
                &format!("cagents-9.8.7/share/{}", "a".repeat(128)),
                b"long name",
            );
            let (release, mut archive) = verified_fixture(&tar.into_inner().unwrap(), false);
            archive.seek(SeekFrom::Start(4)).unwrap();
            let cancellation = CancellationToken::new();
            let (candidate, daemon_digest) =
                Staged::from_archive(&release, &archive, &cancellation).unwrap();
            assert_eq!(archive.stream_position().unwrap(), 4);
            assert_eq!(candidate.identity.protocol, 123);
            assert_eq!(candidate.identity.version, "9.8.7");
            assert_eq!(
                candidate.identity.digest,
                base16ct::lower::encode_string(&Sha256::digest(
                    fs::read(format!("/proc/self/fd/{}", archive.as_raw_fd())).unwrap()
                ))
            );
            assert_eq!(
                daemon_digest,
                base16ct::lower::encode_string(&Sha256::digest(DAEMON_BYTES))
            );
        }

        #[test]
        fn invalid_archive_never_probes_or_exposes_a_reusable_candidate() {
            let directory = tempfile::tempdir().unwrap();
            let marker = directory.path().join("ran");
            let script = format!(
                "#!/bin/sh\n: > {:?}\nprintf '%s\\n' '{{\"data\":{{\"protocol_version\":123}}}}'\n",
                marker
            );
            for case in [
                "missing CLI",
                "missing daemon",
                "duplicate CLI",
                "duplicate daemon",
                "symlink",
                "truncated member",
                "missing tar end",
                "nonzero after tar end",
                "truncated gzip",
            ] {
                let mut tar = tar::Builder::new(Vec::new());
                if case != "missing CLI" {
                    member(&mut tar, CLI, script.as_bytes());
                }
                if case == "symlink" {
                    let mut header = tar::Header::new_gnu();
                    header.set_entry_type(tar::EntryType::Symlink);
                    header.set_size(0);
                    tar.append_link(&mut header, DAEMON, CLI).unwrap();
                } else if case != "missing daemon" {
                    member(&mut tar, DAEMON, DAEMON_BYTES);
                }
                if case == "duplicate CLI" {
                    member(&mut tar, CLI, script.as_bytes());
                }
                if case == "duplicate daemon" {
                    member(&mut tar, DAEMON, DAEMON_BYTES);
                }

                let mut tar = tar.into_inner().unwrap();
                match case {
                    "truncated member" => tar.truncate(3 * 512 + 1),
                    "missing tar end" => tar.truncate(tar.len() - 512),
                    "nonzero after tar end" => tar.push(b'x'),
                    _ => (),
                }
                let (release, archive) = verified_fixture(&tar, case == "truncated gzip");
                for _ in 0..2 {
                    assert!(
                        Staged::from_archive(&release, &archive, &CancellationToken::new())
                            .is_err(),
                        "{case}"
                    );
                    assert!(!marker.exists(), "probe ran for {case}");
                }
            }
        }
    }
}
