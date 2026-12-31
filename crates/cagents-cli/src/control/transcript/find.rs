//! `cagents transcript` for a part of a conversation: a stretch of time, what
//! one party said, how it began, or where something was said.
use super::*;
use cagents::{
    agent_execution::transcript::search::{Bound, Found, PATIENCE, Sender, Wanted},
    control::grammar::transcript::bound_argument,
};

/// Messages to read on from a match.
const READ_ON: u16 = 10;

pub(super) fn read(arguments: &TranscriptArgs, wanted: Wanted) -> Result<CommandOutput, AppError> {
    let mut client = control_daemon_client()?;
    let found = client
        .find_in_transcript(effective_authority(), wanted.clone())
        .map_err(|error| refused(&mut client, error))?;
    let Some(mut found) = found else {
        return Err(AppError::new(
            "transcript",
            older_service(
                "The cagents background service is older than this command and can only show \
                a chat's messages page by page, with -n and --before.",
            ),
        ));
    };
    sessions::tell_standings(
        &mut None,
        std::slice::from_mut(&mut found.page.session),
        &sessions::standings(&mut client),
    );
    let asked = arguments.first.or(arguments.limit);
    Ok(format::listing_output(
        "transcript",
        &found,
        super::super::human_output(),
        |found| {
            human(
                found,
                &wanted,
                asked,
                &format::program(),
                sessions::now_ms(),
            )
        },
        |found| found_json(found, &wanted, &arguments.fields),
    ))
}

/// [`page_json`] with whether each entry shown around matches is one, and
/// what was left out: `later`, the newest entry shown where newer ones were
/// asked for too, and `out_of_time` with how far back it got in `reached`.
fn found_json(found: &Found, wanted: &Wanted, selected: &[String]) -> Value {
    let detail = super::super::fields::Detail::of(selected);
    let rows = found
        .page
        .entries
        .iter()
        .zip(&found.marks)
        .map(|(entry, mark)| {
            let mut row = entry_json(entry, detail);
            if mark.matched && (wanted.context > 0 || !selected.is_empty()) {
                row["matched"] = json!(true);
            }
            row
        })
        .collect();
    let mut data = rows_json(&found.page, rows, selected);
    if let Some(later) = &found.later {
        data["later"] = json!(cursor(later));
    }
    if found.out_of_time {
        data["out_of_time"] = json!(true);
        data["reached"] = json!(found.reached.map(super::super::fields::seconds));
    }
    data
}

fn human(found: &Found, wanted: &Wanted, asked: Option<u16>, program: &str, now: u64) -> String {
    let page = &found.page;
    let mut out = heading(&page.session, &wanted.session, now);
    // Each match on a line of its own.
    let lines = wanted.find.is_some() && wanted.context == 0 && !wanted.full;
    if page.entries.is_empty() {
        out.push_str("\n\n");
        out.push_str(&nothing(found, wanted));
    } else if lines {
        out.push('\n');
    }
    for (entry, mark) in page.entries.iter().zip(&found.marks) {
        let when = entry
            .at
            .map(|at| format!("{} ", format::relative_time(at, now)))
            .unwrap_or_default();
        if lines {
            out.push_str(&format!("\n{} {when}{}", cursor(&entry.id), line(entry)));
            continue;
        }
        out.push_str(if mark.apart { "\n\n--\n\n" } else { "\n\n" });
        if wanted.find.is_some() {
            if mark.matched && wanted.context > 0 {
                out.push_str("> ");
            }
            out.push_str(&format!("{} ", cursor(&entry.id)));
        }
        out.push_str(&when);
        out.push_str(&render(entry, wanted.full));
    }
    if found.out_of_time {
        out.push_str(&format!(
            "\n\nStopped after {} seconds{}.",
            PATIENCE.as_secs(),
            found
                .reached
                .map(|at| format!(", at messages from {}", format::relative_time(at, now)))
                .unwrap_or_default()
        ));
    }
    let hints = hints(found, wanted, asked, program);
    if !hints.is_empty() {
        out.push_str("\n\n");
        out.push_str(&format::hint(&hints));
    }
    out
}

/// What was looked through without finding any.
fn nothing(found: &Found, wanted: &Wanted) -> String {
    let what = match (&wanted.find, &wanted.from) {
        (Some(find), None) => format!("No match for {:?}", format::plain(&find.text)),
        (Some(find), Some(_)) => format!("No match for {:?} from them", format::plain(&find.text)),
        (None, Some(Sender::Person)) => "Nothing from the person".into(),
        (None, Some(Sender::Agent)) => "Nothing from the agent".into(),
        (None, Some(Sender::Session(session))) => {
            format!("Nothing from {}", format::plain(session))
        }
        (None, None) => "Nothing".into(),
    };
    let part = wanted.since.is_some() || wanted.until.is_some() || wanted.before.is_some();
    match (found.out_of_time, part) {
        (true, _) => format!("{what} so far."),
        (false, true) => format!("{what} in that part of the chat."),
        (false, false) => format!("{what} in this chat."),
    }
}

