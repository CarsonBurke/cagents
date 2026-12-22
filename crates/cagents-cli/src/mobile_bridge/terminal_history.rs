//! What a watched terminal printed above its screen, read back a page at a
//! time.
//!
//! The daemon keeps a scroll position for each of its clients. So the history
//! is read through a client of its own, which scrolls up a screen at a time,
//! and neither the phone's live screen nor any window on the computer moves.
//!
//! The phone holds how far it has read, as a [`Place`]: this connection, the
//! watch and the client that read the page can all be gone by the time it asks
//! for the one above.

use std::{fmt, path::PathBuf, str::FromStr, sync::Arc, thread, time::Instant};

use cagents_mobile_api as api;
use cagents_terminal_client::HostedTerminalHandle;
use crossbeam_channel::{Receiver, Sender, bounded, never, select, unbounded};
use sha2::{Digest, Sha256};

use cagents::{
    mobile::access::Claim,
    model::{HostSessionProof, TerminalId},
    terminal::{RenderSnapshot, TerminalEvent, TerminalSendError},
};

use super::{
    Outbox, bad_request,
    terminal::{MAX_ROW_BYTES, OPEN_TIMEOUT, exited, not_followed, row_text, unavailable},
};

/// How many rows one page has, or a screen more: several of a phone's.
const PAGE_ROWS: usize = 200;
/// The most text one page has, or a screen more.
const PAGE_BYTES: usize = 64 * 1024;
/// How many rows a place is known by, and so how many each screen shares with
/// the one below it.
const PLACE_ROWS: usize = 8;
/// How far above where it was a place is looked for. A terminal that keeps no
/// more rows drops its oldest as it prints, which moves the others up.
const SEARCHED_ROWS: usize = 4096;
/// How often what is on the screen may change while the rows above it are
/// read, before it changes too fast to.
const ATTEMPTS: usize = 4;

/// The history of the terminal a phone watches.
pub(super) struct History {
    requests: Sender<Asked>,
}

impl History {
    pub fn start(
        session: TerminalId,
        socket: PathBuf,
        proof: HostSessionProof,
        claim: Claim,
    ) -> std::io::Result<Self> {
        let (requests, asked) = unbounded::<Asked>();
        thread::Builder::new()
            .name("mobile-history".into())
            .spawn(move || {
                let open = || Reader::open(session, socket.clone(), proof.clone(), claim.clone());
                // The client that read the last page, and the place it is at,
                // which the next request most likely reads on from.
                let mut idle: Option<(Reader, Place)> = None;
                loop {
                    let updates = idle
                        .as_ref()
                        .map_or_else(never, |(reader, _)| reader.updates.clone());
                    let mut request = select! {
                        // Ends with the watch, which holds the sender.
                        recv(asked) -> request => match request {
                            Ok(request) => request,
                            Err(_) => return,
                        },
                        recv(updates) -> update => {
                            // Nothing is being read, but events queue up, and
                            // a full queue ends the connection.
                            idle = idle.filter(|(reader, _)| {
                                update.is_ok() && reader.running().is_ok()
                            });
                            continue;
                        }
                    };
                    // One left waiting at the bottom can hold an old screen,
                    // so the newest is read with a new one.
                    let waited = idle
                        .take()
                        .filter(|(reader, at)| {
                            request.above.as_ref() == Some(at) && reader.running().is_ok()
                        })
                        .map(|(reader, _)| reader);
                    let read = waited.map_or_else(open, Ok).and_then(|reader| {
                        let page = match request.above {
                            Some(place) => reader.page(place)?,
                            None => reader.latest()?,
                        };
                        Ok((reader, page))
                    });
                    request.answer(read.map(|(reader, page)| {
                        idle = page.above.map(|place| (reader, place));
                        page.into()
                    }));
                }
            })?;
        Ok(Self { requests })
    }

    /// Reads the page above `above`, or the newest rows, for the phone's
    /// request `id`, which this answers.
    pub fn read(&self, id: u64, above: Option<Place>, outbox: Outbox) {
        let _ = self.requests.send(Asked {
            id: Some(id),
            above,
            outbox,
        });
    }
}

/// A request for a page. It is answered once, with a refusal if it is dropped.
struct Asked {
    id: Option<u64>,
    above: Option<Place>,
    outbox: Outbox,
}

impl Asked {
    fn answer(&mut self, page: Result<api::TerminalHistory, api::Error>) {
        let Some(id) = self.id.take() else { return };
        match page {
            Ok(page) => self.outbox.send(api::ServerLine::Ok {
                id,
                reply: api::Reply {
                    history: Some(Box::new(page)),
                    ..api::Reply::default()
                },
            }),
            Err(error) => self.outbox.error(Some(id), error),
        }
    }
}

