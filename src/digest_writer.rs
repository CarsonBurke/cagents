use sha2::digest::Update;
use std::io;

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
    use super::DigestWriter;
    use sha2::{Digest, Sha256};

    #[test]
    fn hashes_exactly_what_is_copied_into_it() {
        let bytes = b"a reader hashed in pieces".repeat(1000);
        let mut writer = DigestWriter(Sha256::new());
        let copied = std::io::copy(&mut bytes.as_slice(), &mut writer).unwrap();
        assert_eq!(copied, bytes.len() as u64);
        assert_eq!(writer.0.finalize(), Sha256::digest(&bytes));
    }

    /// Digests name files and records on disk as lowercase hex, so the
    /// encoding must stay exactly what `{:x}` produced before `digest` 0.11:
    /// FIPS 180-2's "abc" vector, two digits a byte.
    #[test]
    fn digests_encode_as_the_lowercase_hex_saved_names_use() {
        assert_eq!(
            base16ct::lower::encode_string(&Sha256::digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
