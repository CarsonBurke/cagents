//! What a subagent Oh My Pi ran came back with. OMP hands its model the answer
//! inside a `<task-result>` that also says how the run went, wherever the
//! answer arrives: with a finished job, or in what a wait for it returned.

/// One subagent's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskResult<'a> {
    /// The agent's ID, which is its job's too.
    pub agent: &'a str,
    pub outcome: Outcome,
    /// Why it failed or was stopped, where OMP says, then what it answered,
    /// then what became of the changes it made apart. Empty when none is
    /// there.
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Finished,
    Stopped,
    Failed,
    /// It finished, and its changes are kept apart: they didn't merge.
    Unmerged,
}

impl Outcome {
    /// What an agent did, after its name.
    pub fn did(self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Stopped => "was stopped",
            Self::Failed => "failed",
            Self::Unmerged => "finished, but its changes weren't merged",
        }
    }
}

const OPEN: &str = "<task-result ";
const CLOSE: &str = "</task-result>";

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
            "merge failed" => Outcome::Unmerged,
            _ => Outcome::Failed,
        };
        let end = inner.rfind(CLOSE)?;
        let (inner, after) = (&inner[..end], &inner[end + CLOSE.len()..]);
        let (head, answer, rest) = if let Some((head, rest)) = inner.split_once("<output>\n") {
            let end = rest.rfind("</output>")?;
            (head, rest[..end].trim().to_owned(), &rest[end..])
        } else if let Some((head, rest)) = inner.split_once("<preview ") {
            // The start of a long answer, whose whole its transcript holds.
            let (_, rest) = rest.split_once(">\n")?;
            let end = rest.rfind("</preview>")?;
            (head, format!("{}\n\n…", rest[..end].trim()), &rest[end..])
        } else {
            (inner, String::new(), "")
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
        let changes = rest
            .split_once("<merge-summary>")
            .and_then(|(_, rest)| Some(rest.split_once("</merge-summary>")?.0))
            .map(|changes| {
                changes
                    .replace("<system-notification>", "")
                    .replace("</system-notification>", "")
                    .trim()
                    .to_owned()
            })
            .filter(|changes| !changes.is_empty() && changes != "Isolation: no changes captured.");
        // The form the agent was asked to answer in, and did not.
        let misshapen = after
            .trim_start()
            .strip_prefix("Structured output: schema invalid")
            .map(|rest| {
                let why = rest.lines().next().unwrap_or_default();
                let why = why
                    .split_once("; full payload at ")
                    .or_else(|| why.split_once("; preview:"))
                    .map_or(why, |(why, _)| why);
                format!("The answer doesn't have the form it was asked for{why}")
            });
        let body = reason
            .into_iter()
            .chain(answer)
            .chain(changes)
            .chain(misshapen)
            .collect::<Vec<_>>()
            .join("\n\n");
        Some(Self {
            agent,
            outcome,
            body,
        })
    }

    /// The answer, after how the run went where it did not simply finish.
    pub fn told(self) -> String {
        if self.outcome == Outcome::Finished {
            return self.body;
        }
        let ending = format!("This agent {}.", self.outcome.did());
        if self.body.is_empty() {
            ending
        } else {
            format!("{ending}\n\n{}", self.body)
        }
    }
}

/// What an agent woken by a message sent back, whose words can hold a whole
/// result, and where the model can read more.
pub fn relayed(message: &str) -> String {
    let message = message.trim();
    let message = message
        .rsplit_once("See history://")
        .filter(|(_, rest)| rest.ends_with(" for details.") && !rest.contains('\n'))
        .map_or(message, |(message, _)| message.trim_end());
    let start = message
        .match_indices(OPEN)
        .map(|(at, _)| at)
        .find(|at| *at == 0 || message.as_bytes()[at - 1] == b'\n');
    let Some((start, result)) =
        start.and_then(|start| Some((start, TaskResult::read(&message[start..])?)))
    else {
        return message.to_owned();
    };
    [message[..start].trim(), &result.told()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// One job in OMP's report of the background work that ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job<'a> {
    pub id: &'a str,
    /// Whether an agent ran it, rather than the shell.
    pub agent: bool,
    /// The command, or the agent's name.
    pub label: &'a str,
    /// What came back, and how it ended where that was not well.
    pub body: String,
}

/// The ended jobs of a `## Completed (N)` report, or `None` for one that
/// isn't laid out as expected.
pub fn completed(report: &str) -> Option<Vec<Job<'_>>> {
    let (count, rest) = report
        .strip_prefix("## Completed (")
        .or_else(|| Some(report.split_once("\n## Completed (")?.1))?
        .split_once(")\n")?;
    let count = count.parse::<usize>().ok()?;
    // A result can hold a heading of its own, but not with a label under it.
    let heading = |at: usize| {
        let (line, rest) = rest[at..].split_once('\n')?;
        let (id, line) = line.strip_prefix("### ")?.split_once(" [")?;
        let (kind, status) = line.split_once("] — ")?;
        let rest = rest.strip_prefix("Label: ")?;
        (!id.contains(' ')).then_some((id, kind, status, rest))
    };
    let mut starts: Vec<usize> = rest
        .match_indices("### ")
        .map(|(at, _)| at)
        .filter(|at| rest.as_bytes()[..*at].ends_with(b"\n") && heading(*at).is_some())
        .collect();
    if starts.len() != count {
        return None;
    }
    starts.push(rest.len());
    starts
        .windows(2)
        .map(|range| {
            let (id, kind, status, _) = heading(range[0])?;
            let section = &rest[range[0]..range[1]];
            let (_, section) = section.split_once("\nLabel: ")?;
            let agent = kind == "task";
            let (label, body) = if agent {
                let result = TaskResult::read(section);
                let body = match result {
                    Some(result) => result.told(),
                    None => ended(section, status),
                };
                (id, body)
            } else {
                // A command can take several lines.
                let label = ["\nDelivery: ", "\n```\n", "\nError: "]
                    .iter()
                    .filter_map(|end| section.find(end))
                    .min()
                    .map_or(section, |end| &section[..end]);
                (label.trim(), ended(section, status))
            };
            Some(Job {
                id,
                agent,
                label,
                body,
            })
        })
        .collect()
}

