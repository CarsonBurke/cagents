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

pub(super) struct Log {
    file: File,
    decoder: Decoder,
    /// Start of the current block, and its as yet unconsumed prefix.
    start: u64,
    block: Vec<u8>,
    remaining: usize,
    /// Reusable buffer for a line that straddles blocks, filled back to front.
    record: Vec<u8>,
}

impl Log {
    pub(super) fn new(file: File, metadata: &Metadata, decoder: Decoder) -> Result<Self, String> {
        if !metadata.is_file() {
            return Err("The saved conversation log must be a regular file".into());
        }
        Ok(Self {
            file,
            decoder,
            start: metadata.len(),
            block: vec![0; BLOCK_BYTES],
            remaining: 0,
            record: Vec::new(),
        })
    }

    pub(super) fn has_revision(&self, metadata: &Metadata) -> bool {
        self.file
            .metadata()
            .ok()
            .as_ref()
            .and_then(FileRevision::of)
            == FileRevision::of(metadata)
    }

    fn position(&self) -> u64 {
        self.start + self.remaining as u64
    }

    /// Advance to the beginning of the previous line, leaving its byte
    /// offset and body available to the decoder.
    fn line(&mut self, keep: bool) -> Result<Option<u64>, String> {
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

    fn batch(&mut self) -> Result<HistoryPage, String> {
        let start = self.position();
        let mut items: Vec<Item> = Vec::new();
        while start - self.position() < BATCH_BYTES {
            let Some(offset) = self.line(true)? else {
                break;
            };
            let decoded = match &mut self.decoder {
                Decoder::Antigravity => antigravity::items(&self.record, offset),
                Decoder::Muse(decoder) => decoder.items(&self.record, offset),
            };
            items.extend(decoded.into_iter().rev());
        }
        items.reverse();
        Ok((Arc::new(items), self.position() != 0))
    }
}

impl History for Log {
    fn newest(&mut self) -> Result<HistoryPage, String> {
        // Anything after the last newline may still be under construction.
        self.line(false)?;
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
        let mut log = Log::new(file.try_clone().unwrap(), &metadata, Decoder::Antigravity).unwrap();
        writeln!(file, " now committed").unwrap();
        log.line(false).unwrap();

        for (offset, line) in [
            (8 + spanning.len() as u64, "last"),
            (7, &spanning),
            (6, ""),
            (0, "first"),
        ] {
            assert_eq!(log.line(true).unwrap(), Some(offset));
            assert_eq!(log.record, line.as_bytes());
        }
        assert_eq!(log.line(true).unwrap(), None);
    }
}
