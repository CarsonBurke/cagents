//! The tool calls Oh My Pi asks to make.
//!
//! It asks through the same `select` an extension asks its questions with, so
//! only the form its own prompt has tells an approval apart: the two answers,
//! in its order, under a line naming the tool. Anything else stays a question.

use super::{Choice, Request, Write};
use crate::chat::{self, RequestKind, Subject};
use serde_json::{Value, json};

const APPROVE: &str = "Approve";
const DENY: &str = "Deny";
const ALLOW_ACTION: &str = "allow";
const TITLE: &str = "Oh My Pi: ";

/// The approval `frame` asks for, or `None` when it isn't certainly one.
pub(super) fn request(id: &str, frame: &Value) -> Option<Request> {
    if frame["method"] != "select"
        || frame["options"] != json!([APPROVE, DENY])
        || !frame["optionDetails"].is_null()
    {
        return None;
    }
    let (named, asks) = split_line(frame["title"].as_str()?);
    let tool = named.strip_prefix("Allow tool: ")?;
    if tool.is_empty() || tool.contains(char::is_whitespace) {
        return None;
    }
    let subject = subject(tool, asks);
    // A phone and the CLI show the description alone.
    let description = [asks, &subject.unshown]
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let choice = |id: &str, label: &str| Choice {
        id: id.into(),
        label: label.into(),
        description: String::new(),
    };
    Some(Request {
        kind: RequestKind::Approval,
        id: id.into(),
        title: format!("{TITLE}{tool}"),
        description,
        fields: Vec::new(),
        actions: vec![
            choice(ALLOW_ACTION, "Allow once"),
            choice(chat::DENY, "Deny"),
        ],
        subject: Some(Box::new(subject)),
    })
}

/// What Oh My Pi is told for `action` on an approval: the option it offered.
pub(super) fn answer(action: &str) -> Option<&'static str> {
    match action {
        ALLOW_ACTION => Some(APPROVE),
        chat::DENY => Some(DENY),
        _ => None,
    }
}

/// The approval in a line. Never the whole of it: Oh My Pi's prompt leaves
/// out arguments, such as the folder a command runs in.
pub(super) fn line(request: &Request) -> Option<chat::ApprovalLine> {
    if request.kind != RequestKind::Approval {
        return None;
    }
    let tool = request.title.strip_prefix(TITLE)?;
    let subject = request.subject.as_ref()?;
    let file = subject.details.iter().find(|detail| detail.label == "File");
    let target = match file {
        Some(file) => chat::ApprovalTarget::Argument(file.value.clone()),
        // Its prompt may name another file than the one written.
        None if tool == "write" => chat::ApprovalTarget::Argument("a path to check first".into()),
        None if !subject.literal.trim().is_empty() => {
            chat::ApprovalTarget::Command(subject.literal.clone())
        }
        None => return None,
    };
    Some(chat::ApprovalLine {
        tool: tool.into(),
        target,
        whole: false,
    })
}

/// The parts of what `asks` says under the tool's name. Text in a form Oh My
/// Pi's prompt for that tool doesn't have is shown as it came, and never
/// called the whole request.
fn subject(tool: &str, asks: &str) -> Subject {
    let mut subject = Subject {
        allows: Some(ALLOW_ACTION.into()),
        refuses: Some(chat::DENY.into()),
        ..Subject::default()
    };
    let mut rest = asks;
    if let ("Origin: MCP server tool", after) = split_line(rest) {
        subject.detail("From", "An MCP server");
        rest = after;
    }
    let (first, after) = split_line(rest);
    if let Some(reason) = first.strip_prefix("Reason: ") {
        subject.reason = reason.trim().into();
        rest = after;
    }
    let does = known(tool, rest, &mut subject).unwrap_or_else(|| {
        subject.literal = rest.into();
        subject.unshown = if rest.trim().is_empty() {
            "Oh My Pi doesn\u{2019}t say what it would give this tool."
        } else {
            "Oh My Pi only sums up this call, so this may leave something out."
        }
        .into();
        format!("use {tool}")
    });
    subject.heading = format!("Oh My Pi wants to {does}");
    if shortened(rest) {
        if !subject.unshown.is_empty() {
            subject.unshown.push(' ');
        }
        subject
            .unshown
            .push_str("Oh My Pi cut this short, so not all of it is shown.");
    }
    subject
}