/// A job's output or error, after how it ended where that was not well.
fn ended(section: &str, status: &str) -> String {
    let output = section
        .split_once("\n```\n")
        .and_then(|(_, rest)| Some(rest[..rest.rfind("\n```")?].trim()))
        .or_else(|| {
            let (_, error) = section.split_once("\nError: ")?;
            // What follows the ended jobs starts a part of its own.
            Some(error.split("\n\n## ").next().unwrap_or(error).trim())
        })
        .unwrap_or_default();
    let ending = match status {
        "completed" => "",
        "cancelled" => "Stopped.",
        _ => "Failed.",
    };
    [ending, output]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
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
        assert_eq!(TaskResult::read("<task-result id=\"C\">cut"), None);
    }

    #[test]
    fn changes_that_did_not_merge_say_why_and_where_they_are() {
        let text = "<task-result id=\"A\" agent=\"task\" status=\"merge failed\" duration=\"1s\">\n\
            <output>\nFixed it.\n</output>\n<merge-summary>\n<system-notification>Branch merge \
            failed: omp/a.\nConflict: src/a.rs\nThe unmerged branch remains for manual \
            resolution.</system-notification>\n</merge-summary>\n</task-result>\n\n\
            Structured output: schema invalid: no `ok`; full payload at agent://A; preview:\n```json\n{}\n```";
        let result = TaskResult::read(text).unwrap();
        assert_eq!(result.outcome, Outcome::Unmerged);
        assert_eq!(
            result.body,
            "Fixed it.\n\nBranch merge failed: omp/a.\nConflict: src/a.rs\nThe unmerged branch \
             remains for manual resolution.\n\n\
             The answer doesn't have the form it was asked for: no `ok`"
        );
    }

    /// Laid out as OMP's `hub` prints it: a failed agent's result follows
    /// `Error: `, and a command's has a label of its own.
    #[test]
    fn a_report_of_ended_jobs_tells_how_each_went() {
        let report = "## Completed (4)\n\n\
            ### A [task] — cancelled\nLabel: A\nError: <task-result id=\"A\" agent=\"task\" \
            status=\"cancelled\" duration=\"1s\">\n<abort-reason>Out of budget — the agent is still \
            live with its full context; message it via `hub` to resume instead of redoing the \
            work.</abort-reason>\n<preview full-output=\"agent://A\">\nHalf\n</preview>\n</task-result>\n\n\
            ### B [task] — failed\nLabel: B\nDelivery: not auto-delivered; recovered by this snapshot.\n\
            Error: <task-result id=\"B\" agent=\"task\" status=\"failed (exit 1)\" duration=\"1s\">\n\
            <error>The model refused</error>\n<output>\n(no output)\n</output>\n</task-result>\n\n\
            ### bg_1 [bash] — failed\nLabel: make a\nmake b\nDelivery: already delivered or recovered.\n\
            Error: No rule\n\nCommand exited with code 2\n\n\
            ### bg_2 [bash] — completed\nLabel: ls\nDelivery: already delivered or recovered.\n\
            ```\n### a\nb\n```\n\n## Still Running (1)\n\n- `bg_3` [bash] — sleep";
        let jobs = completed(report).unwrap();
        assert_eq!(
            jobs.iter()
                .map(|job| (job.id, job.agent, job.label, job.body.as_str()))
                .collect::<Vec<_>>(),
            [
                (
                    "A",
                    true,
                    "A",
                    "This agent was stopped.\n\nOut of budget\n\nHalf\n\n…"
                ),
                ("B", true, "B", "This agent failed.\n\nThe model refused"),
                (
                    "bg_1",
                    false,
                    "make a\nmake b",
                    "Failed.\n\nNo rule\n\nCommand exited with code 2"
                ),
                ("bg_2", false, "ls", "### a\nb"),
            ]
        );
        assert_eq!(completed("## Still Running (1)\n\n- `A` [task] — A"), None);
        assert_eq!(
            completed("## Completed (2)\n\n### A [task] — completed\nLabel: A"),
            None
        );
    }

    #[test]
    fn a_woken_agents_answer_reads_without_its_envelope() {
        let result = "<task-result id=\"A\" agent=\"task\" status=\"completed\" duration=\"1s\">\n\
            <output>\nDone.\n</output>\n</task-result>";
        assert_eq!(relayed(result), "Done.");
        assert_eq!(
            relayed(&format!(
                "Wake turn failed: overloaded. A result was recorded before the turn ended:\n\n\
                 {result}\n\nSee history://A for details."
            )),
            "Wake turn failed: overloaded. A result was recorded before the turn ended:\n\nDone."
        );
        assert_eq!(
            relayed("Use `<task-result ` tags"),
            "Use `<task-result ` tags"
        );
    }
}
