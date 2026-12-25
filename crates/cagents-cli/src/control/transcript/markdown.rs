//! `cagents transcript --markdown`: a conversation as a Markdown document.
use super::*;
use cagents::agent_execution::transcript::MAX_LIMIT;

/// The last `limit` messages of the conversation `query` names, or all of it.
pub(super) fn export(
    mut query: Query,
    limit: Option<u16>,
    mut read: impl FnMut(&Query) -> Result<Page, AppError>,
) -> Result<CommandOutput, AppError> {
    query.full = true;
    query.limit = limit.unwrap_or(MAX_LIMIT);
    let newest = read(&query)?;
    // A name such as `parent` must not come to mean another session.
    query.session = newest.session.session.id.to_string();
    let mut left = limit.map(|limit| usize::from(limit).saturating_sub(messages(&newest)));
    let mut earlier = newest.earlier.clone();
    let mut pages = vec![newest];
    while let Some(before) = earlier.take()
        && left != Some(0)
    {
        query.before = Some(before);
        if let Some(left) = left {
            query.limit = u16::try_from(left).unwrap_or(MAX_LIMIT).min(MAX_LIMIT);
        }
        let mut page = read(&query)?;
        left = left.map(|left| left.saturating_sub(messages(&page)));
        earlier = page.earlier.take();
        pages.push(page);
    }
    let mut document = title(&pages[0].session);
    for entry in pages.iter().rev().flat_map(|page| &page.entries) {
        document.push_str("\n\n");
        document.push_str(&section(entry));
    }
    Ok(CommandOutput {
        command: "transcript",
        data: json!({ "markdown": document }),
        human: document,
    })
}

fn messages(page: &Page) -> usize {
    page.entries
        .iter()
        .filter(|entry| entry.content.is_message())
        .count()
}

fn title(member: &Member) -> String {
    let session = &member.session;
    let provider = session
        .provider
        .map_or("Shell", |provider| provider.label());
    let title = session
        .title
        .as_deref()
        .map(format::visible)
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| format!("{provider} conversation"));
    format!("# {title}\n\n{provider} · session {}", session.id)
}

fn section(entry: &Entry) -> String {
    match &entry.content {
        Content::User(text) => format!("## User\n\n{}", prose(text)),
        Content::Assistant {
            text,
            commentary: false,
        } => format!("## Assistant\n\n{}", prose(text)),
        Content::Assistant { text, .. } => prose(text),
        Content::Delivery {
            kind,
            from,
            summary,
            body,
        } => {
            let from = format::visible(from);
            let mut heading = match kind {
                DeliveryKind::Notice if from.is_empty() => "Notice".to_owned(),
                DeliveryKind::Notice => format!("Notice from {from}"),
                kind if from.is_empty() => kind.verb().trim_end_matches(" from").to_owned(),
                kind => format!("{} {from}", kind.verb()),
            };
            let summary = format::visible(summary);
            if !summary.is_empty() {
                heading.push_str(&format!(": {summary}"));
            }
            let body = prose(body);
            if body.is_empty() {
                format!("**{heading}**")
            } else {
                format!("## {heading}\n\n{body}")
            }
        }
        Content::Tool(tool) => {
            let status = match tool.status {
                ToolStatus::Succeeded => "",
                ToolStatus::Running => " (running)",
                ToolStatus::Failed => " (failed)",
                ToolStatus::Denied => " (denied)",
                ToolStatus::Stopped => " (stopped)",
                ToolStatus::Ended => " (ended)",
                ToolStatus::Waiting => " (waiting on its own background work)",
            };
            let mut call = format!("**{}**{status}", format::visible(&tool.name));
            let summary = format::visible(&tool.summary);
            if !summary.is_empty() {
                call.push_str(&format!("\n\n{}", fenced(&summary)));
            }
            if let Some(output) = &tool.output {
                call.push_str(&format!("\n\n{}", fenced(&readable(&output.text))));
                call.push_str(&omitted(output));
            }
            call
        }
        Content::Tools(run) => format!("*{}*", tools(run).trim_start_matches("[tools] ")),
    }
}

/// Message text as it was written, which is Markdown already.
fn prose(text: &Text) -> String {
    format!("{}{}", readable(&text.text), omitted(text))
}

fn omitted(text: &Text) -> String {
    if text.omitted == 0 {
        return String::new();
    }
    format!("\n\n*({} bytes left out)*", text.omitted)
}

/// `text` without the control characters that could drive a terminal.
fn readable(text: &str) -> String {
    text.trim_end()
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// `text` as a code block, fenced by more backticks than it has in a row.
fn fenced(text: &str) -> String {
    let longest = text
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}\n{text}\n{fence}")
}

#[cfg(test)]
mod tests {
    use super::super::tests::{entry, query, session, text};
    use super::*;
    use cagents::agent_execution::transcript::Tool;

    #[test]
    fn it_exports_every_page_in_order_with_text_kept_whole() {
        let page = |entries, earlier: Option<&str>| Page {
            session: session(),
            entries,
            earlier: earlier.map(Into::into),
        };
        let mut pages = vec![
            page(
                vec![
                    entry(
                        "t",
                        Content::Tool(Tool {
                            name: "Run".into(),
                            summary: "cat notes.md".into(),
                            status: ToolStatus::Failed,
                            output: Some(text("```sh\nls\n```\u{1b}[0m", 0)),
                        }),
                    ),
                    entry(
                        "a",
                        Content::Assistant {
                            text: text("- one\n- two", 7),
                            commentary: false,
                        },
                    ),
                ],
                Some("t"),
            ),
            page(vec![entry("u", Content::User(text("List them", 0)))], None),
        ]
        .into_iter();
        let mut asked = Vec::new();
        let output = export(query("parent"), None, |query| {
            asked.push(query.clone());
            Ok(pages.next().unwrap())
        })
        .ok()
        .unwrap();
        assert_eq!(
            output.human,
            "# fix [31m build\n\n\
             Codex · session 00000000-0000-4000-8000-000000000001\n\n\
             ## User\n\nList them\n\n\
             **Run** (failed)\n\n\
             ```\ncat notes.md\n```\n\n\
             ````\n```sh\nls\n```[0m\n````\n\n\
             ## Assistant\n\n- one\n- two\n\n*(7 bytes left out)*"
        );
        assert!(asked.iter().all(|query| query.full));
        assert_eq!(asked[1].before.as_deref(), Some("t"));
        assert_eq!(asked[1].session, session().session.id.to_string());
    }

    #[test]
    fn a_limit_stops_it_once_enough_messages_are_read() {
        let mut reads = 0;
        export(query("abcd"), Some(1), |query| {
            reads += 1;
            assert_eq!(query.limit, 1);
            Ok(Page {
                session: session(),
                entries: vec![entry("u", Content::User(text("Hi", 0)))],
                earlier: Some("u".into()),
            })
        })
        .ok()
        .unwrap();
        assert_eq!(reads, 1);
    }
}
