//! Turning compressed bytes into a file.

use cagents_install::Digest;
use memmap2::{Mmap, MmapMut};
use std::{
    fs::{File, OpenOptions},
    io,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::Path,
};
use zstd::zstd_safe::{DCtx, get_error_name};

/// Makes `to` from one compressed frame, and from `older` if the frame is a
/// patch, and returns what it became. The bytes are on disk afterwards.
///
/// The largest file is almost 300 MB and refers back to all of the older one.
/// Mapping both, and decompressing in one call into space that is already
/// reserved, keeps that out of this process's memory.
pub(crate) fn unpack(
    compressed: &Path,
    older: Option<&Path>,
    to: &Path,
    size: u64,
) -> io::Result<Digest> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)?;
    if size == 0 {
        file.sync_all()?;
        return Ok(Digest::of(b""));
    }
    let input = map(compressed)?;
    let older = older.map(map).transpose()?;
    // A mapped write to a full disk ends the process, so ask for the space.
    reserve(&file, size)?;
    // SAFETY: this process has just created the file, in a folder of its own
    // that is locked against another one like it.
    let mut output = unsafe { MmapMut::map_mut(&file)? };
    let mut context = DCtx::create();
    let named = |code| io::Error::new(io::ErrorKind::InvalidData, get_error_name(code));
    if let Some(older) = &older {
        context.ref_prefix(older).map_err(named)?;
    }
    let written = context.decompress(&mut output[..], &input).map_err(named)?;
    if written as u64 != size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "it is shorter than it should be",
        ));
    }
    let digest = Digest::of(&output);
    output.flush()?;
    #[cfg(target_os = "macos")]
    forget_signature(&mut output)?;
    drop(output);
    file.sync_all()?;
    Ok(digest)
}

/// macOS remembers a program's signature by what it saw through a mapping,
/// also from before the signature was written, and then ends the program at
/// its first start. The linkers of LLVM and Go do the same against it.
#[cfg(target_os = "macos")]
fn forget_signature(written: &mut MmapMut) -> io::Result<()> {
    let flags = libc::MS_SYNC | libc::MS_INVALIDATE;
    // SAFETY: the range is one live mapping, whose bytes are on disk already.
    if unsafe { libc::msync(written.as_mut_ptr().cast(), written.len(), flags) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn map(path: &Path) -> io::Result<Mmap> {
    let file = File::open(path)?;
    // SAFETY: installed files and finished downloads are never changed in
    // place, only replaced; a file cut short would end this process alone.
    unsafe { Mmap::map(&file) }
}

#[cfg(target_os = "linux")]
fn reserve(file: &File, size: u64) -> io::Result<()> {
    let size = libc::off_t::try_from(size).map_err(io::Error::other)?;
    // SAFETY: the descriptor is live and the call takes no pointers.
    match unsafe { libc::posix_fallocate(file.as_raw_fd(), 0, size) } {
        0 => Ok(()),
        code => Err(io::Error::from_raw_os_error(code)),
    }
}

#[cfg(target_os = "macos")]
fn reserve(file: &File, size: u64) -> io::Result<()> {
    let mut space = libc::fstore_t {
        fst_flags: libc::F_ALLOCATEALL,
        fst_posmode: libc::F_PEOFPOSMODE,
        fst_offset: 0,
        fst_length: libc::off_t::try_from(size).map_err(io::Error::other)?,
        fst_bytesalloc: 0,
    };
    // SAFETY: the descriptor is live, and the kernel reads and writes one
    // `fstore_t` through the pointer.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &mut space) } == -1 {
        return Err(io::Error::last_os_error());
    }
    file.set_len(size)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{fs, io::Write};
    use zstd::zstd_safe::{CCtx, CParameter, compress_bound};

    pub(crate) fn pack(bytes: &[u8], older: Option<&[u8]>) -> Vec<u8> {
        let mut context = CCtx::create();
        context
            .set_parameter(CParameter::CompressionLevel(3))
            .unwrap();
        if let Some(older) = older {
            context
                .set_parameter(CParameter::EnableLongDistanceMatching(true))
                .unwrap();
            context.set_parameter(CParameter::WindowLog(24)).unwrap();
            context.ref_prefix(older).unwrap();
        }
        let mut packed = Vec::with_capacity(compress_bound(bytes.len()));
        context.compress2(&mut packed, bytes).unwrap();
        packed
    }

    /// Bytes that do not compress and repeat only where they are copied.
    pub(crate) fn noise(length: usize, seed: u64) -> Vec<u8> {
        let mut state = seed | 1;
        (0..length)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    #[test]
    fn a_patch_rebuilds_the_new_file_from_the_old_one() {
        let folder = tempfile::tempdir().unwrap();
        let at = |name: &str| folder.path().join(name);
        // Farther back than the level itself would look.
        let older = noise(12 << 20, 7);
        let mut newer = older.clone();
        newer.splice(100..200, noise(5000, 9));
        let patch = pack(&newer, Some(&older));
        assert!(patch.len() < 64 * 1024, "{}", patch.len());
        fs::write(at("older"), &older).unwrap();
        fs::write(at("patch"), &patch).unwrap();
        let size = newer.len() as u64;
        let digest = unpack(&at("patch"), Some(&at("older")), &at("newer"), size).unwrap();
        assert_eq!(digest, Digest::of(&newer));
        assert!(fs::read(at("newer")).unwrap() == newer);
        // Made from the wrong file it is an error or another file, never this
        // one.
        fs::write(at("older"), noise(12 << 20, 8)).unwrap();
        let wrong = unpack(&at("patch"), Some(&at("older")), &at("wrong"), size);
        assert!(wrong.is_err() || wrong.unwrap() != digest);
    }

    /// Patches of the largest files look back further than zstd allows when it
    /// reads a stream.
    #[test]
    fn a_frame_may_look_back_a_gigabyte() {
        let folder = tempfile::tempdir().unwrap();
        let mut encoder = zstd::Encoder::new(Vec::new(), 1).unwrap();
        encoder.window_log(30).unwrap();
        encoder.write_all(b"hello").unwrap();
        let packed = encoder.finish().unwrap();
        assert!(zstd::decode_all(&packed[..]).is_err());
        let at = |name: &str| folder.path().join(name);
        fs::write(at("piece"), packed).unwrap();
        let digest = unpack(&at("piece"), None, &at("file"), 5).unwrap();
        assert_eq!(digest, Digest::of(b"hello"));
    }

    #[test]
    fn a_whole_file_needs_no_older_one() {
        let folder = tempfile::tempdir().unwrap();
        let at = |name: &str| folder.path().join(name);
        fs::write(at("piece"), pack(b"hello", None)).unwrap();
        let unpacked = |to: &str, size| unpack(&at("piece"), None, &at(to), size);
        assert_eq!(unpacked("a", 5).unwrap(), Digest::of(b"hello"));
        assert_eq!(fs::read(at("a")).unwrap(), b"hello");
        assert!(unpacked("b", 6).is_err());
        assert!(unpacked("c", 4).is_err());
        fs::write(at("piece"), b"not a frame").unwrap();
        assert!(unpacked("d", 5).is_err());
        assert_eq!(unpacked("e", 0).unwrap(), Digest::of(b""));
        assert!(unpacked("a", 5).is_err(), "never over another file");
    }
}
