//! `cagents transcript --follow`: a conversation's entries as they are saved.
use super::*;
use cagents::agent_execution::transcript::NO_SESSION;
use std::{collections::HashSet, io::Write};

/// Between reads of the newest page.
const INTERVAL: Duration = Duration::from_secs(2);
/// Reads in a row that must find the tools ending a conversation unchanged
/// before they are shown while no turn is known to run. A run of tools keeps
/// its ID as it grows, so one shown early would never show the rest, and a
/// terminal session's state can trail its transcript by half a minute.
const QUIET_READS: usize = 15;
/// Pages read back at once to find the last entry printed. A conversation
/// that gained more than this in one interval had its history rewritten.
const MAX_BACK: usize = 32;

/// Why following stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Ended {
    Exited,
    Closed,
}

pub(super) fn print(
    query: Query,
    selected: &[String],
    read: impl FnMut(&Query) -> Result<Page, AppError>,
) -> Result<CommandOutput, AppError> {
    let human = super::super::human_output();
    let detail = super::super::fields::Detail::of(selected);
    let full = query.full;
    let named = query.session.clone();
    let mut started = false;
    let mut out = std::io::stdout().lock();
    let ended = follow(
        query,
        read,
        |page, entries| {
            let mut text = String::new();
            if human && !started {
                text.push_str(&heading(&page.session, &named, sessions::now_ms()));
                text.push('\n');
            }
            started = true;
            for entry in entries {
                if human {
                    text.push_str(&format!("\n{}\n", render(entry, full)));
                    continue;
                }
                let mut row = entry_json(entry, detail);
                if !selected.is_empty() {
                    row = super::super::fields::select(vec![row], selected).remove(0);
                }
                text.push_str(&format!("{row}\n"));
            }
            out.write_all(text.as_bytes())
                .and_then(|()| out.flush())
                .or_else(|error| match error.kind() {
                    std::io::ErrorKind::BrokenPipe => leave(),
                    _ => Err(AppError::new("output", error)),
                })
        },
        || {
            if output_closes_within(INTERVAL) {
                leave();
            }
        },
    )?;
    Ok(CommandOutput {
        command: "transcript",
        data: json!({ "ended": ended }),
        human: match ended {
            Ended::Exited => "\nThe session's provider has exited.",
            Ended::Closed => "\nThe session was closed.",
        }
        .into(),
    })
}

/// Ends the command quietly once nothing reads its output, such as after
/// `| head`, where there is nobody left to tell why it ended.
fn leave() -> ! {
    std::process::exit(0)
}

/// Waits `time`, or less if whatever reads this process's output goes away.
/// Whether it did.
fn output_closes_within(time: Duration) -> bool {
    let mut output = libc::pollfd {
        fd: libc::STDOUT_FILENO,
        // Asks for nothing: only a hangup or an error ends the wait early.
        events: 0,
        revents: 0,
    };
    let started = std::time::Instant::now();
    let milliseconds = i32::try_from(time.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: `output` is one valid pollfd for the length of the call.
    let answered = unsafe { libc::poll(&raw mut output, 1, milliseconds) } > 0;
    if answered && output.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
        return true;
    }
    // Darwin can refuse to watch a device, and a signal cuts the wait short.
    std::thread::sleep(time.saturating_sub(started.elapsed()));
    false
}

/// Shows the page `query` names, then each entry added after it, until the
/// session exits or is closed.
fn follow(
    mut query: Query,
    mut read: impl FnMut(&Query) -> Result<Page, AppError>,
    mut show: impl FnMut(&Page, &[Entry]) -> Result<(), AppError>,
    mut pause: impl FnMut(),
) -> Result<Ended, AppError> {
    let mut page = read(&query)?;
    // Whichever way it was named, such as `parent`, it stays this session.
    query.session = page.session.session.id.to_string();
    let mut shown = HashSet::new();
    let mut first = true;
    let mut exited = false;
    // The entries held back as they may still change, and the reads that
    // have found them so.
    let mut held: (Vec<Entry>, usize) = (Vec::new(), 0);
    loop {
        let open = &page.entries[settled(&page)..];
        if open == held.0 {
            held.1 += 1;
        } else {
            held = (open.to_vec(), 1);
        }
        let quiet = !in_turn(&page) && held.1 >= QUIET_READS;
        let kept = if quiet || page.session.exited {
            0
        } else {
            held.0.len()
        };
        let new = unshown(&page.entries[..page.entries.len() - kept], &shown);
        if first || !new.is_empty() {
            show(&page, new)?;
            shown.extend(new.iter().map(|entry| entry.id.clone()));
        }
        first = false;
        // What a provider wrote as it exited may follow the exit.
        if exited && page.session.exited {
            return Ok(Ended::Exited);
        }
        exited = page.session.exited;
        pause();
        page = match latest(&query, &shown, &mut read) {
            Ok(page) => page,
            Err(error) if error.message.contains(NO_SESSION) => {
                // Nothing can change what was still held back.
                let rest = unshown(&page.entries, &shown);
                if !rest.is_empty() {
                    show(&page, rest)?;
                }
                return Ok(Ended::Closed);
            }
            Err(error) => return Err(error),
        };
    }
}

