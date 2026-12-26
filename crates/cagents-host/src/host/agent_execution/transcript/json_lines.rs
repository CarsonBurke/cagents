//! Reads committed lines from the end of a saved provider log. One request
//! uses one descriptor and never reads past its opening length.

use super::{FileRevision, History, HistoryPage, antigravity, muse};
use crate::chat::Item;
use std::{
    fs::{File, Metadata},
    os::unix::fs::FileExt as _,
    sync::Arc,
};

const BLOCK_BYTES: usize = 64 * 1024;
const BATCH_BYTES: u64 = 256 * 1024;
const RECORD_BYTES: usize = 32 * 1024 * 1024;

pub(super) enum Decoder {
    Antigravity,
    Muse(muse::Decoder),
}

/// The lines of a file, last first.
pub(super) struct Lines {
    file: File,
    /// Start of the current block, and its as yet unconsumed prefix.
    start: u64,
    block: Vec<u8>,
    remaining: usize,
    /// Reusable buffer for a line that straddles blocks, filled back to front.
    record: Vec<u8>,
}

impl Lines {
    pub(super) fn new(file: File, metadata: &Metadata) -> Result<Self, String> {
        if !metadata.is_file() {
            return Err("The saved conversation log must be a regular file".into());
        }
        Ok(Self {
            file,
            start: metadata.len(),
            block: vec![0; BLOCK_BYTES],
            remaining: 0,
            record: Vec::new(),
        })
    }

    /// How much of the file comes before what was read of it.
    pub(super) fn position(&self) -> u64 {
        self.start + self.remaining as u64
    }

    /// Advance to the beginning of the previous line, leaving its byte
    /// offset and, where it is to `keep` that, its [body](Self::record)
    /// available.
    pub(super) fn line(&mut self, keep: bool) -> Result<Option<u64>, String> {
        if self.position() == 0 {
            return Ok(None);
        }
        self.record.clear();
        let end = self.position();
        loop {
            if self.remaining == 0 {
                if self.start == 0 {
                    self.record.reverse();
                    return Ok(Some(0));
                }
                let previous = self.start.saturating_sub(BLOCK_BYTES as u64);
                self.remaining = (self.start - previous) as usize;
                self.file
                    .read_exact_at(&mut self.block[..self.remaining], previous)
                    .map_err(|error| format!("Cannot read saved conversation log: {error}"))?;
                self.start = previous;
            }
            let unread = &self.block[..self.remaining];
            let delimiter = unread.iter().rposition(|byte| *byte == b'\n');
            let first = delimiter.map_or(0, |position| position + 1);
            if end - (self.start + first as u64) > RECORD_BYTES as u64 {
                return Err("A saved conversation log record is too large to read".into());
            }
            if keep {
                self.record.extend(unread[first..].iter().rev());
            }
            self.remaining = delimiter.unwrap_or(0);
            if delimiter.is_some() {
                self.record.reverse();
                return Ok(Some(self.start + first as u64));
            }
        }
    }

    /// The body of the line read last.
    pub(super) fn record(&self) -> &[u8] {
        &self.record
    }
}

pub(super) struct Log {
    lines: Lines,
    decoder: Decoder,
}

impl Log {
    pub(super) fn new(file: File, metadata: &Metadata, decoder: Decoder) -> Result<Self, String> {
        Ok(Self {
            lines: Lines::new(file, metadata)?,
            decoder,
        })
    }

    pub(super) fn has_revision(&self, metadata: &Metadata) -> bool {
        self.lines
            .file
            .metadata()
            .ok()
            .as_ref()
            .and_then(FileRevision::of)
            == FileRevision::of(metadata)
    }

    fn batch(&mut self) -> Result<HistoryPage, String> {
        let start = self.lines.position();
        let mut items: Vec<Item> = Vec::new();
        while start - self.lines.position() < BATCH_BYTES {
            let Some(offset) = self.lines.line(true)? else {
                break;
            };
            let decoded = match &mut self.decoder {
                Decoder::Antigravity => antigravity::items(self.lines.record(), offset),
                Decoder::Muse(decoder) => decoder.items(self.lines.record(), offset),
            };
            items.extend(decoded.into_iter().rev());
        }
        items.reverse();
        Ok((Arc::new(items), self.lines.position() != 0))
    }
}

impl History for Log {
    fn newest(&mut self) -> Result<HistoryPage, String> {
        // Anything after the last newline may still be under construction.
        self.lines.line(false)?;
        self.batch()
    }

    fn earlier(&mut self) -> Result<HistoryPage, String> {
        self.batch()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn reads_backwards_across_blocks_without_the_uncommitted_tail() {
        let mut file = tempfile::tempfile().unwrap();
        let spanning = "x".repeat(BLOCK_BYTES + 31);
        write!(file, "first\n\n{spanning}\nlast\npartial").unwrap();
        let metadata = file.metadata().unwrap();
        let mut lines = Lines::new(file.try_clone().unwrap(), &metadata).unwrap();
        writeln!(file, " now committed").unwrap();
        lines.line(false).unwrap();

        for (offset, line) in [
            (8 + spanning.len() as u64, "last"),
            (7, &spanning),
            (6, ""),
            (0, "first"),
        ] {
            assert_eq!(lines.line(true).unwrap(), Some(offset));
            assert_eq!(lines.record(), line.as_bytes());
        }
        assert_eq!(lines.line(true).unwrap(), None);
    }
}
