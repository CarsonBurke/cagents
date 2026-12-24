//! What a subagent Oh My Pi ran came back with. OMP hands its model the answer
//! inside a `<task-result>` that also says how the run went, wherever the
//! answer arrives: with a finished job, or in what a wait for it returned.

/// One subagent's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskResult<'a> {
    /// The agent's ID, which is its job's too.
    pub agent: &'a str,
    pub outcome: Outcome,
    /// Why it failed or was stopped, where OMP says, then what it answered.
    /// Empty when neither is there.
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Finished,
    Stopped,
    Failed,
}

const OPEN: &str = "<task-result ";

impl<'a> TaskResult<'a> {
    /// The one result `text` holds. Nothing in it is escaped, so an answer
    /// that quotes these tags ends at the last of them.
    pub fn read(text: &'a str) -> Option<Self> {
        let text = &text[text.find(OPEN)?..];
        let (tag, inner) = text.split_once(">\n")?;
        let attribute = |name: &str| {
            let (_, value) = tag.split_once(name)?;
            Some(value.split_once('"')?.0)
        };
        let agent = attribute(" id=\"")?;
        let outcome = match attribute(" status=\"")? {
            "completed" => Outcome::Finished,
            "cancelled" => Outcome::Stopped,
            _ => Outcome::Failed,
        };
        let inner = &inner[..inner.rfind("</task-result>")?];
        let (head, answer) = if let Some((head, rest)) = inner.split_once("<output>\n") {
            let answer = rest[..rest.rfind("</output>")?].trim();
            (head, answer.to_owned())
        } else if let Some((head, rest)) = inner.split_once("<preview ") {
            // The start of a long answer, whose whole its transcript holds.
            let (_, rest) = rest.split_once(">\n")?;
            let start = rest[..rest.rfind("</preview>")?].trim();
            (head, format!("{start}\n\n…"))
        } else {
            (inner, String::new())
        };
        let reason = [
            ("<error>", "</error>"),
            ("<abort-reason>", "</abort-reason>"),
        ]
        .into_iter()
        .find_map(|(open, close)| {
            let (_, rest) = head.split_once(open)?;
            let reason = &rest[..rest.rfind(close)?];
            // The rest tells the model how to go on with the agent.
            let reason = reason
                .split_once(" — the agent is still live")
                .map_or(reason, |(reason, _)| reason);
            Some(reason.trim().to_owned())
        });
        let answer =
            Some(answer).filter(|answer| !answer.is_empty() && !answer.starts_with("(no output)"));
        let body = reason
            .into_iter()
            .chain(answer)
            .collect::<Vec<_>>()
            .join("\n\n");
        Some(Self {
            agent,
            outcome,
            body,
        })
    }

    /// Every result in `text`, in order, each from a line of its own.
    pub fn all(text: &'a str) -> Vec<Self> {
        let mut starts: Vec<usize> = text
            .match_indices(OPEN)
            .map(|(at, _)| at)
            .filter(|at| *at == 0 || text.as_bytes()[at - 1] == b'\n')
            .collect();
        starts.push(text.len());
        starts
            .windows(2)
            .filter_map(|range| Self::read(&text[range[0]..range[1]]))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_reads_as_its_answer_and_how_the_run_went() {
        let text = "<task-result id=\"Parser\" agent=\"task\" status=\"completed\" duration=\"1m\">\n\
            <meta lines=\"2\" size=\"9B\" />\n<output>\nAll `<output>` tags\n</output> parse.\n</output>\n\
            </task-result>";
        assert_eq!(
            TaskResult::read(text),
            Some(TaskResult {
                agent: "Parser",
                outcome: Outcome::Finished,
                body: "All `<output>` tags\n</output> parse.".into(),
            })
        );
        let stopped = "<task-result id=\"A\" agent=\"task\" status=\"cancelled\" duration=\"1s\">\n\
            <abort-reason>Out of budget — the agent is still live with its full context; message it \
            via `hub` to resume instead of redoing the work.</abort-reason>\n\
            <preview full-output=\"agent://A\">\nHalf\n</preview>\n</task-result>";
        let failed = "<task-result id=\"B\" agent=\"task\" status=\"failed (exit 1)\" duration=\"1s\">\n\
            <error>The model refused</error>\n<output>\n(no output)\n</output>\n</task-result>";
        let both = format!("## Completed (2)\n\n```\n{stopped}\n```\n\n```\n{failed}\n```");
        assert_eq!(
            TaskResult::all(&both),
            [
                TaskResult {
                    agent: "A",
                    outcome: Outcome::Stopped,
                    body: "Out of budget\n\nHalf\n\n…".into(),
                },
                TaskResult {
                    agent: "B",
                    outcome: Outcome::Failed,
                    body: "The model refused".into(),
                },
            ]
        );
        assert_eq!(TaskResult::read("<task-result id=\"C\">cut"), None);
    }
}
