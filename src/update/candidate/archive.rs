//! Read the two Linux review inputs from the same authenticated archive.
use super::*;
use crate::digest_writer::DigestWriter;
use flate2::bufread::MultiGzDecoder;
use std::{
    io::BufReader,
    os::unix::fs::{FileExt, PermissionsExt},
};

const OPERATION: &str = "candidate executable extraction";
const TAR_BLOCK: usize = 512;

pub(super) fn extract(
    archive: &File,
    version: &str,
    cancellation: &CancellationToken,
) -> Result<(File, String), UpdateError> {
    extract_with_limits(
        archive,
        version,
        cancellation,
        Instant::now() + EXTRACTION_TIMEOUT,
        EXECUTABLE_LIMIT,
    )
}

fn extract_with_limits(
    archive: &File,
    version: &str,
    cancellation: &CancellationToken,
    deadline: Instant,
    member_limit: u64,
) -> Result<(File, String), UpdateError> {
    let mut input = ArchiveInput {
        archive,
        offset: 0,
        cancellation,
        deadline,
    };
    input.check()?;
    let decoder = MultiGzDecoder::new(BufReader::with_capacity(64 * 1024, &mut input));
    let result = read_members(decoder, version, member_limit);
    input.check()?;
    let (mut cli, daemon_digest) = result?;
    cli.rewind()?;
    Ok((seal_file(cli)?, daemon_digest))
}

fn read_members(
    decoder: impl Read,
    version: &str,
    member_limit: u64,
) -> Result<(File, String), UpdateError> {
    let cli_path = format!("cagents-{version}/bin/cagents");
    let daemon_path = format!("cagents-{version}/bin/cagentsd");
    let mut tar = tar::Archive::new(decoder);
    let mut cli = None;
    let mut daemon = None;
    let mut long_name = None;
    for member in tar.entries()?.raw(true) {
        let mut member = member?;
        let kind = member.header().entry_type();
        // The portable packager uses GNU tar. Its long-name record may
        // replace the next header's name. Bound it before allocating and
        // refuse other extensions that can change a member's interpretation.
        if kind.is_gnu_longname() {
            if long_name.is_some() || member.header().as_gnu().is_none() || member.size() > 4096 {
                return Err(invalid("invalid candidate archive long name"));
            }
            let mut name = Vec::new();
            member.read_to_end(&mut name)?;
            if name.pop() != Some(0) || name.is_empty() || name.contains(&0) {
                return Err(invalid("invalid candidate archive long name"));
            }
            long_name = Some(name);
            continue;
        }
        let name = long_name.take();
        let path = member.path_bytes();
        let path = name.as_deref().unwrap_or(&path);
        let is_cli = path == cli_path.as_bytes();
        if is_cli || path == daemon_path.as_bytes() {
            let duplicate = if is_cli {
                cli.is_some()
            } else {
                daemon.is_some()
            };
            if duplicate || !kind.is_file() || member.size() == 0 || member.size() > member_limit {
                return Err(invalid(format!(
                    "invalid, oversized or repeated candidate archive member {}",
                    String::from_utf8_lossy(path)
                )));
            }
            let expected = member.size();
            let count = if is_cli {
                let mut file = anonymous_file()?;
                // Staging never exposes executable bytes before the archive
                // is fully read and validated, including its gzip footer.
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
                let count = io::copy(&mut member, &mut file)?;
                cli = Some(file);
                count
            } else {
                let mut digest = DigestWriter(Sha256::new());
                let count = io::copy(&mut member, &mut digest)?;
                daemon = Some(base16ct::lower::encode_string(&digest.0.finalize()));
                count
            };
            if count != expected {
                return Err(invalid("truncated candidate archive member"));
            }
        } else if !kind.is_file() && !kind.is_dir() {
            return Err(invalid("unexpected candidate archive member type"));
        }
    }
    if long_name.is_some() {
        return Err(invalid("candidate archive long name has no member"));
    }
    // tar consumed the first zero block. Require the other end marker and
    // drain the decoder to check the gzip checksum and reject hidden entries.
    let mut tail = tar.into_inner();
    let mut padding = [0; 64 * 1024];
    let mut padding_size = 0u64;
    loop {
        let count = tail.read(&mut padding)?;
        if count == 0 {
            break;
        }
        if padding[..count].iter().any(|byte| *byte != 0) {
            return Err(invalid("nonzero data after candidate archive end"));
        }
        padding_size += count as u64;
    }
    if padding_size < TAR_BLOCK as u64 || !padding_size.is_multiple_of(TAR_BLOCK as u64) {
        return Err(invalid("invalid candidate archive end padding"));
    }
    cli.zip(daemon)
        .ok_or_else(|| invalid("candidate archive lacks the CLI or daemon"))
}

struct ArchiveInput<'a> {
    archive: &'a File,
    offset: u64,
    cancellation: &'a CancellationToken,
    deadline: Instant,
}

impl ArchiveInput<'_> {
    fn check(&self) -> Result<(), UpdateError> {
        if self.cancellation.cancelled() {
            return Err(UpdateError::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(UpdateError::Timeout(OPERATION));
        }
        Ok(())
    }
}

impl Read for ArchiveInput<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.check().map_err(io::Error::other)?;
        // Preserve the cursor on the authenticated descriptor consumed by
        // the later UI probe and installer.
        let count = self.archive.read_at(buffer, self.offset)?;
        self.offset += count as u64;
        Ok(count)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn fixture(cli: &[u8], daemon: &[u8]) -> File {
        let encoder =
            flate2::write::GzEncoder::new(anonymous_file().unwrap(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(encoder);
        for (name, bytes) in [("cagents", cli), ("cagentsd", daemon)] {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            tar.append_data(&mut header, format!("cagents-9.8.7/bin/{name}"), bytes)
                .unwrap();
        }
        seal_file(tar.into_inner().unwrap().finish().unwrap()).unwrap()
    }

    #[test]
    fn caps_each_member_and_returns_a_sealed_non_executable_cli() {
        let cancellation = CancellationToken::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        let read =
            |archive: &File| extract_with_limits(archive, "9.8.7", &cancellation, deadline, 3);
        let (mut cli, digest) = read(&fixture(b"123", b"456")).unwrap();
        assert_eq!(cli.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert!(cli.write_all(b"evil").is_err());
        let mut bytes = Vec::new();
        cli.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"123");
        assert_eq!(
            digest,
            base16ct::lower::encode_string(&Sha256::digest(b"456"))
        );
        for archive in [fixture(b"1234", b"5"), fixture(b"1", b"2345")] {
            assert!(matches!(read(&archive), Err(UpdateError::Invalid(_))));
        }
    }

    #[test]
    fn checks_cancellation_on_each_refill_and_honors_the_deadline() {
        let archive = fixture(b"cli", b"daemon");
        let cancellation = CancellationToken::new();
        assert!(matches!(
            extract_with_limits(&archive, "9.8.7", &cancellation, Instant::now(), 512),
            Err(UpdateError::Timeout(OPERATION))
        ));
        let mut input = ArchiveInput {
            archive: &archive,
            offset: 0,
            cancellation: &cancellation,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        input.read_exact(&mut [0]).unwrap();
        cancellation.cancel();
        assert!(input.read_exact(&mut [0]).is_err());
        assert_eq!(input.offset, 1);
        assert!(matches!(
            extract(&archive, "9.8.7", &cancellation),
            Err(UpdateError::Cancelled)
        ));
    }
}