/// A match on one line, with the text around it.
fn line(entry: &Entry) -> String {
    let (label, text) = match &entry.content {
        Content::User(text) => ("[user]".to_owned(), text),
        Content::Assistant { text, commentary } => (assistant(*commentary).into(), text),
        Content::Delivery {
            kind,
            from,
            summary,
            body,
        } => (delivery(*kind, from, summary), body),
        Content::Tool(tool) => {
            let call = format!(
                "[tool] {}: {}",
                format::plain(&tool.name),
                format::plain(&tool.summary)
            );
            let Some(output) = &tool.output else {
                return call;
            };
            (format!("{call} →"), output)
        }
        Content::Tools(run) => return tools(run),
    };
    let text = format::visible(&text.text);
    if text.is_empty() {
        label
    } else {
        format!("{label} {text}")
    }
}

/// How to see what was left out, and what a match was about.
fn hints(
    found: &Found,
    wanted: &Wanted,
    asked: Option<u16>,
    program: &str,
) -> Vec<(String, &'static str)> {
    let mut hints = Vec::new();
    if let Some(earlier) = &found.page.earlier {
        let earlier = Wanted {
            before: Some(earlier.clone()),
            until: None,
            ..wanted.clone()
        };
        let does = match (found.out_of_time, wanted.find.is_some()) {
            (true, _) => "looks further back",
            (false, true) => "looks for earlier ones",
            (false, false) => "reads what came before",
        };
        hints.push((command(&earlier, asked, program), does));
    }
    if let Some(later) = &found.later {
        let later = Wanted {
            since: Some(Bound::Entry(later.clone())),
            ..wanted.clone()
        };
        hints.push((command(&later, asked, program), "goes on from the last one"));
    }
    if wanted.find.is_some()
        && wanted.context == 0
        && let Some(newest) = found.page.entries.last()
    {
        let on = Wanted {
            session: wanted.session.clone(),
            since: Some(Bound::Entry(newest.id.clone())),
            first: true,
            ..Wanted::default()
        };
        hints.push((
            command(&on, Some(READ_ON), program),
            "reads on from the last match",
        ));
    }
    hints
}

/// The command that asks for `wanted`.
fn command(wanted: &Wanted, asked: Option<u16>, program: &str) -> String {
    let mut command = format!(
        "{program} transcript {}",
        format::shell_word(&wanted.session)
    );
    let mut option = |name: &str, value: &str| {
        // A value that begins with a hyphen would read as an option.
        let separator = if value.starts_with('-') { '=' } else { ' ' };
        command.push_str(&format!(" {name}{separator}{}", format::shell_word(value)));
    };
    let bound = |bound: &Bound| match bound {
        Bound::Entry(entry) if !cagents::agent_execution::transcript::is_short_cursor(entry) => {
            cursor(entry)
        }
        bound => bound_argument(bound),
    };
    if let Some(find) = &wanted.find {
        option("--grep", &find.text);
    }
    if let Some(from) = &wanted.from {
        option(
            "--from",
            match from {
                Sender::Person => "person",
                Sender::Agent => "agent",
                Sender::Session(session) => session,
            },
        );
    }
    if let Some(since) = &wanted.since {
        option("--since", &bound(since));
    }
    if let Some(until) = &wanted.until {
        option("--until", &bound(until));
    }
    if let Some(before) = &wanted.before {
        option("--before", &bound(&Bound::Entry(before.clone())));
    }
    if wanted.context > 0 {
        option("-C", &wanted.context.to_string());
    }
    if let Some(asked) = asked {
        option(
            if wanted.first { "--first" } else { "-n" },
            &asked.to_string(),
        );
    }
    for (set, name) in [
        (
            wanted.find.as_ref().is_some_and(|find| find.regex),
            " --regex",
        ),
        (wanted.tools, " --tools"),
        (wanted.full, " --full"),
    ] {
        if set {
            command.push_str(name);
        }
    }
    command
}

#[cfg(test)]
mod tests {
    use super::{super::tests::*, *};
    use cagents::agent_execution::transcript::{
        DEFAULT_LIMIT, Tool,
        search::{Mark, Pattern},
    };

    fn found(entries: Vec<Entry>) -> Found {
        Found {
            marks: vec![Mark::default(); entries.len()],
            page: Page {
                session: session(),
                entries,
                earlier: None,
            },
            later: None,
            out_of_time: false,
            reached: None,
        }
    }

    fn wanted() -> Wanted {
        Wanted {
            session: "0000".into(),
            limit: DEFAULT_LIMIT,
            ..Wanted::default()
        }
    }

    fn cache() -> Option<Pattern> {
        Some(Pattern {
            text: "the cache".into(),
            regex: false,
        })
    }

