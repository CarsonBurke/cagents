use serde::Serialize;
use std::io::{self, Write};

/// Measure compact JSON without retaining its bytes. Stop at the first write
/// that exceeds the caller's limit.
pub(super) fn encoded_len(value: &impl Serialize, limit: usize) -> serde_json::Result<usize> {
    struct Remaining(usize);

    impl Write for Remaining {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let Some(remaining) = self.0.checked_sub(bytes.len()) else {
                return Err(io::ErrorKind::InvalidData.into());
            };
            self.0 = remaining;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut remaining = Remaining(limit);
    serde_json::to_writer(&mut remaining, value)?;
    Ok(limit - remaining.0)
}