/// What of `entries` follows the last of them already shown.
fn unshown<'a>(entries: &'a [Entry], shown: &HashSet<String>) -> &'a [Entry] {
    let from = entries
        .iter()
        .rposition(|entry| shown.contains(&entry.id))
        .map_or(0, |last| last + 1);
    &entries[from..]
}

/// The newest entries, back to the last one of `shown`.
fn latest(
    query: &Query,
    shown: &HashSet<String>,
    read: &mut impl FnMut(&Query) -> Result<Page, AppError>,
) -> Result<Page, AppError> {
    let mut page = read(query)?;
    if shown.is_empty() {
        return Ok(page);
    }
    let newest = page.entries.len();
    let mut before = page.earlier.clone();
    for _ in 0..MAX_BACK {
        if page.entries.iter().any(|entry| shown.contains(&entry.id)) {
            return Ok(page);
        }
        let Some(cursor) = before.take() else { break };
        let earlier = read(&Query {
            before: Some(cursor),
            ..query.clone()
        })?;
        before = earlier.earlier;
        page.entries.splice(0..0, earlier.entries);
    }
    // Nothing shown is left in it, as after a rewind: only its newest page.
    let rewritten = page.entries.len() - newest;
    page.entries.drain(..rewritten);
    Ok(page)
}

/// Whether the session is known to be in a turn. One that finished may have
/// left something running or scheduled, which adds nothing to that turn.
fn in_turn(page: &Page) -> bool {
    page.session.session.state.is_unfinished()
}