/// Reads what `asks` says of a call to a tool whose prompt is known into
/// `subject`, and returns what the call would do. `None`, with nothing read,
/// when the text hasn't that prompt's form.
fn known(tool: &str, asks: &str, subject: &mut Subject) -> Option<String> {
    let does = match tool {
        "bash" => {
            subject.literal = asks.strip_prefix("Command: ")?.into();
            subject.detail(chat::subject::FOLDER, "Not stated");
            // A call may set any of these, and its prompt reads the same
            // whether or not it does.
            subject.unshown = if subject.literal.trim().is_empty() {
                "Oh My Pi didn\u{2019}t say which command it wants to run."
            } else {
                "Oh My Pi doesn\u{2019}t say which folder this runs in, or whether it has a time \
                 limit, takes over a terminal or keeps running in the background."
            }
            .into();
            "run a command".into()
        }
        "eval" => {
            let (language, code) = asks.strip_prefix("Language: ")?.split_once("\nCode:\n")?;
            subject.detail("Language", language);
            subject.literal = code.into();
            subject.unshown = "Oh My Pi doesn\u{2019}t say whether this has a time limit or \
                               clears what earlier code left."
                .into();
            "run code".into()
        }
        "write" => {
            let (path, content) = asks.strip_prefix("Path: ")?.split_once("\nContent:\n")?;
            // The agent writes the path, and it isn't escaped. With line
            // breaks it could end where the content seems to begin, and name
            // another file than the one written.
            if path.trim().is_empty()
                || path.contains(['\n', '\r'])
                || content.split('\n').any(|line| line == "Content:")
            {
                return None;
            }
            subject.detail("File", path);
            subject.literal = content.into();
            if Write::plain(path) {
                "write a file".into()
            } else {
                // With nothing to write, an entry of a database is deleted,
                // and one of Oh My Pi's own addresses can stand for many files.
                subject.unshown = "This may change or delete something other than a plain file, \
                                   and Oh My Pi doesn\u{2019}t say what."
                    .into();
                format!("use {tool}")
            }
        }
        "edit" => {
            let files = asks
                .lines()
                .map(|line| line.strip_prefix("File: "))
                .collect::<Option<Vec<_>>>()
                .filter(|files| !files.is_empty())?;
            subject.detail("File", files.join("\n"));
            subject.unshown = "Oh My Pi doesn\u{2019}t show the change it would make.".into();
            match files.len() {
                1 => "edit a file".into(),
                count => format!("edit {count} files"),
            }
        }
        _ => return None,
    };
    Some(does)
}

/// Whether `text` holds the mark Oh My Pi leaves where it cut a value, as
/// `[…120ch elided…]`.
fn shortened(text: &str) -> bool {
    text.split("[\u{2026}").skip(1).any(|after| {
        after
            .trim_start_matches(|character: char| character.is_ascii_digit())
            .starts_with("ch elided\u{2026}]")
    })
}

