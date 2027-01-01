//! A conversation that no agent runs, read from Antigravity's database.
//!
//! `agy` keeps one database for each conversation, with a row for each step,
//! and also writes steps to a log. The database is what is read: the log lacks
//! some of the steps, and says of none which call it was.
//!
//! A page is some of the steps, the newest first, shown by the parser that
//! takes a replay. What that parser would know by then from the steps before
//! the page is found without showing those.
use super::super::{
    SavedTranscript, SetupError, TransportSpec,
    saved_database::{self, Change, Stamp},
};
use super::saved_steps::{ERROR_MESSAGE, GENERIC, PLANNER_RESPONSE, SavedStep, USER_INPUT};
use super::*;
use rusqlite::{Connection, Row, params};
use sha2::{Digest as _, Sha256};

/// How many steps make a page, unless they are long.
const PAGE_STEPS: usize = 256;
/// How much the steps of a page have in them, unless a single one has more.
const PAGE_BYTES: usize = 4 * 1024 * 1024;
/// How often a page is read again because `agy` moved its log meanwhile.
const ATTEMPTS: usize = 3;

const REPLACED: &str = "The saved conversation is now another";

/// Where `launch` resumes its conversation: its account's folder, and its ID.
fn conversation(launch: &Launch) -> Result<(PathBuf, String), SetupError> {
    let id = launch
        .session_id
        .as_deref()
        .and_then(|id| uuid::Uuid::try_parse(id).ok())
        .ok_or("The Antigravity conversation has no confirmed session ID")?;
    crate::agent::antigravity::selected_home(&launch.recipe.arguments)?;
    let home = crate::agent::Provider::Antigravity
        .session_root(&launch.recipe)
        .ok_or("Antigravity's account folder is unknown")?;
    Ok((home, id.to_string()))
}

/// Finds the database of the conversation `launch` resumes.
pub(in super::super) fn saved_transcript(launch: &Launch) -> Result<SavedTranscript, SetupError> {
    let (home, id) = conversation(launch)?;
    let name = PathBuf::from("conversations").join(format!("{id}.db"));
    saved_database::beneath(&home, &name)
        .map(|found| found.map_or(SavedTranscript::Missing, SavedTranscript::Database))
        .map_err(|error| SetupError::Unavailable(error.to_string()))
}

/// Something the person wrote.
struct Asked {
    step: i64,
    /// How many items the parser had numbered before it.
    numbered: u64,
    /// Nothing shows between it and what they wrote before, so both are read
    /// as one text and are on one page.
    joined: bool,
}

/// One reading of the database.
struct Steps {
    connection: Connection,
    stamp: Stamp,
    asked: Vec<Asked>,
    /// How many items the parser numbers in all of it.
    numbered: u64,
    /// The newest step before the page read last by which it was known whether
    /// the agent had written anything since the person did, and that.
    spoken: Option<(i64, bool)>,
}

/// A step, and the digest of what it holds.
type Held = (i64, [u8; 32]);

struct Page {
    oldest: Held,
    steps: Vec<SavedStep>,
    numbered: u64,
    spoken: bool,
    has_earlier: bool,
    /// When its last item came, where that is known.
    at: Option<u64>,
}

fn step(row: &Row<'_>) -> rusqlite::Result<SavedStep> {
    // The only way of writing a step that this can read.
    let format: i64 = row.get(3)?;
    if format != 0 {
        return Err(rusqlite::Error::IntegralValueOutOfRange(3, format));
    }
    Ok(SavedStep {
        index: row.get(0)?,
        kind: row.get(1)?,
        payload: row
            .get_ref(2)?
            .as_blob_or_null()?
            .unwrap_or_default()
            .to_owned(),
    })
}

impl Steps {
    fn open(path: &Path, folder: &Path) -> Result<Self, String> {
        let stamp = Stamp::of(path).map_err(|error| error.to_string())?;
        let connection = saved_database::open(path, &stamp)?;
        let mut steps = Self {
            connection,
            stamp,
            asked: Vec::new(),
            numbered: 0,
            spoken: None,
        };
        steps
            .find_asked(folder)
            .map_err(|error| error.to_string())?;
        Ok(steps)
    }

