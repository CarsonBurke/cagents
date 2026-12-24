//! Local receipts for confirmed stops missing from Claude Code's transcript.
use super::saved;
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, io, path::Path};

const RECENT_CARRIERS: usize = 8;
const MAX_ID_BYTES: usize = 256;

#[derive(Default)]
pub(super) struct Carriers {
    first: Option<String>,
    recent: VecDeque<String>,
}

impl Carriers {
    pub(super) fn observe(&mut self, id: &str) {
        if id.is_empty() || id.len() > MAX_ID_BYTES || self.recent.back().is_some_and(|s| s == id) {
            return;
        }
        self.first.get_or_insert_with(|| id.to_owned());
        if self.recent.len() == RECENT_CARRIERS {
            self.recent.pop_front();
        }
        self.recent.push_back(id.to_owned());
    }

    pub(super) fn finish(self, id: String, prompt: Option<&str>) -> Receipt {
        let prompt = prompt.filter(|id| !id.is_empty() && id.len() <= MAX_ID_BYTES);
        Receipt {
            id,
            anchors: self
                .recent
                .into_iter()
                .rev()
                .chain(self.first)
                .chain(prompt.map(str::to_owned))
                .collect(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Receipt {
    pub(super) id: String,
    /// Newest first, with the opening prompt as a fallback when the last
    /// frames were streamed without saving them.
    pub(super) anchors: Vec<String>,
}

impl saved::Fact for Receipt {
    const KIND: &'static str = saved::STOP_MARKERS;
    const LABEL: &'static str = "Claude stop marker";
    fn validate_scope(scope: &str) -> Result<(), String> {
        super::validate_id(scope)
    }
    fn identity(&self) -> String {
        self.id.clone()
    }
}

pub(super) fn save(
    root: &Path,
    session: &str,
    receipt: &Receipt,
    source: Option<&saved::Source>,
) -> io::Result<()> {
    if receipt.anchors.is_empty() {
        return Ok(());
    }
    saved::save(root, session, receipt, source)
}

pub(super) fn load(root: &Path, session: &str) -> io::Result<Vec<Receipt>> {
    saved::load(root, session)
}