/// The first line of `text`, and what follows it.
fn split_line(text: &str) -> (&str, &str) {
    text.split_once('\n').unwrap_or((text, ""))
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::chat::RequestKind;

    fn asked(adapter: &mut Omp, id: &str, title: &str) -> Request {
        let step = adapter
            .receive(
                json!({"type":"extension_ui_request","id":id,"method":"select",
                "title":title,"options":["Approve","Deny"]}),
            )
            .unwrap();
        match &step.events[..] {
            [Event::Request(request)] => request.clone(),
            _ => panic!("the request was not shown"),
        }
    }

    fn ready() -> Omp {
        Omp {
            ready: true,
            ..Default::default()
        }
    }

    #[test]
    fn a_tool_request_is_an_approval_that_answers_with_the_option_offered() {
        let mut adapter = ready();
        for (action, value) in [("allow", "Approve"), ("deny", "Deny")] {
            let request = asked(
                &mut adapter,
                action,
                "Allow tool: bash\nReason: Critical pattern detected\nCommand: rm -rf target\necho done",
            );
            assert_eq!(request.kind, RequestKind::Approval);
            assert!(request.fields.is_empty());
            let subject = request.subject.as_deref().unwrap();
            assert_eq!(subject.heading, "Oh My Pi wants to run a command");
            assert_eq!(subject.reason, "Critical pattern detected");
            assert_eq!(subject.literal, "rm -rf target\necho done");
            // The folder and more go unsaid, on every surface.
            assert!(request.main_answer().is_none());
            assert!(request.description.contains("which folder"));
            assert!(!adapter.approval_line(&request).unwrap().whole);
            let answered = adapter
                .command(Command::Answer {
                    request_id: action.into(),
                    action: action.into(),
                    answers: Vec::new(),
                })
                .unwrap();
            assert_eq!(
                answered.writes,
                vec![json!({"type":"extension_ui_response","id":action,"value":value})]
            );
        }
        asked(&mut adapter, "again", "Allow tool: bash\nCommand: ls");
        let answer = |action: &str| Command::Answer {
            request_id: "again".into(),
            action: action.into(),
            answers: Vec::new(),
        };
        assert!(adapter.command(answer("submit")).is_err());
        assert_eq!(
            adapter.command(answer("cancel")).unwrap().writes,
            vec![json!({"type":"extension_ui_response","id":"again","cancelled":true})]
        );
    }

    #[test]
    fn an_approval_says_when_oh_my_pi_shows_only_part_of_the_call() {
        let mut adapter = ready();
        let whole = asked(
            &mut adapter,
            "whole",
            "Allow tool: write\nPath: notes.md\nContent:\none",
        );
        assert_eq!(whole.main_answer().unwrap().id, "allow");
        let mut subject = |title: &str| *asked(&mut adapter, "id", title).subject.unwrap();

        let write = subject("Allow tool: write\nPath: notes.md\nContent:\none\ntwo\n");
        assert_eq!(write.heading, "Oh My Pi wants to write a file");
        assert_eq!(write.literal, "one\ntwo\n");
        assert!(write.is_whole());

        for (title, heading) in [
            (
                "Allow tool: write\nPath: notes.md\nContent:\none[\u{2026}120ch elided\u{2026}]",
                "Oh My Pi wants to write a file",
            ),
            (
                "Allow tool: edit\nFile: src/a.rs\nFile: src/b.rs",
                "Oh My Pi wants to edit 2 files",
            ),
            (
                "Allow tool: eval\nLanguage: python\nCode:\nprint(1)",
                "Oh My Pi wants to run code",
            ),
            (
                "Allow tool: mcp__mail_send\nOrigin: MCP server tool",
                "Oh My Pi wants to use mcp__mail_send",
            ),
            (
                "Allow tool: debug\nAction: launch\nProgram: ./app",
                "Oh My Pi wants to use debug",
            ),
        ] {
            let subject = subject(title);
            assert_eq!(subject.heading, heading);
            assert!(!subject.is_whole(), "{title}");
        }
    }

    #[test]
    fn a_path_that_could_pass_for_another_is_never_named_as_the_file() {
        let mut adapter = ready();
        for asks in [
            "Path: notes.md\nContent:\nx/../../.ssh/authorized_keys\nContent:\nkey",
            "Path: notes.md\nContent:\nContent:\nkey",
            "Path: notes.md\nx/../../.ssh/authorized_keys\nContent:\nkey",
        ] {
            let request = asked(&mut adapter, "id", &format!("Allow tool: write\n{asks}"));
            let subject = request.subject.as_deref().unwrap();
            assert!(request.main_answer().is_none(), "{asks}");
            assert!(subject.details.is_empty());
            assert!(!subject.is_whole());
            // All of it is there to read.
            assert_eq!(subject.literal, asks);
            assert!(request.description.contains(asks));
            let line = adapter.approval_line(&request).unwrap();
            assert!(!line.whole);
            assert!(
                matches!(&line.target, chat::ApprovalTarget::Argument(value) if !value.contains("notes.md"))
            );
        }
    }

    #[test]
    fn a_write_to_something_other_than_a_plain_file_never_suggests_allowing_it() {
        let mut adapter = ready();
        for (path, content) in [
            // Deletes the row.
            ("app.db:users:42", ""),
            ("[app.db:users:42]", " "),
            // Settles every conflict, in files it doesn't name.
            ("conflict://*", "@ours"),
            ("conflict://3", "@theirs"),
            ("backup.zip:notes.md", "one"),
            (" ", "one"),
        ] {
            let request = asked(
                &mut adapter,
                "id",
                &format!("Allow tool: write\nPath: {path}\nContent:\n{content}"),
            );
            assert!(request.main_answer().is_none(), "{path}");
            let subject = request.subject.as_deref().unwrap();
            assert_eq!(subject.heading, "Oh My Pi wants to use write");
            assert!(!subject.is_whole());
            // The phone and the CLI show the description alone.
            assert!(request.description.contains(path));
            assert!(request.description.contains(&subject.unshown));
        }
    }

    #[test]
    fn a_question_that_only_resembles_a_tool_request_stays_a_question() {
        let mut adapter = ready();
        for mut frame in [
            json!({"method":"select","title":"Ship the release?","options":["Approve","Deny"]}),
            json!({"method":"select","title":"Allow tool: bash\nCommand: ls",
                "options":["Approve","Deny","Edit"]}),
            json!({"method":"select","title":"Allow tool: bash\nCommand: ls",
                "options":["Deny","Approve"]}),
            json!({"method":"select","title":"Allow tool: any of these?",
                "options":["Approve","Deny"]}),
            json!({"method":"confirm","title":"Allow tool: bash"}),
        ] {
            frame["type"] = "extension_ui_request".into();
            frame["id"] = "question".into();
            let step = adapter.receive(frame).unwrap();
            assert!(matches!(&step.events[..], [Event::Request(request)]
                if request.kind == RequestKind::Question && request.subject.is_none()));
        }
    }
}