    fn find_asked(&mut self, folder: &Path) -> rusqlite::Result<()> {
        // Numbers what the person wrote as the parser does, which goes by
        // everything they wrote before.
        let mut parser = Acp::new(&antigravity::PROFILE);
        let mut statement = self.connection.prepare(
            "SELECT idx, step_type, step_payload, step_format FROM steps WHERE step_type = ?1 ORDER BY idx",
        )?;
        let mut asked: Vec<Asked> = Vec::new();
        for found in statement.query_map([USER_INPUT], step)? {
            let found = found?;
            if parser.segment.is_some()
                && let Some(last) = asked.last()
                && self.shows_between(last.step, found.index, folder)?
            {
                parser.segment = None;
            }
            asked.push(Asked {
                step: found.index,
                numbered: parser.next_item,
                joined: parser.segment.is_some(),
            });
            parser.replay = Some(history::Replay::default());
            for update in found.updates(folder, &mut false) {
                parser.update(&json!({ "update": update }), &mut Step::default());
            }
        }
        self.numbered = parser.next_item;
        self.asked = asked;
        Ok(())
    }

    /// Whether anything shows after the step `from` and before the step `to`.
    fn shows_between(&self, from: i64, to: i64, folder: &Path) -> rusqlite::Result<bool> {
        let mut statement = self.connection.prepare_cached(
            "SELECT idx, step_type, step_payload, step_format FROM steps WHERE idx > ?1 AND idx < ?2
             ORDER BY idx",
        )?;
        for step in statement.query_map([from, to], step)? {
            if !step?.updates(folder, &mut false).is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the agent has written anything between what the person last
    /// wrote and the step `start`.
    fn spoken_before(&mut self, start: i64) -> rusqlite::Result<bool> {
        if let Some((step, spoken)) = self.spoken
            && step < start
        {
            return Ok(spoken);
        }
        let mut found = (i64::MIN, false);
        {
            let mut statement = self.connection.prepare_cached(
                "SELECT idx, step_type, step_payload, step_format FROM steps
                 WHERE idx < ?1 AND step_type IN (?2, ?3) ORDER BY idx DESC",
            )?;
            for step in statement.query_map([start, USER_INPUT, PLANNER_RESPONSE], step)? {
                let step = step?;
                if step.kind == USER_INPUT || step.speaks() {
                    found = (step.index, step.kind != USER_INPUT);
                    break;
                }
            }
        }
        self.spoken = Some(found);
        Ok(found.1)
    }

    /// Where the page of the steps before `end` starts, with `most` steps in it.
    fn start(&self, end: i64, most: usize) -> rusqlite::Result<Option<i64>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT idx, ifnull(length(step_payload), 0) FROM steps WHERE idx < ?1
             ORDER BY idx DESC",
        )?;
        let mut rows = statement.query([end])?;
        let (mut start, mut count, mut bytes) = (None, 0, 0_usize);
        while let Some(row) = rows.next()? {
            let index: i64 = row.get(0)?;
            bytes = bytes.saturating_add(row.get::<_, usize>(1)?);
            count += 1;
            let full = count > most || (count > 1 && bytes > PAGE_BYTES);
            // What the person wrote in one go stays together.
            if full && start.is_some_and(|start| !self.goes_on(start)) {
                break;
            }
            start = Some(index);
        }
        Ok(start)
    }

    /// Whether `step` comes inside of what the person wrote in one go: what
    /// they wrote there or next goes on from what they wrote before it.
    fn goes_on(&self, step: i64) -> bool {
        let next = self.asked.partition_point(|asked| asked.step < step);
        self.asked.get(next).is_some_and(|asked| asked.joined)
    }