/// How many of a page's entries won't change: a turn may still add calls to
/// the run of tools that ends the page, or finish one listed.
fn settled(page: &Page) -> usize {
    let tail = page
        .entries
        .iter()
        .rposition(|entry| !matches!(entry.content, Content::Tool(_) | Content::Tools(_)))
        .map_or(0, |last| last + 1);
    page.entries[tail..]
        .iter()
        .position(|entry| match &entry.content {
            Content::Tool(tool) => {
                matches!(tool.status, ToolStatus::Running | ToolStatus::Waiting)
            }
            _ => true,
        })
        .map_or(page.entries.len(), |open| tail + open)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{entry, query, session, text};
    use super::*;
    use cagents::agent::ActivityState;
    use cagents::agent_execution::transcript::{ToolCount, ToolRun};

    fn said(id: &str) -> Entry {
        entry(
            id,
            Content::Assistant {
                text: text(id, 0),
                commentary: false,
            },
        )
    }

    fn ran(id: &str, count: u32) -> Entry {
        entry(
            id,
            Content::Tools(ToolRun {
                calls: vec![ToolCount {
                    name: "Run".into(),
                    count,
                }],
                ..ToolRun::default()
            }),
        )
    }

    fn page(state: ActivityState, entries: Vec<Entry>, earlier: Option<&str>) -> Page {
        let mut session = session();
        session.exited = false;
        session.session.state = state;
        Page {
            session,
            entries,
            earlier: earlier.map(Into::into),
        }
    }

    /// What following shows of `pages`, read in order, and how it ended. The
    /// session is closed after the last.
    fn followed(pages: Vec<Page>) -> (Vec<Vec<String>>, Vec<Query>, Ended) {
        let mut pages = pages.into_iter();
        let (mut shown, mut asked) = (Vec::new(), Vec::new());
        let ended = follow(
            query("parent"),
            |query| {
                asked.push(query.clone());
                pages
                    .next()
                    .ok_or_else(|| AppError::new("protocol", format!("{NO_SESSION} 0000")))
            },
            |_, entries| {
                shown.push(entries.iter().map(|entry| entry.id.clone()).collect());
                Ok(())
            },
            || {},
        )
        .ok()
        .unwrap();
        (shown, asked, ended)
    }

    #[test]
    fn it_shows_each_added_entry_once_and_ends_when_the_session_closes() {
        use ActivityState::{Idle, Working};
        let (shown, asked, ended) = followed(vec![
            page(Idle, vec![said("a")], None),
            page(Idle, vec![said("a")], None),
            // The run may still grow, so it waits for what follows it.
            page(Working, vec![said("a"), said("b"), ran("t", 1)], None),
            page(Working, vec![said("b"), ran("t", 3), said("c")], None),
        ]);
        assert_eq!(shown, [vec!["a"], vec!["b"], vec!["t", "c"]]);
        assert_eq!(ended, Ended::Closed);
        // `parent` could name another session later.
        assert_eq!(asked[1].session, session().session.id.to_string());
    }

    /// A server it brought up or a turn it scheduled can last for hours.
    #[test]
    fn a_finished_turns_tools_do_not_wait_for_what_it_left_behind() {
        use ActivityState::{Background, LeftRunning, Scheduled};
        for (state, late) in [(LeftRunning, false), (Scheduled, false), (Background, true)] {
            let mut pages: Vec<_> = (0..QUIET_READS)
                .map(|_| page(state, vec![said("a"), ran("t", 1)], None))
                .collect();
            pages.push(page(state, vec![said("a"), ran("t", 1), said("b")], None));
            let expected = if late {
                vec![vec!["a"], vec!["t", "b"]]
            } else {
                vec![vec!["a"], vec!["t"], vec!["b"]]
            };
            assert_eq!(followed(pages).0, expected, "{state:?}");
        }
    }

    /// The state of a terminal session can still say it rests when its turn
    /// has begun.
    #[test]
    fn a_run_of_tools_is_shown_once_it_stops_growing_or_the_session_ends() {
        use ActivityState::{Idle, Unknown};
        let mut pages = vec![
            page(Idle, vec![said("a"), ran("t", 1)], None),
            page(Unknown, vec![said("a"), ran("t", 2)], None),
        ];
        pages.extend((0..QUIET_READS).map(|_| page(Idle, vec![said("a"), ran("t", 9)], None)));
        // Shown by now, it isn't shown again; another at the end is.
        pages.push(page(
            Idle,
            vec![said("a"), ran("t", 9), said("b"), ran("u", 1)],
            None,
        ));
        let reads = pages.len();
        let (shown, asked, ended) = followed(pages);
        assert_eq!(shown, [vec!["a"], vec!["t"], vec!["b"], vec!["u"]]);
        assert_eq!(asked.len(), reads + 1);
        assert_eq!(ended, Ended::Closed);
    }

    #[test]
    fn it_reads_back_to_what_it_showed_and_starts_over_when_that_is_gone() {
        use ActivityState::Idle;
        let (shown, asked, _) = followed(vec![
            page(Idle, vec![said("a")], None),
            page(Idle, vec![said("d")], Some("d")),
            page(Idle, vec![said("b"), said("c")], Some("b")),
            page(Idle, vec![said("a")], None),
            page(Idle, vec![said("x"), said("y")], Some("x")),
            page(Idle, vec![said("w")], None),
        ]);
        assert_eq!(shown, [vec!["a"], vec!["b", "c", "d"], vec!["x", "y"]]);
        assert_eq!(asked[2].before.as_deref(), Some("d"));
        assert_eq!(asked[3].before.as_deref(), Some("b"));
    }

    #[test]
    fn it_reads_once_more_after_the_provider_exits() {
        let gone = |entries| {
            let mut page = page(ActivityState::Idle, entries, None);
            page.session.exited = true;
            page
        };
        let (shown, _, ended) = followed(vec![
            page(ActivityState::Working, vec![said("a")], None),
            gone(vec![said("a")]),
            gone(vec![said("a"), said("b")]),
        ]);
        assert_eq!(shown, [vec!["a"], vec!["b"]]);
        assert_eq!(ended, Ended::Exited);
    }
}