impl Drop for Asked {
    fn drop(&mut self) {
        self.answer(Err(not_followed()));
    }
}

/// The rows at a place aren't in the terminal any more: its output was
/// cleared, or dropped as the oldest, or a new size laid it out anew.
fn gone() -> api::Error {
    api::Error {
        open_url: None,
        code: api::ErrorCode::NotFound,
        message: "The output above this was cleared or laid out anew. Go back to the latest output to read it.".into(),
    }
}

fn refused(error: TerminalSendError) -> api::Error {
    unavailable(format!("The terminal couldn't be scrolled: {error}"))
}

/// Where a page starts, which the next one leads up to: a row by its number,
/// and what it and those right below it say, to know it by when rows dropped
/// above it have changed the number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Place {
    row: u64,
    columns: u16,
    rows: u8,
    says: u64,
}

impl Place {
    /// The first of the `rows` that `frame` shows.
    fn top_of(frame: &RenderSnapshot, rows: &[String]) -> Self {
        // Few enough that a screen above it, which shows them too, has others.
        let known_by = PLACE_ROWS.min(rows.len() / 2);
        Self {
            row: frame.scroll.offset,
            columns: frame.columns,
            rows: known_by as u8,
            says: says(&rows[..known_by]),
        }
    }

    /// Which of the `rows` that `frame` shows it is, if any.
    fn within(&self, frame: &RenderSnapshot, rows: &[String]) -> Option<usize> {
        let last = rows.len().checked_sub(usize::from(self.rows))?;
        let expected = self.row.saturating_sub(frame.scroll.offset);
        let expected = usize::try_from(expected).unwrap_or(last).min(last);
        (0..=expected)
            .rev()
            .find(|&at| says(&rows[at..at + usize::from(self.rows)]) == self.says)
    }
}

fn says(rows: &[String]) -> u64 {
    let mut hash = Sha256::new();
    for row in rows {
        hash.update(row);
        hash.update([0]);
    }
    hash.finalize()
        .iter()
        .take(8)
        .fold(0, |says, &byte| (says << 8) | u64::from(byte))
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            row,
            columns,
            rows,
            says,
        } = self;
        write!(f, "{row}-{columns}-{rows}-{says:x}")
    }
}

impl FromStr for Place {
    type Err = api::Error;

    fn from_str(place: &str) -> Result<Self, api::Error> {
        let parse = || {
            let mut parts = place.split('-');
            let place = Self {
                row: parts.next()?.parse().ok()?,
                columns: parts.next()?.parse().ok()?,
                rows: parts.next()?.parse().ok()?,
                says: u64::from_str_radix(parts.next()?, 16).ok()?,
            };
            parts.next().is_none().then_some(place)
        };
        parse().ok_or_else(|| bad_request("Invalid place in the terminal's output."))
    }
}

/// Rows from top to bottom, and where they start if there are more above.
struct Page {
    columns: u16,
    rows: Vec<String>,
    above: Option<Place>,
}

impl From<Page> for api::TerminalHistory {
    fn from(page: Page) -> Self {
        Self {
            columns: page.columns,
            lines: page.rows,
            above: page.above.map(|place| place.to_string()),
        }
    }
}

/// A client that scrolls through the terminal's rows.
struct Reader {
    handle: HostedTerminalHandle,
    updates: Receiver<()>,
}

impl Reader {
    fn open(
        session: TerminalId,
        socket: PathBuf,
        proof: HostSessionProof,
        claim: Claim,
    ) -> Result<Self, api::Error> {
        let (wake, updates) = bounded(1);
        let handle = HostedTerminalHandle::observe_at(socket, session, proof, claim, move |_| {
            let _ = wake.try_send(());
        })
        .map_err(|error| unavailable(format!("Could not read the terminal: {error}")))?;
        handle
            .wait_until_attached(OPEN_TIMEOUT)
            .map_err(unavailable)?;
        Ok(Self { handle, updates })
    }

    /// The screen, and the rows right above it.
    fn latest(&self) -> Result<Page, api::Error> {
        for _ in 0..ATTEMPTS {
            self.handle.scroll_to_bottom().map_err(refused)?;
            let screen = self.frame(|frame| frame.scroll.offset == frame.scroll.max_offset())?;
            let rows = text(&screen);
            if !screen.scroll.scrollable() {
                return Ok(Page {
                    columns: screen.columns,
                    rows,
                    above: None,
                });
            }
            // An agent draws over the rows on its screen, so they can be gone
            // before the ones above them are read. Those stay as they are.
            if let Some(mut page) = self.above(Place::top_of(&screen, &rows), 1, 0)? {
                page.rows.extend(rows);
                return Ok(page);
            }
        }
        Err(unavailable(
            "The terminal is printing too fast to read back. Try again in a moment.",
        ))
    }

