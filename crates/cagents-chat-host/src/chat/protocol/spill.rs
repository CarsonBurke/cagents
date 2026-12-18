//! Bounded in-memory body cache with private unlinked disk spillover shared
//! across chat protocol adapters.
//!
//! Keeps hot tool payloads resident up to [`RESIDENT_BYTES`] per adapter and
//! spills overflow to an unnamed `/var/tmp` file (outside RAM-backed `TMPDIR`),
//! reusing freed gaps and trimming the file tail as calls expire or are
//! replaced.
use serde::{Serialize, de::DeserializeOwned};
use std::{cell::Cell, fs::File, io, ops::Range, os::unix::fs::FileExt};

pub(super) const RESIDENT_BYTES: usize = 2 * 1024 * 1024;
const SPILL_BYTES: u64 = 2 * 1024 * 1024 * 1024;

pub(super) struct Bodies {
    pub(super) resident_bytes: usize,
    spill: Option<Spill>,
    warned: Cell<bool>,
    label: &'static str,
}

impl Default for Bodies {
    fn default() -> Self {
        Self::new("Chat")
    }
}

pub(super) enum Body<T> {
    Resident { value: T, bytes: usize },
    Spilled(Region),
    Unavailable,
}

impl<T: Default> Default for Body<T> {
    fn default() -> Self {
        Self::Resident {
            value: T::default(),
            bytes: 0,
        }
    }
}

impl<T> Body<T> {
    fn resident_bytes(&self) -> usize {
        match self {
            Self::Resident { bytes, .. } => *bytes,
            Self::Spilled(_) | Self::Unavailable => 0,
        }
    }

    pub(super) fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable)
    }

    #[cfg(test)]
    pub(super) fn is_spilled(&self) -> bool {
        matches!(self, Self::Spilled(_))
    }
}

impl Bodies {
    pub(super) fn new(label: &'static str) -> Self {
        Self {
            resident_bytes: 0,
            spill: None,
            warned: Cell::new(false),
            label,
        }
    }

    pub(super) fn save<T: Clone + Serialize>(
        &mut self,
        value: &T,
        bytes: usize,
        replacing: Option<&Body<T>>,
    ) -> Body<T> {
        // The caller releases the old value when it replaces the entry.
        let replaced = replacing.map_or(0, Body::resident_bytes);
        if bytes <= RESIDENT_BYTES - (self.resident_bytes - replaced) {
            self.resident_bytes += bytes;
            return Body::Resident {
                value: value.clone(),
                bytes,
            };
        }
        match self.save_to_spill(value) {
            Ok(region) => Body::Spilled(region),
            Err(error) => {
                self.warn(error);
                Body::Unavailable
            }
        }
    }

    /// Saves `value` into `slot` and releases whatever `slot` previously held.
    pub(super) fn replace<T: Clone + Serialize>(
        &mut self,
        slot: &mut Body<T>,
        value: &T,
        bytes: usize,
    ) {
        let next = self.save(value, bytes, Some(slot));
        let previous = std::mem::replace(slot, next);
        self.remove(previous);
    }

    fn save_to_spill(&mut self, value: &impl Serialize) -> Result<Region, String> {
        let bytes = postcard::to_stdvec(value).map_err(|error| error.to_string())?;
        if self.spill.is_none() {
            self.spill = Some(Spill::open(self.label).map_err(|error| error.to_string())?);
        }
        self.spill
            .as_mut()
            .unwrap()
            .save(&bytes)
            .map_err(|error| error.to_string())
    }

    pub(super) fn load<T: Clone + DeserializeOwned>(&self, body: &Body<T>) -> Option<T> {
        match body {
            Body::Resident { value, .. } => Some(value.clone()),
            Body::Unavailable => None,
            Body::Spilled(region) => {
                let mut bytes = vec![0; region.len];
                if let Err(error) = self
                    .spill
                    .as_ref()
                    .unwrap()
                    .file
                    .read_exact_at(&mut bytes, region.start)
                {
                    self.warn(error);
                    return None;
                }
                postcard::from_bytes(&bytes)
                    .map_err(|error| self.warn(error))
                    .ok()
            }
        }
    }

    pub(super) fn remove<T>(&mut self, body: Body<T>) {
        match body {
            Body::Resident { bytes, .. } => self.resident_bytes -= bytes,
            Body::Spilled(region) => {
                if let Err(error) = self.spill.as_mut().unwrap().remove(region) {
                    self.warn(error);
                }
            }
            Body::Unavailable => {}
        }
    }

