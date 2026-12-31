//! Why a GitHub Actions job failed, from its log, and running it again.
use super::*;
use std::fmt;

/// A failed job's log can be tens of megabytes, of which little is kept.
const LOG_BYTES: usize = 64 * 1024 * 1024;
const LOG_TIMEOUT: Duration = Duration::from_secs(90);
/// How many of the last lines of a step are kept, where some name a problem
/// and where none does, and the most characters of one line.
const LAST_LINES: usize = 4;
const STEP_LINES: usize = 40;
const LINE_LENGTH: usize = 400;
/// The most steps kept. A job stops at its first failure, unless a later step
/// is told to run all the same.
const STEPS: usize = 4;
/// How many of the lines that name a problem are kept wherever they are, from
/// the first and from the last, and how many lines after each.
const NAMED: usize = 6;
const AFTER_NAMED: usize = 3;

/// What a step that failed said.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedStep {
    /// Empty where GitHub doesn't say which step failed, and this is what the
    /// whole job said.
    pub name: String,
    pub parts: Vec<LogPart>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogPart {
    /// Lines that follow one another.
    Lines(Vec<String>),
    /// How many lines are left out here.
    LeftOut(usize),
}

impl fmt::Display for LogPart {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lines(lines) => formatter.write_str(&lines.join("\n")),
            Self::LeftOut(1) => formatter.write_str("… 1 line left out …"),
            Self::LeftOut(count) => write!(formatter, "… {count} lines left out …"),
        }
    }
}

impl fmt::Display for FailedStep {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, part) in self.parts.iter().enumerate() {
            if index > 0 {
                formatter.write_str("\n")?;
            }
            part.fmt(formatter)?;
        }
        Ok(())
    }
}

/// Whether `line` names what went wrong, as compilers and test runners put it.
/// A guess: it only decides which lines are kept and stand out.
pub fn names_a_problem(line: &str) -> bool {
    let start = line.trim_start();
    start.starts_with("error:")
        || start.starts_with("error[")
        || start.starts_with("Error:")
        || start.starts_with("FAIL")
        || start.starts_with("Traceback ")
        || line.contains("panicked at")
        || line.contains(" FAILED")
        || line.contains("AssertionError")
        || line.contains("assertion failed")
        || line.contains("assertion `")
        || line.contains(": error")
}

/// The second GitHub logged `line` in, which it puts before it, and the line.
fn dated(line: &str) -> (Option<i64>, &str) {
    let line = line.trim_start_matches('\u{feff}');
    let (time, said) = line.split_once(' ').unwrap_or((line, ""));
    match time.parse::<jiff::Timestamp>() {
        Ok(time) => (Some(time.as_second()), said),
        Err(_) => (None, line),
    }
}

/// A line of the log as it was printed, without the marks GitHub's page folds
/// by. `None` for one that is only a mark.
fn plain(line: &str) -> Option<String> {
    let line = crate::process::without_escapes(line);
    // A bar that redraws itself leaves only how it ended.
    let line = line.trim_end_matches('\r');
    let line = line.rsplit_once('\r').map_or(line, |(_, last)| last);
    if line.starts_with("##[endgroup]") {
        return None;
    }
    let line = match line.strip_prefix("##[") {
        Some(marked) => match marked.split_once(']') {
            Some(("error", said)) => format!("Error: {said}"),
            Some((_, said)) => said.to_owned(),
            None => line.to_owned(),
        },
        None => line.to_owned(),
    };
    Some(match line.char_indices().nth(LINE_LENGTH) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line,
    })
}