    /// The page of the steps before `end`, with `most` of them.
    fn page(&mut self, end: i64, most: usize) -> rusqlite::Result<Option<Page>> {
        let Some(start) = self.start(end, most)? else {
            return Ok(None);
        };
        let asked = self.asked.partition_point(|asked| asked.step < start);
        let numbered = self
            .asked
            .get(asked)
            .map_or(self.numbered, |asked| asked.numbered);
        let spoken = self.spoken_before(start)?;
        let steps = self
            .connection
            .prepare_cached(
                "SELECT idx, step_type, step_payload, step_format FROM steps WHERE idx >= ?1 AND idx < ?2
                 ORDER BY idx",
            )?
            .query_map([start, end], step)?
            .collect::<Result<_, _>>()?;
        let has_earlier = self.connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM steps WHERE idx < ?1 AND step_type IN (?2, ?3, ?4, ?5))",
            [start, USER_INPUT, PLANNER_RESPONSE, ERROR_MESSAGE, GENERIC],
            |row| row.get(0),
        )?;
        Ok(Some(Page {
            oldest: (start, self.sum(start)?),
            steps,
            numbered,
            spoken,
            has_earlier,
            at: None,
        }))
    }

    /// When the latest step ended, in Unix milliseconds.
    fn last_active(&self) -> Option<u64> {
        self.connection
            .query_row(
                "SELECT metadata FROM steps ORDER BY idx DESC LIMIT 1",
                [],
                |row| Ok(subagent_records::step_time(row.get_ref(0)?.as_blob()?)),
            )
            .ok()?
    }

    /// What `step` holds, to tell another conversation from this one by.
    fn sum(&self, step: i64) -> rusqlite::Result<[u8; 32]> {
        self.connection.query_row(
            "SELECT step_payload FROM steps WHERE idx = ?1",
            params![step],
            |row| {
                let payload = row.get_ref(0)?.as_blob_or_null()?.unwrap_or_default();
                Ok(Sha256::digest(payload).into())
            },
        )
    }
}

/// A reader of the conversation's pages, the newest first.
struct SavedHistory {
    path: PathBuf,
    home: PathBuf,
    folder: PathBuf,
    session: String,
    questions: Option<antigravity_records::Records>,
    page_steps: usize,
    steps: Option<Steps>,
    /// The oldest step read.
    oldest: Option<Held>,
}

impl SavedHistory {
    /// Reads the page before those that were read. `agy` may move its log into
    /// the database meanwhile, which leaves the steps as they were but not
    /// where they are read from, so they are then read anew.
    fn read(&mut self) -> Result<Option<Page>, String> {
        let mut failure = None;
        for _ in 0..ATTEMPTS {
            let read = self.read_once();
            let holds = self
                .steps
                .as_ref()
                .is_some_and(|steps| steps.stamp.change(&self.path) != Change::Replaced);
            match read {
                Ok(read) if holds => {
                    self.oldest = read.as_ref().map(|read| read.oldest).or(self.oldest);
                    return Ok(read);
                }
                // Nothing went wrong but that it changed.
                Ok(_) => failure = None,
                Err(error) => failure = Some(error),
            }
            self.steps = None;
        }
        Err(failure.unwrap_or_else(|| "The saved conversation keeps changing".into()))
    }

    fn read_once(&mut self) -> Result<Option<Page>, String> {
        let steps = match &mut self.steps {
            Some(steps) => steps,
            none => {
                let steps = none.insert(Steps::open(&self.path, &self.folder)?);
                if let Some((oldest, sum)) = self.oldest
                    && steps.sum(oldest) != Ok(sum)
                {
                    return Err(REPLACED.into());
                }
                steps
            }
        };
        let newest = self.oldest.is_none();
        let end = self.oldest.map_or(i64::MAX, |(oldest, _)| oldest);
        let read = steps.page(end, self.page_steps).map(|page| {
            page.map(|page| Page {
                // A replay says no times. It is known when the conversation
                // was last at work, which is when its end came.
                at: newest.then(|| steps.last_active()).flatten(),
                ..page
            })
        });
        read.map_err(|error| error.to_string())
    }