    /// The rows above `place`.
    fn page(&self, place: Place) -> Result<Page, api::Error> {
        self.above(place, PAGE_ROWS, SEARCHED_ROWS)?
            .ok_or_else(gone)
    }

    /// At least `wanted` rows above `place`, if there are that many or they
    /// don't come to [`PAGE_BYTES`] first, and up to a screen more. `None` if
    /// the place isn't where it was, nor in the `searched` rows above that.
    ///
    /// The client has to be below the place, or show it at the top.
    fn above(
        &self,
        mut place: Place,
        wanted: usize,
        searched: usize,
    ) -> Result<Option<Page>, api::Error> {
        let columns = place.columns;
        let mut height = self.frame(|_| true)?.lines.len();
        // The row the next screen has to reach down to, and how many were
        // looked through for the place since it was last seen.
        let (mut down_to, mut strayed) = (place.row, 0);
        // Read from the bottom up, so each screen goes before the last.
        let mut screens = Vec::new();
        let (mut rows, mut bytes) = (0, 0);
        let above = loop {
            if height <= usize::from(place.rows) {
                break None;
            }
            let up_to = down_to
                .saturating_add(u64::from(place.rows))
                .saturating_sub(height as u64);
            self.handle.scroll_to_row(up_to).map_err(refused)?;
            // Above that, when rows were dropped since.
            let frame = self.frame(|frame| frame.scroll.offset <= up_to)?;
            if frame.scroll.alternate_screen {
                return Err(unavailable(
                    "A program is using the whole terminal. What was printed before it can be read once it closes.",
                ));
            }
            if frame.columns != columns {
                break None;
            }
            let mut lines = text(&frame);
            height = lines.len();
            down_to = frame.scroll.offset;
            let first = down_to == 0;
            if let Some(at) = place.within(&frame, &lines) {
                place = Place::top_of(&frame, &lines);
                strayed = 0;
                lines.truncate(at);
                rows += lines.len();
                bytes += lines.iter().map(String::len).sum::<usize>();
                screens.push(lines);
                if first || rows >= wanted || bytes >= PAGE_BYTES {
                    break Some((!first).then_some(place));
                }
            } else {
                strayed += height.saturating_sub(usize::from(place.rows));
                if first || strayed > searched {
                    break None;
                }
            }
        };
        let above = match above {
            Some(above) => above,
            // What was read before the place was lost still counts. Reading
            // on from there says that it was.
            None if rows > 0 => Some(place),
            None => return Ok(None),
        };
        Ok(Some(Page {
            columns,
            rows: screens.into_iter().rev().flatten().collect(),
            above,
        }))
    }

    /// Takes what the terminal told of, and says why it can't be read any
    /// more if it can't.
    fn running(&self) -> Result<(), api::Error> {
        for event in self.handle.events().try_iter() {
            if let TerminalEvent::Exited {
                exit_code, signal, ..
            }
            | TerminalEvent::Completed {
                exit_code, signal, ..
            } = event
            {
                return Err(exited(exit_code, signal.as_deref()));
            }
        }
        // It would connect again by itself, but at the bottom.
        match self.handle.current_attachment() {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(unavailable(
                "The connection to the terminal was lost. Try again.",
            )),
            Err(message) => Err(unavailable(message)),
        }
    }

    /// Waits for a screen that `shows` what was scrolled to.
    fn frame(
        &self,
        shows: impl Fn(&RenderSnapshot) -> bool,
    ) -> Result<Arc<RenderSnapshot>, api::Error> {
        let deadline = Instant::now() + OPEN_TIMEOUT;
        loop {
            self.running()?;
            let frame = self.handle.snapshot();
            if !frame.detached && frame.generation != 0 {
                self.handle.acknowledge_redraw(frame.generation);
                if shows(&frame) {
                    return Ok(frame);
                }
            }
            self.updates.recv_deadline(deadline).map_err(|_| {
                unavailable("The computer did not send the terminal's earlier output in time.")
            })?;
        }
    }
}

fn text(frame: &RenderSnapshot) -> Vec<String> {
    frame
        .lines
        .iter()
        .map(|row| row_text(row, MAX_ROW_BYTES).0)
        .collect()
}

#[cfg(test)]
#[path = "terminal_history_tests.rs"]
mod tests;