/// The last of `lines`, with the first and last that name a problem, in their
/// order. The end of a long step often says only that it failed.
fn excerpt_of(lines: Vec<String>) -> Vec<LogPart> {
    let count = lines.len();
    let mut kept = vec![count <= STEP_LINES; count];
    if count > STEP_LINES {
        let named: Vec<usize> = (0..count)
            .filter(|&index| names_a_problem(&lines[index]))
            .collect();
        let last = named
            .len()
            .saturating_sub(NAMED)
            .max(NAMED.min(named.len()));
        for &index in named[..NAMED.min(named.len())].iter().chain(&named[last..]) {
            let end = (index + 1 + AFTER_NAMED).min(count);
            kept[index..end].fill(true);
        }
        // More would bury what is named beneath what went well.
        let end = if named.is_empty() {
            STEP_LINES
        } else {
            LAST_LINES
        };
        kept[count - end..].fill(true);
    }
    let mut parts: Vec<LogPart> = Vec::new();
    for (line, kept) in lines.into_iter().zip(kept) {
        match (parts.last_mut(), kept) {
            (Some(LogPart::Lines(lines)), true) => lines.push(line),
            (Some(LogPart::LeftOut(count)), false) => *count += 1,
            (_, true) => parts.push(LogPart::Lines(vec![line])),
            (_, false) => parts.push(LogPart::LeftOut(1)),
        }
    }
    parts
}