    fn at(id: &str, at: u64, content: Content) -> Entry {
        Entry {
            at: Some(at),
            ..entry(id, content)
        }
    }

    /// What follows the lines naming the session.
    fn shown(found: &Found, wanted: &Wanted, asked: Option<u16>) -> String {
        let text = human(found, wanted, asked, "cagents", 120_000);
        text.split_once("limit\n").unwrap().1.to_owned()
    }

    #[test]
    fn each_match_is_a_line_that_says_how_to_read_on() {
        let run = Content::Tool(Tool {
            name: "Run".into(),
            summary: "rg cache".into(),
            status: ToolStatus::Succeeded,
            output: Some(text("…drop\nthe cache…", 90)),
        });
        let mut found = found(vec![
            at("u1", 0, Content::User(text("Drop the\n\ncache", 0))),
            at("t1", 60_000, run),
        ]);
        found.page.earlier = Some("a0".into());
        let wanted = Wanted {
            find: cache(),
            tools: true,
            since: Some(Bound::At(1_798_600_000_000)),
            ..wanted()
        };
        let (u1, t1, a0) = (cursor("u1"), cursor("t1"), cursor("a0"));
        assert_eq!(
            shown(&found, &wanted, None),
            format!(
                "\n{u1} 2 min ago [user] Drop the cache\n\
                {t1} 1 min ago [tool] Run: rg cache → …drop the cache…\n\n\
                hint: `cagents transcript 0000 --grep 'the cache' \
                --since 2026-12-30T03:06:40Z --before {a0} --tools` looks for earlier ones; \
                `cagents transcript 0000 --since {t1} --first 10` reads on from the last match"
            )
        );
    }

    #[test]
    fn matches_with_context_are_marked_and_gaps_shown() {
        let mut found = found(vec![
            at("a", 0, Content::User(text("Drop the cache", 0))),
            at("b", 60_000, Content::User(text("Done?", 0))),
            entry("c", Content::User(text("Cache", 0))),
        ]);
        found.marks[0].matched = true;
        found.marks[2] = Mark {
            matched: true,
            apart: true,
        };
        let wanted = Wanted {
            find: cache(),
            context: 1,
            ..wanted()
        };
        let (a, b, c) = (cursor("a"), cursor("b"), cursor("c"));
        assert_eq!(
            shown(&found, &wanted, None),
            format!(
                "\n> {a} 2 min ago [user]\n  Drop the cache\n\n\
                {b} 1 min ago [user]\n  Done?\n\n--\n\n> {c} [user]\n  Cache"
            )
        );
        let rows = found_json(&found, &wanted, &[]);
        assert_eq!(rows["entries"][0]["matched"], true);
        assert_eq!(rows["entries"][1].get("matched"), None);
        let rows = found_json(&found, &wanted, &["id".into(), "matched".into()]);
        assert_eq!(rows["entries"][2], json!({"id": c, "matched": true}));
    }

    #[test]
    fn what_was_left_out_is_said_with_how_to_get_it() {
        let mut found = found(vec![at("a", 0, Content::User(text("Begin", 0)))]);
        found.later = Some("b".into());
        let first = Wanted {
            first: true,
            limit: 1,
            ..wanted()
        };
        let (a, b) = (cursor("a"), cursor("b"));
        assert_eq!(
            shown(&found, &first, Some(1)),
            format!(
                "\n2 min ago [user]\n  Begin\n\n\
                hint: `cagents transcript 0000 --since {b} --first 1` goes on from the last one"
            )
        );
        assert_eq!(found_json(&found, &first, &[])["later"], json!(b));

        // Continuation of an `--until` read drops `--until` because `--before`
        // already starts older than it.
        let mut until_found = super::tests::found(vec![at("a", 0, Content::User(text("Old", 0)))]);
        until_found.page.earlier = Some("a".into());
        let until_wanted = Wanted {
            until: Some(Bound::Entry("z".into())),
            limit: 1,
            ..wanted()
        };
        let rendered = shown(&until_found, &until_wanted, Some(1));
        assert!(rendered.contains(&format!("--before {a}")), "{rendered}");
        assert!(!rendered.contains("--until"), "{rendered}");

        found = super::tests::found(Vec::new());
        found.page.earlier = Some("a".into());
        found.out_of_time = true;
        found.reached = Some(60_000);
        let wanted = Wanted {
            find: cache(),
            ..wanted()
        };
        assert_eq!(
            shown(&found, &wanted, Some(5)),
            format!(
                "\nNo match for \"the cache\" so far.\n\n\
                Stopped after 15 seconds, at messages from 1 min ago.\n\n\
                hint: `cagents transcript 0000 --grep 'the cache' --before {a} -n 5` \
                looks further back"
            )
        );
        found.out_of_time = false;
        found.page.earlier = None;
        assert_eq!(
            shown(&found, &wanted, None),
            "\nNo match for \"the cache\" in this chat."
        );
    }
}
