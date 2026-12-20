//! Hashes as the lowercase hex that names files, records and locks on disk.

use sha2::digest::Update;
use sha2::{Digest, Sha256};
use std::io;

/// The SHA-256 of `bytes` as lowercase hex.
pub fn sha256_hex(bytes: impl AsRef<[u8]>) -> String {
    hex(&Sha256::digest(bytes))
}

/// `bytes`, usually a finished hash, as lowercase hex: two digits a byte,
/// exactly what `{:x}` wrote for a hash before `digest` 0.11.
pub fn hex(bytes: &[u8]) -> String {
    base16ct::lower::encode_string(bytes)
}

/// An [`io::Write`] that feeds every byte into a hash, so a reader can be
/// hashed with `io::copy`, or a value as a streaming serializer encodes it,
/// without holding the bytes. RustCrypto's hashes stopped implementing
/// `io::Write` themselves in `digest` 0.11.
#[derive(Clone, Debug, Default)]
pub struct DigestWriter<D>(pub D);

impl<D: Update> io::Write for DigestWriter<D> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Saved names must stay exactly what they were before `digest` 0.11, so
    /// these are FIPS 180-2's vectors for "abc" and the empty message.
    #[test]
    fn sha256_encodes_as_the_lowercase_hex_saved_names_use() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn every_byte_is_two_lowercase_digits() {
        assert_eq!(hex(&[0x00, 0x0f, 0xa0, 0xff]), "000fa0ff");
        assert_eq!(hex(&[]), "");
    }

    #[test]
    fn hashes_exactly_what_is_copied_into_it() {
        let bytes = b"a reader hashed in pieces".repeat(1000);
        let mut writer = DigestWriter(Sha256::new());
        let copied = io::copy(&mut bytes.as_slice(), &mut writer).unwrap();
        assert_eq!(copied, bytes.len() as u64);
        assert_eq!(hex(&writer.0.finalize()), sha256_hex(&bytes));
    }
}