    fn page(&mut self) -> Result<Event, String> {
        loop {
            let Some(page) = self.read()? else {
                return Ok(Event::History {
                    items: Vec::new(),
                    has_earlier: false,
                    unfetched: None,
                });
            };
            let (has_earlier, at) = (page.has_earlier, page.at);
            let mut items = self.show(page);
            if items.is_empty() && has_earlier {
                continue;
            }
            if let Some(last) = items.last_mut() {
                last.at = at;
            }
            return Ok(Event::History {
                items,
                has_earlier,
                unfetched: None,
            });
        }
    }

    fn show(&self, page: Page) -> Vec<Item> {
        let mut parser = Acp {
            session: Some(self.session.clone()),
            resume: Some(self.session.clone()),
            antigravity_records: self.questions.clone(),
            replay: Some(history::Replay::default()),
            next_item: page.numbered,
            ..Acp::new(&antigravity::PROFILE)
        };
        let mut spoken = page.spoken;
        for step in page.steps {
            for update in step.updates(&self.folder, &mut spoken) {
                parser.update(&json!({ "update": update }), &mut Step::default());
            }
            let Some(replay) = &mut parser.replay else {
                continue;
            };
            for (index, path) in step.pictures(&self.home).into_iter().enumerate() {
                // It has a name apart from those the parser counts, as a
                // replay has no such item.
                replay.absorb(Event::Item(Item {
                    started_at: None,
                    id: format!("acp-image:step-{}:{index}", step.index),
                    role: Role::User,
                    content: ItemContent::Image {
                        path,
                        description: "Image".into(),
                        reference: None,
                        steered: false,
                    },
                    at: None,
                }));
            }
        }
        parser
            .replay
            .take()
            .map(|replay| replay.finish().0)
            .unwrap_or_default()
    }
}

impl Adapter for SavedHistory {
    fn initialize(&mut self) -> Result<Step, String> {
        self.initialize_for_start()
            .map_err(|error| error.to_string())
    }

    fn initialize_for_start(&mut self) -> Result<Step, SetupError> {
        Ok(Step {
            events: vec![
                self.page().map_err(SetupError::Unavailable)?,
                Event::Session {
                    id: self.session.clone(),
                    title: None,
                },
                Event::ReadOnlyHistory {
                    reason: chat::ReadOnlyReason::NOT_STARTED.into(),
                },
                Event::Exited { code: None },
            ],
            ..Step::default()
        })
    }

    fn command(&mut self, command: Command) -> Result<Step, String> {
        match command {
            Command::LoadEarlier => Ok(Step {
                events: vec![self.page()?],
                ..Step::default()
            }),
            Command::Refresh => Ok(Step::default()),
            _ => Err("The saved Antigravity conversation is read-only".into()),
        }
    }

    fn receive(&mut self, _: Value) -> Result<Step, String> {
        Err("The saved Antigravity conversation has no provider connection".into())
    }
}

fn reader(launch: &Launch) -> Result<SavedHistory, SetupError> {
    let SavedTranscript::Database(path) = saved_transcript(launch)? else {
        return Err(SetupError::Unavailable(
            "Antigravity's saved conversation is missing".into(),
        ));
    };
    let (home, session) = conversation(launch)?;
    Ok(SavedHistory {
        path,
        home,
        folder: launch.recipe.working_directory.clone(),
        session,
        questions: antigravity_records::Records::for_launch(&launch.recipe),
        page_steps: PAGE_STEPS,
        steps: None,
        oldest: None,
    })
}

/// Reads the conversation's pages without starting Antigravity.
pub(in super::super) fn create_history_pages(
    launch: &Launch,
) -> Result<(ProcessSpec, Box<dyn Adapter>), SetupError> {
    let reader = reader(launch)?;
    let mut spec = ProcessSpec::from(&launch.recipe);
    spec.transport = TransportSpec::History;
    Ok((spec, Box::new(reader)))
}

#[cfg(test)]
#[path = "tests/saved_fixture.rs"]
pub(in crate::chat) mod fixture;
#[cfg(test)]
#[path = "tests/saved_history.rs"]
mod tests;