/// The steps of the Actions job `job` that failed, with what they said in its
/// `log`. The log doesn't say which step a line is of, only when it was said,
/// and `job` when each step ran, to the second. What was said in a second that
/// steps share is told apart by how a step begins and how a failure ends it.
fn failed_steps(job: &serde_json::Value, log: &str) -> Vec<FailedStep> {
    let mut second = i64::MIN;
    let lines: Vec<(i64, &str)> = log
        .lines()
        .map(|line| {
            let (at, said) = dated(line);
            // What isn't dated goes on from the line before.
            second = at.unwrap_or(second);
            (second, said)
        })
        .collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let step = |name: &str, lines: &[(i64, &str)]| {
        let ended = lines
            .iter()
            .rposition(|(_, said)| said.starts_with("##[error]"))
            .map_or(lines.len(), |last| last + 1);
        let lines = &lines[..ended];
        let first = lines.first().map_or(0, |(at, _)| *at);
        let begun = lines
            .iter()
            .take_while(|(at, _)| *at == first)
            .enumerate()
            .filter(|(_, (_, said))| !name.is_empty() && said.starts_with("##[group]Run "))
            .last()
            .map_or(0, |(index, _)| index);
        FailedStep {
            name: name.to_owned(),
            parts: excerpt_of(
                lines[begun..]
                    .iter()
                    .filter_map(|(_, said)| plain(said))
                    .collect(),
            ),
        }
    };
    let second_of = |step: &serde_json::Value, field: &str| {
        let time: jiff::Timestamp = step[field].as_str()?.parse().ok()?;
        Some(time.as_second())
    };
    let failed: Vec<FailedStep> = job["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|step| matches!(step["conclusion"].as_str(), Some("failure" | "timed_out")))
        .filter_map(|failed| {
            let (started, completed) = (
                second_of(failed, "started_at")?,
                second_of(failed, "completed_at")?,
            );
            let from = lines.iter().position(|(at, _)| *at >= started)?;
            let to = lines.iter().rposition(|(at, _)| *at <= completed)?;
            let said = lines.get(from..=to).filter(|said| !said.is_empty())?;
            Some(step(failed["name"].as_str()?, said))
        })
        .take(STEPS)
        .collect();
    if failed.is_empty() {
        return vec![step("", &lines)];
    }
    failed
}

impl<E: ProcessExecutor> GitHubService<E> {
    /// What the steps of the Actions job `job` that failed said, shortened.
    pub(super) fn failed_job_log(
        &self,
        repository: &GitHubRepoKey,
        job: u64,
        cancellation: &CancellationToken,
    ) -> Result<Vec<FailedStep>, GitHubError> {
        repository.validate()?;
        let endpoint = format!(
            "repos/{}/{}/actions/jobs/{job}",
            repository.owner, repository.name
        );
        let host = repository.authority();
        // `gh run view` reads the log of every job, and only once all of them
        // are through.
        let logs = format!("{endpoint}/logs");
        let knows_no_flag = |error: &GitHubError| error.reported_detail().contains("unknown flag");
        // GitHub keeps them for a while.
        let is_gone = |error: &GitHubError| {
            let said = error.reported_detail();
            said.contains("HTTP 404") || said.contains("HTTP 410")
        };
        let read = |arguments: &[&str]| {
            let command = self
                .gh_command(["api", "--hostname", &host])
                .args(arguments)
                .timeout(LOG_TIMEOUT)
                .output_limits(LOG_BYTES, 64 * 1024);
            self.run_answered(&command, repository, cancellation, |error| {
                knows_no_flag(error) || is_gone(error)
            })
        };
        // A gh that knows the flag refuses a log with colours without it.
        let output = match read(&["--allow-escape-sequences", &logs]) {
            Err(error) if knows_no_flag(&error) => read(&[&logs]),
            read => read,
        };
        let output = match output {
            Ok(output) => output,
            Err(error) if is_gone(&error) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        // Without its steps, the end of the log still says why.
        let steps = read(&[&endpoint])
            .ok()
            .and_then(|output| serde_json::from_slice(&output.stdout).ok())
            .unwrap_or_default();
        Ok(failed_steps(
            &steps,
            &String::from_utf8_lossy(&output.stdout),
        ))
    }

    /// Has the jobs of the Actions run `run` that failed run again, with those
    /// that depend on them.
    pub(super) fn rerun_failed_jobs_of(
        &self,
        repository: &GitHubRepoKey,
        run: u64,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        self.with_transport_scope(&repository.authority(), "core", || {
            repository.validate()?;
            if let Some(limit) = polling::rate_limit_for(&repository.authority(), "core") {
                return Err(GitHubError::RateLimited { limit });
            }
            let command = self.gh_command([
                "api",
                "--method",
                "POST",
                "--hostname",
                &repository.authority(),
                &format!(
                    "repos/{}/{}/actions/runs/{run}/rerun-failed-jobs",
                    repository.owner, repository.name
                ),
            ]);
            let output = match self.execute(&command, cancellation) {
                Ok(output) if output.success => return Ok(ReviewMutationOutcome::Applied(())),
                Ok(output) => output,
                Err(failure) if failure.started => {
                    return Ok(ReviewMutationOutcome::OutcomeUnknown { failure });
                }
                Err(failure) => return Ok(ReviewMutationOutcome::NotApplied { failure }),
            };
            if let Some(limit) =
                classify_failure(&output.stdout, &output.stderr, &polling::resource())
            {
                polling::failed(&repository.authority(), &GitHubError::RateLimited { limit });
            }
            let refused = String::from_utf8_lossy(&output.stderr).contains("(HTTP 4");
            let failure = parse_warning(
                &self.gh,
                output,
                "GitHub did not confirm running the checks again".into(),
            );
            Ok(if refused {
                ReviewMutationOutcome::NotApplied { failure }
            } else {
                ReviewMutationOutcome::OutcomeUnknown { failure }
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOGGED: &str = "2026-10-13T00:00:02.1234567Z";

    fn job(steps: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"steps": steps})
    }

    fn step(name: &str, conclusion: &str, started: u32, completed: u32) -> serde_json::Value {
        serde_json::json!({"name": name, "conclusion": conclusion,
            "started_at": format!("2026-10-13T00:00:{started:02}Z"),
            "completed_at": format!("2026-10-13T00:00:{completed:02}Z")})
    }

    fn logged(lines: impl IntoIterator<Item = String>) -> String {
        lines
            .into_iter()
            .map(|line| format!("{LOGGED} {line}\n"))
            .collect()
    }

    #[test]
    fn a_failure_before_a_long_run_of_passes_is_kept_with_the_end() {
        let mut lines = vec!["running 201 tests".to_owned(); 300];
        lines.extend([
            "test cache::keys_by_locale ... FAILED".to_owned(),
            "thread 'cache::keys_by_locale' panicked at src/cache.rs:12:5:".to_owned(),
            "assertion `left == right` failed".to_owned(),
        ]);
        lines.extend((0..199).map(|test| format!("test other::{test} ... ok")));
        lines.push("##[error]Process completed with exit code 101.".to_owned());
        let steps = failed_steps(
            &job(serde_json::json!([step("Run tests", "failure", 2, 2)])),
            &logged(lines),
        );
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].name, "Run tests");
        let shown = steps[0].to_string();
        for kept in [
            "test cache::keys_by_locale ... FAILED",
            "panicked at src/cache.rs:12:5:",
            "assertion `left == right` failed",
            "Error: Process completed with exit code 101.",
            "… 300 lines left out …",
        ] {
            assert!(shown.contains(kept), "{kept} in {shown}");
        }
        let kept: usize = steps[0]
            .parts
            .iter()
            .map(|part| match part {
                LogPart::Lines(lines) => lines.len(),
                LogPart::LeftOut(_) => 0,
            })
            .sum();
        // The three that name it with as many after the last, and the end.
        assert_eq!(kept, 3 + AFTER_NAMED + LAST_LINES);
    }

    #[test]
    fn a_long_step_that_names_no_problem_shows_its_end() {
        let lines = (0..100).map(|line| format!("line {line}")).collect();
        let parts = excerpt_of(lines);
        let [LogPart::LeftOut(60), LogPart::Lines(shown)] = &parts[..] else {
            panic!("the last lines, and how many are left out");
        };
        assert_eq!(shown.len(), STEP_LINES);
        assert_eq!(shown.last().unwrap(), "line 99");
    }

    const LOG: &str = "\u{feff}2026-10-13T00:00:01.0Z Set up\n\
        2026-10-13T00:00:02.1Z ##[group]Run cargo build\n\
        2026-10-13T00:00:02.2Z built\n\
        2026-10-13T00:00:02.3Z ##[group]Run cargo fmt\n\
        2026-10-13T00:00:02.4Z ##[endgroup]\n\
        2026-10-13T00:00:03.1Z \u{1b}[31mDiff in\u{1b}[0m a.rs\n\
        2026-10-13T00:00:04.1Z 10%\r100%\n\
        2026-10-13T00:00:04.2Z ##[error]Process completed with exit code 1.\n\
        2026-10-13T00:00:04.3Z ##[group]Run cat notes\n\
        2026-10-13T00:00:05.0Z ##[error]No files\n\
        2026-10-13T00:00:06.0Z Cleaning up\n";

    fn said(steps: Vec<FailedStep>) -> Vec<(String, String)> {
        steps
            .iter()
            .map(|step| (step.name.clone(), step.to_string()))
            .collect()
    }

    #[test]
    fn a_step_is_told_from_those_that_share_its_first_and_last_seconds() {
        let steps = job(serde_json::json!([
            step("Build", "success", 2, 2),
            step("Format", "failure", 2, 4),
            step("Notes", "success", 4, 5),
        ]));
        assert_eq!(
            said(failed_steps(&steps, LOG)),
            [(
                "Format".to_owned(),
                "Run cargo fmt\nDiff in a.rs\n100%\nError: Process completed with exit code 1."
                    .to_owned()
            )]
        );
    }

    #[test]
    fn a_job_that_names_no_failed_step_shows_its_own_end() {
        for unnamed in [
            serde_json::Value::Null,
            job(serde_json::json!([step("Build", "success", 2, 2)])),
            // A step whose lines aren't there.
            job(serde_json::json!([step("Later", "failure", 30, 40)])),
        ] {
            let said = said(failed_steps(&unnamed, LOG));
            let [(name, text)] = &said[..] else {
                panic!("{said:?}");
            };
            assert_eq!(name, "");
            assert!(text.starts_with("Set up\n") && text.ends_with("Error: No files"));
        }
        assert!(failed_steps(&serde_json::Value::Null, "").is_empty());
    }

    /// Answers each call with the next of `answers`: whether it succeeded, and
    /// what it printed or said on stderr.
    struct Forge {
        answers: Mutex<VecDeque<(bool, &'static str)>>,
        asked: Mutex<Vec<String>>,
    }

    impl ProcessExecutor for Forge {
        fn execute(
            &self,
            command: &CommandSpec,
            _cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let asked: Vec<_> = command
                .arguments
                .iter()
                .map(|argument| argument.to_string_lossy())
                .collect();
            self.asked.lock().unwrap().push(asked.join(" "));
            let (success, said) = self.answers.lock().unwrap().pop_front().unwrap();
            let (stdout, stderr) = if success { (said, "") } else { ("", said) };
            Ok(ProcessOutput {
                success,
                exit_code: Some(i32::from(!success)),
                signal: None,
                stdout: stdout.into(),
                stderr: stderr.into(),
            })
        }
    }

    fn forge(
        answers: impl IntoIterator<Item = (bool, &'static str)>,
    ) -> (Arc<Forge>, GitHubService<Forge>, GitHubRepoKey) {
        let forge = Arc::new(Forge {
            answers: Mutex::new(answers.into_iter().collect()),
            asked: Mutex::default(),
        });
        (
            forge.clone(),
            GitHubService::new("gh", forge),
            GitHubRepoKey::new("check-logs.invalid", None, "o", "r").unwrap(),
        )
    }

    #[test]
    fn a_log_is_read_by_a_gh_that_knows_no_escape_flag_and_is_gone_once_expired() {
        let (forge, service, repository) = forge([
            (false, "unknown flag: --allow-escape-sequences"),
            (true, LOG),
            (false, "gh: Server Error (HTTP 500)"),
            (false, "gh: Gone (HTTP 410)"),
            (
                false,
                "gh: Must have admin rights to Repository. (HTTP 403)",
            ),
        ]);
        let cancellation = CancellationToken::new();
        let read = || service.failed_job_log(&repository, 7, &cancellation);
        assert_eq!(read().unwrap()[0].name, "");
        assert!(read().unwrap().is_empty());
        assert!(
            read()
                .unwrap_err()
                .reported_detail()
                .contains("Must have admin rights")
        );
        let asked = forge.asked.lock().unwrap();
        assert_eq!(
            asked[..3],
            [
                "api --hostname check-logs.invalid --allow-escape-sequences repos/o/r/actions/jobs/7/logs",
                "api --hostname check-logs.invalid repos/o/r/actions/jobs/7/logs",
                "api --hostname check-logs.invalid repos/o/r/actions/jobs/7",
            ]
        );
    }

    #[test]
    fn github_s_answer_to_running_again_says_whether_it_does() {
        let (forge, service, repository) = forge([
            (true, "{}"),
            (false, "gh: This workflow run cannot be retried (HTTP 403)"),
            (false, "unexpected EOF"),
        ]);
        let ask = || {
            service
                .rerun_failed_jobs_of(&repository, 5, &CancellationToken::new())
                .unwrap()
        };
        assert!(matches!(ask(), ReviewMutationOutcome::Applied(())));
        let ReviewMutationOutcome::NotApplied { failure } = ask() else {
            panic!("it was refused");
        };
        assert!(
            failure
                .stderr_reason()
                .unwrap()
                .contains("cannot be retried")
        );
        assert!(matches!(
            ask(),
            ReviewMutationOutcome::OutcomeUnknown { .. }
        ));
        assert_eq!(
            forge.asked.lock().unwrap()[0],
            "api --method POST --hostname check-logs.invalid repos/o/r/actions/runs/5/rerun-failed-jobs"
        );
    }
}
