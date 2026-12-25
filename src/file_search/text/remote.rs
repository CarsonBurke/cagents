//! A window's search of the text of another computer's files.
//!
//! The daemon there walks and reads them, and answers once with a bounded
//! result. The window has the text of the files it holds unsaved changes to:
//! it sends only their names, is told where among the matches theirs belong,
//! and finds those itself. What it lists is what a search on that computer
//! would have.
//!
//! [`Request`] and [`Reply`] cross the wire as JSON inside
//! [`SearchText`](crate::terminal_ipc::named::SearchText).

use super::*;
use crate::repository::RepoPath;

/// Far beyond what a person types, for the words and for each choice of
/// files.
const MAX_TERM_BYTES: usize = 4 * 1024;

/// The most files with unsaved changes a window searches around, and the most
/// their names come to.
const MAX_HELD: usize = 1_000;
const MAX_HELD_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub root: PathBuf,
    pub query: String,
    pub options: Options,
    /// The files beneath `root` the window holds unsaved changes to.
    pub held: Vec<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub matches: Vec<Match>,
    /// Those of the request's `held` files a search here looks in, in the
    /// order it lists them.
    pub held: Vec<Held>,
    pub summary: Summary,
}

/// Where the matches of a file the window holds belong.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    /// Its place in the request's `held`.
    pub file: usize,
    /// The place in the reply's `matches` of the first after its own.
    pub before: usize,
}

impl Request {
    /// Refuses what the daemon would, without asking it.
    pub fn new(
        root: &Path,
        query: &str,
        options: &Options,
        buffers: &Buffers,
    ) -> Result<Self, String> {
        let request = Self {
            root: root.to_owned(),
            query: query.to_owned(),
            options: options.clone(),
            // A name that isn't text can't be sent, and isn't searched there.
            held: buffers
                .keys()
                .filter(|path| path.to_str().is_some())
                .cloned()
                .collect(),
        };
        request.check()?;
        Terms::read(query, options)?;
        Ok(request)
    }

    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| error.to_string())
    }

    /// Refuses what no window asks for.
    pub fn decode(request: &str) -> Result<Self, String> {
        let request: Self = serde_json::from_str(request).map_err(|error| error.to_string())?;
        request.check()?;
        Ok(request)
    }

    fn check(&self) -> Result<(), String> {
        if !self.root.is_absolute() {
            return Err("Only an absolute folder can be searched.".into());
        }
        let Options { only, except, .. } = &self.options;
        if [&self.query, only, except]
            .iter()
            .any(|term| term.len() > MAX_TERM_BYTES)
        {
            return Err("That is too long to search for.".into());
        }
        let held: usize = self.held.iter().map(|path| path.as_os_str().len()).sum();
        if self.held.len() > MAX_HELD || held > MAX_HELD_BYTES {
            return Err("Too many files have unsaved changes. Save some of them first.".into());
        }
        Ok(())
    }
}

impl Reply {
    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| error.to_string())
    }

    pub fn decode(reply: &str) -> Result<Self, String> {
        serde_json::from_str(reply).map_err(|error| error.to_string())
    }

    /// Everything found, with the matches in the text the window holds for
    /// `request` where they belong, and no more than one search finds.
    pub fn merge(
        self,
        request: &Request,
        buffers: &Buffers,
        cancellation: &CancellationToken,
    ) -> Result<(Vec<Match>, Outcome), String> {
        self.merge_with_limits(request, buffers, cancellation, Limits::DEFAULT)
    }

    fn merge_with_limits(
        self,
        request: &Request,
        buffers: &Buffers,
        cancellation: &CancellationToken,
        mut limits: Limits,
    ) -> Result<(Vec<Match>, Outcome), String> {
        let Self {
            matches,
            held,
            mut summary,
        } = self;
        let lines = Terms::read(&request.query, &request.options)?.lines;
        let halt = Halt {
            cancellation,
            stopped: AtomicBool::new(false),
        };
        // Each is searched once, whatever the reply says.
        let mut texts: Vec<_> = request
            .held
            .iter()
            .map(|path| Some((path, buffers.get(path)?)))
            .collect();
        let mut held = held.into_iter().peekable();
        let mut merged = Vec::with_capacity(matches.len());
        let mut theirs = matches.into_iter().enumerate();
        loop {
            let next = theirs.next();
            let here = next.as_ref().map_or(usize::MAX, |(index, _)| *index);
            let mut found = Vec::new();
            while let Some(place) = held.next_if(|place| place.before <= here) {
                let Some((path, text)) = texts.get_mut(place.file).and_then(Option::take) else {
                    continue;
                };
                let mut scanned = Scanned::default();
                lines.scan(path, text, limits.matches_per_file, &halt, &mut scanned);
                summary.truncated |= scanned.truncated;
                found.append(&mut scanned.matches);
            }
            if cancellation.is_cancelled() {
                return Ok((Vec::new(), Outcome::Cancelled));
            }
            let last = next.is_none();
            found.extend(next.map(|(_, theirs)| theirs).filter(is_sound));
            for found in found {
                if !limits.admit(&found) {
                    summary.truncated = true;
                    return Ok((merged, Outcome::Complete(summary)));
                }
                merged.push(found);
            }
            if last {
                return Ok((merged, Outcome::Complete(summary)));
            }
        }
    }
}

/// Whether `found` is one a search finds: in a file beneath the folder, and
/// beginning within its snippet.
fn is_sound(found: &Match) -> bool {
    RepoPath::parse(&found.path).is_ok()
        && found.line <= Limits::DEFAULT.file_bytes
        && found.range.start <= found.range.end
        && found
            .range
            .start
            .checked_sub(found.snippet_start)
            .is_some_and(|start| found.snippet.is_char_boundary(start))
}

/// Searches this computer, until it is done or `cancellation` says to stop.
pub fn carry_out(request: &Request, cancellation: &CancellationToken) -> Result<Reply, String> {
    let held: HashMap<_, _> = request
        .held
        .iter()
        .enumerate()
        .map(|(place, path)| (path.as_path(), place))
        .collect();
    let mut reply = Reply::default();
    let outcome = look(
        &request.root,
        &request.query,
        &request.options,
        Unsaved::Held(&held),
        cancellation,
        |found| {
            match found {
                Found::Match(found) => reply.matches.push(found),
                Found::Held(file) => reply.held.push(Held {
                    file,
                    before: reply.matches.len(),
                }),
            }
            ControlFlow::Continue(())
        },
        Limits::DEFAULT,
    )?;
    match outcome {
        Outcome::Complete(summary) => {
            reply.summary = summary;
            Ok(reply)
        }
        Outcome::Cancelled => Err(crate::file_search::CANCELLED.into()),
    }
}

#[cfg(test)]
mod tests;