    fn warn(&self, error: impl std::fmt::Display) {
        if !self.warned.replace(true) {
            tracing::warn!(
                %error,
                adapter = self.label,
                "tool body cache temporarily unavailable"
            );
        }
    }

    #[cfg(test)]
    pub(super) fn exhaust_spill(&mut self) {
        // Exercise a full spill without allocating a file of this size.
        let mut spill = Spill::open(self.label).unwrap();
        spill.end = SPILL_BYTES;
        self.spill = Some(spill);
    }

    #[cfg(test)]
    pub(super) fn truncate_spill(&self) {
        self.spill.as_ref().unwrap().file.set_len(0).unwrap();
    }
}

pub(super) struct Region {
    start: u64,
    len: usize,
}

struct Spill {
    file: File,
    end: u64,
    label: &'static str,
    /// Sorted, coalesced gaps in the file. Each is separated by a live body.
    free: Vec<Range<u64>>,
}

impl Spill {
    fn open(label: &'static str) -> io::Result<Self> {
        // Keep this outside TMPDIR, which may be a RAM-backed filesystem.
        // The unnamed file is private and disappears even on process exit.
        Ok(Self {
            file: tempfile::tempfile_in("/var/tmp")?,
            end: 0,
            label,
            free: Vec::new(),
        })
    }

    fn save(&mut self, bytes: &[u8]) -> io::Result<Region> {
        let len = bytes.len() as u64;
        let gap = self
            .free
            .iter()
            .position(|range| range.end - range.start >= len);
        let start = gap.map_or(self.end, |index| self.free[index].start);
        let end = start + len;
        if end > SPILL_BYTES {
            return Err(io::Error::other(format!(
                "{} tool body spill reached 2 GiB",
                self.label
            )));
        }
        self.file.write_all_at(bytes, start)?;
        if let Some(index) = gap {
            if end == self.free[index].end {
                self.free.remove(index);
            } else {
                self.free[index].start = end;
            }
        } else {
            self.end = end;
        }
        Ok(Region {
            start,
            len: bytes.len(),
        })
    }

    fn remove(&mut self, region: Region) -> io::Result<()> {
        let mut range = region.start..region.start + region.len as u64;
        let mut index = self.free.partition_point(|gap| gap.start < range.start);
        if index > 0 && self.free[index - 1].end == range.start {
            index -= 1;
            range.start = self.free.remove(index).start;
        }
        if self
            .free
            .get(index)
            .is_some_and(|gap| gap.start == range.end)
        {
            range.end = self.free.remove(index).end;
        }
        if range.end == self.end {
            self.end = range.start;
            self.file.set_len(self.end)?;
        } else {
            self.free.insert(index, range);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spill_reuses_gaps_and_trims_the_tail_without_moving_live_bodies() {
        let mut spill = Spill::open("test").unwrap();
        let first = spill.save(b"head").unwrap();
        let second = spill.save(b"next").unwrap();
        let third = spill.save(b"body").unwrap();
        let last = spill.save(b"last").unwrap();

        spill.remove(third).unwrap();
        spill.remove(second).unwrap();
        let reused = spill.save(b"reused").unwrap();
        assert_eq!(reused.start, 4);
        let mut bytes = [0; 4];
        spill.file.read_exact_at(&mut bytes, last.start).unwrap();
        assert_eq!(&bytes, b"last");

        spill.remove(last).unwrap();
        assert_eq!(spill.file.metadata().unwrap().len(), 10);
        spill.remove(reused).unwrap();
        spill.remove(first).unwrap();
        assert_eq!(spill.file.metadata().unwrap().len(), 0);
    }

    #[test]
    fn bodies_replace_tracks_resident_budget_and_spills_overflow() {
        let mut bodies = Bodies::new("test");
        let mut first = Body::<String>::default();
        let mut second = Body::<String>::default();
        let big = "a".repeat(RESIDENT_BYTES / 2 + 128);
        let big_len = big.len();
        bodies.replace(&mut first, &big, big_len);
        assert_eq!(bodies.resident_bytes, big_len);
        assert!(!first.is_spilled());

        bodies.replace(&mut second, &big, big_len);
        assert_eq!(bodies.resident_bytes, big_len);
        assert!(second.is_spilled());
        assert_eq!(bodies.load(&second).as_deref(), Some(big.as_str()));

        bodies.remove(first);
        assert_eq!(bodies.resident_bytes, 0);
        bodies.remove(second);
    }
}
