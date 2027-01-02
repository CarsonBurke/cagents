//! Plain tables for interactive CLI output; JSON uses explicit command DTOs.
use std::{
    borrow::Cow,
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::CommandOutput;

/// Render a successful listing in the requested format.
pub(super) fn listing_output<T>(
    command: &'static str,
    listing: T,
    human_output: bool,
    human: impl FnOnce(T) -> String,
    data: impl FnOnce(T) -> Value,
) -> CommandOutput {
    let (human, data) = if human_output {
        (human(listing), Value::Null)
    } else {
        (String::new(), data(listing))
    };
    CommandOutput {
        command,
        human,
        data,
    }
}

pub(super) fn plain(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// `text` as the CLI shows a name someone chose or a provider gave, such as
/// an account's label or email: without the characters that show nothing,
/// such as zero-width spaces and direction overrides, which would let two
/// names look alike yet differ or turn the text after them around, and with
/// each run of whitespace or control characters as one space, which could
/// otherwise end a line or read as a column's gap.
pub(super) fn visible(text: &str) -> String {
    use unicode_properties::{GeneralCategory, GeneralCategoryGroup, UnicodeGeneralCategory};
    let visible: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|&c| {
            // Combining marks are zero-width but change what they follow.
            c.general_category_group() == GeneralCategoryGroup::Mark
                || (c.general_category() != GeneralCategory::Format
                    && (c.is_whitespace() || c.width().is_some_and(|width| width > 0)))
        })
        .collect();
    visible.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// [`visible`] `text`, or None when nothing of it shows.
pub(super) fn shown(text: &str) -> Option<String> {
    Some(visible(text)).filter(|text| !text.is_empty())
}

pub(super) fn table<const N: usize>(
    headers: [&str; N],
    rows: Vec<[String; N]>,
    empty: &str,
) -> String {
    render(&headers, rows.into_iter().map(Vec::from).collect(), empty)
}

/// A [`table`] without the columns no row has a value for, so a fact every
/// row lacks costs no space.
pub(super) fn sparse_table<const N: usize>(
    headers: [&str; N],
    rows: Vec<[String; N]>,
    empty: &str,
) -> String {
    let kept = columns_in_use(&rows);
    table_of(headers, rows, kept, empty)
}

/// Which of `rows`' columns any row has a value for. A value of `-` counts
/// as none. Tables of one listing that share these keep the same columns.
pub(super) fn columns_in_use<const N: usize>(rows: &[[String; N]]) -> [bool; N] {
    std::array::from_fn(|index| {
        rows.iter()
            .any(|row| !row[index].is_empty() && row[index] != "-")
    })
}

/// A [`table`] of only the columns `kept` marks.
pub(super) fn table_of<const N: usize>(
    headers: [&str; N],
    rows: Vec<[String; N]>,
    kept: [bool; N],
    empty: &str,
) -> String {
    let pick = |row: [String; N]| -> Vec<String> {
        row.into_iter()
            .zip(kept)
            .filter_map(|(value, kept)| kept.then_some(value))
            .collect()
    };
    render(
        &pick(headers.map(str::to_owned))
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        rows.into_iter().map(pick).collect(),
        empty,
    )
}

fn render(headers: &[&str], rows: Vec<Vec<String>>, empty: &str) -> String {
    if rows.is_empty() {
        return empty.into();
    }
    let columns = headers.len();
    let rows = rows
        .into_iter()
        .map(|row| row.iter().map(|value| plain(value)).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let widths: Vec<usize> = (0..columns)
        .map(|index| {
            rows.iter()
                .map(|row| row[index].as_str().width())
                .max()
                .unwrap_or(0)
                .max(headers[index].width())
        })
        .collect();
    let line = |row: &[String]| {
        row.iter()
            .enumerate()
            .map(|(index, value)| {
                if index + 1 == columns {
                    value.clone()
                } else {
                    format!(
                        "{value}{}",
                        " ".repeat(widths[index].saturating_sub(value.as_str().width()) + 2)
                    )
                }
            })
            .collect::<String>()
            .trim_end()
            .to_owned()
    };
    let titles: Vec<String> = headers.iter().map(|&header| header.to_owned()).collect();
    std::iter::once(line(&titles))
        .chain(rows.iter().map(|row| line(row)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The fewest characters a listed session or agent ID is shown by. Eight
/// hexadecimal digits keep a prefix unique among the few hundred sessions
/// and agents one daemon hosts, and the commands that name them, such as
/// `send`, `transcript`, `agent` and `terminal`, accept a unique prefix.
pub(super) const MIN_ABBREVIATION: usize = 8;

/// The shortest prefix length, at least [`MIN_ABBREVIATION`], that tells
/// every one of `ids` apart, as Git abbreviates object names. One length
/// serves a whole listing, so its ID column stays aligned. A prefix never
/// ends at a UUID's hyphen.
pub(super) fn abbreviation<'a>(ids: impl IntoIterator<Item = &'a str>) -> usize {
    let mut ids: Vec<&str> = ids.into_iter().collect();
    ids.sort_unstable();
    ids.dedup();
    let longest = ids.iter().map(|id| id.len()).max().unwrap_or(0);
    let mut length = MIN_ABBREVIATION;
    while length < longest
        && (ids
            .windows(2)
            .any(|pair| prefix(pair[0], length) == prefix(pair[1], length))
            || ids.iter().any(|id| prefix(id, length).ends_with('-')))
    {
        length += 1;
    }
    length
}

/// The shortest prefix length, at least [`MIN_ABBREVIATION`], that tells
/// every one of `shown` apart from every other ID in `known` (whether or not
/// `known` already contains `shown`). Collisions only between unlisted IDs in
/// `known` do not lengthen the displayed prefixes. One length serves a whole
/// listing, so its ID column stays aligned. A prefix never ends at a UUID's
/// hyphen.
pub(super) fn abbreviation_among<'a>(
    shown: impl IntoIterator<Item = &'a str>,
    known: impl IntoIterator<Item = &'a str>,
) -> usize {
    let mut shown: Vec<&str> = shown.into_iter().collect();
    shown.sort_unstable();
    shown.dedup();
    if shown.is_empty() {
        return MIN_ABBREVIATION;
    }
    let mut universe: Vec<&str> = shown.iter().copied().chain(known).collect();
    universe.sort_unstable();
    universe.dedup();
    let neighbors: Vec<(&str, &str)> = shown
        .iter()
        .flat_map(|&id| {
            let index = universe
                .binary_search(&id)
                .expect("every shown ID is in the universe");
            let prev = index.checked_sub(1).map(|i| (universe[i], id));
            let next = universe.get(index + 1).map(|&other| (id, other));
            prev.into_iter().chain(next)
        })
        .collect();
    let longest = shown.iter().map(|id| id.chars().count()).max().unwrap_or(0);
    let mut length = MIN_ABBREVIATION;
    while length < longest
        && (neighbors
            .iter()
            .any(|&(a, b)| prefix(a, length) == prefix(b, length))
            || shown
                .iter()
                .any(|id| length < id.chars().count() && prefix(id, length).ends_with('-')))
    {
        length += 1;
    }
    length
}

/// `id` cut to `length` characters, whole when it is no longer.
pub(super) fn prefix(id: &str, length: usize) -> &str {
    id.char_indices()
        .nth(length)
        .map_or(id, |(end, _)| &id[..end])
}

/// `text` in at most `width` columns, ending in an ellipsis when cut.
pub(super) fn clip(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if text.width() <= width {
        return text.to_owned();
    }
    // A variation selector can widen the preceding character. Count the
    // whole grapheme, so even the last one fits beside the ellipsis.
    let mut end = 0;
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        used += grapheme.width();
        if used >= width {
            break;
        }
        end += grapheme.len();
    }
    format!("{}…", text[..end].trim_end())
}

/// `path` in at most `width` columns, starting with an ellipsis when cut,
/// so it keeps its end: "…/repositories/notes". Where it can, the cut falls
/// at a `/`, so what is left begins with a whole name.
pub(super) fn clip_start(path: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if path.width() <= width {
        return path.to_owned();
    }
    let mut start = path.len();
    let mut used = 0;
    for (index, grapheme) in path.grapheme_indices(true).rev() {
        used += grapheme.width();
        if used >= width {
            break;
        }
        start = index;
    }
    let kept = &path[start..];
    let kept = match kept.find('/') {
        Some(slash) if slash > 0 && slash + 1 < kept.len() => &kept[slash..],
        _ => kept,
    };
    format!("…{kept}")
}

/// `path` as a listing scoped to the checkout at `root` shows it: relative
/// to that root or `.` for the root itself. Absolute local paths may use
/// `~` so they can be reused in this shell.
pub(super) fn location(path: &Path, root: Option<&Path>) -> String {
    if cagents::device::is_remote() {
        return location_in(path, root, None);
    }
    location_in(
        path,
        root,
        std::env::var_os("HOME").as_deref().map(Path::new),
    )
}

/// The project whose registry key is `repository`, by its checkout's path,
/// which every command taking a project accepts.
pub(super) fn project_location(repository: &Path) -> String {
    location(&project_folder(repository), None)
}

/// [`cagents::project_location::project_folder`], which may have to ask Git,
/// once for each project however many rows of a listing name it.
pub(super) fn project_folder(repository: &Path) -> PathBuf {
    static FOUND: Mutex<BTreeMap<PathBuf, PathBuf>> = Mutex::new(BTreeMap::new());
    FOUND
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(repository.to_path_buf())
        .or_insert_with(|| cagents::project_location::project_folder(repository))
        .clone()
}

fn location_in(path: &Path, root: Option<&Path>, home: Option<&Path>) -> String {
    if let Some(relative) = root.and_then(|root| path.strip_prefix(root).ok()) {
        return if relative.as_os_str().is_empty() {
            ".".into()
        } else {
            relative.display().to_string()
        };
    }
    match home
        .filter(|home| home.is_absolute())
        .and_then(|home| path.strip_prefix(home).ok())
    {
        Some(relative) if !relative.as_os_str().is_empty() => {
            format!("~/{}", relative.display())
        }
        _ => path.display().to_string(),
    }
}

/// A listing's next steps, each a runnable command and what it does, in the
/// one line every command ends its output with: "hint: `cagents …` does this;
/// `cagents …` that". Empty when there are none.
pub(super) fn hint<S: AsRef<str>>(steps: &[(S, &str)]) -> String {
    if steps.is_empty() {
        return String::new();
    }
    let steps = steps
        .iter()
        .map(|(command, does)| format!("`{}` {does}", command.as_ref()))
        .collect::<Vec<_>>();
    format!("hint: {}", steps.join("; "))
}

/// How a hint names this program: with the device this command ran
/// against, so a suggested command reaches the same daemon.
pub(super) fn program() -> String {
    match cagents::device::selected() {
        Some(device) => device_program(&device.name),
        None if cagents::device::local_chosen() => device_program("local"),
        None => "cagents".into(),
    }
}

pub(super) fn device_program(device: &str) -> String {
    // A name beginning with '-' needs '=' so clap does not see another flag.
    let separator = if device.starts_with('-') { '=' } else { ' ' };
    format!("cagents --device{separator}{}", shell_word(device))
}

/// Qualify commands in the daemon's own recovery instructions. The wire
/// carries these as prose, which can also contain a provider failure or an
/// echoed handle. Only change the known instruction at the end of the reason.
pub(super) fn daemon_diagnostic(message: &str) -> Cow<'_, str> {
    if !cagents::device::is_remote() && !cagents::device::local_chosen() {
        return Cow::Borrowed(message);
    }
    qualify_daemon_hint(message, program)
}

pub(super) fn qualify_diagnostic(message: &mut String) {
    if let Cow::Owned(rendered) = daemon_diagnostic(message) {
        *message = rendered;
    }
}

fn qualify_daemon_hint(message: &str, program: impl FnOnce() -> String) -> Cow<'_, str> {
    let Some(start) = daemon_hint_start(message) else {
        return Cow::Borrowed(message);
    };
    let (reason, hint) = message.split_at(start);
    Cow::Owned(format!(
        "{reason}{}",
        hint.replace("`cagents ", &format!("`{} ", program()))
    ))
}

fn daemon_hint_start(message: &str) -> Option<usize> {
    const HINT_SUFFIXES: &[&str] = &[
        "; list them with `cagents sessions --all`",
        "; `cagents resume` lists the stopped sessions you can resume",
        "; list them with `cagents ls --channel` or `cagents ls --all`",
        "; list them with `cagents channel list`",
        ", from `cagents channel list`",
        ". Run `cagents daemon status` to check progress.",
        ". Ask the person to run `cagents usage`.",
        ". Ask the person to run `cagents bot list`.",
    ];
    if let Some(reason) = HINT_SUFFIXES
        .iter()
        .find_map(|hint| message.strip_suffix(hint))
    {
        return Some(reason.len());
    }

    // A follow-up may report the same refusal while it explains why an
    // earlier message could not be handed to this agent yet.
    let message = message
        .strip_suffix(". Send this once it has")
        .unwrap_or(message);
    if let Some(start) = capacity_hint_start(message) {
        return Some(start);
    }

    if let Some((reason, tail)) = message.rsplit_once("`cagents agent close ") {
        if let Some(agent) = tail.strip_suffix("`, then start another")
            && agent.parse::<cagents::model::AgentId>().is_ok()
            && reason.ends_with(". Whoever started this agent can instead run ")
        {
            return Some(reason.len());
        }
        if let Some(agent) = tail
            .strip_suffix("`, then try again.")
            .filter(|_| reason.ends_with(". Close it with "))
            .or_else(|| {
                tail.strip_suffix(
                    "`, and ask the owners of the other running work before trying again.",
                )
                .filter(|_| reason.ends_with(". Close your agent with "))
            })
            && agent.len() == 8
            && agent.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Some(reason.len());
        }
    }

    let (reason, tail) = message.rsplit_once("`cagents resume ")?;
    let (session, rest) = tail.split_once('`')?;
    session.parse::<cagents::model::TerminalId>().ok()?;
    let is_recovery = match rest {
        ", or message another session from `cagents sessions --all`" => {
            reason.ends_with(". Resume its conversation first with ")
        }
        "; message another session from `cagents sessions --all` meanwhile" => {
            reason.ends_with(". The person can resume its conversation with ")
        }
        "" => reason.ends_with(
            "The daemon restarted since its provider last ran, so it cannot tell whether that process still writes the conversation. Once it has ended, resume it with ",
        ),
        " to reopen the conversation and its terminal before sending a prompt" => {
            reason == "Run " || reason.ends_with("Cannot reopen the agent's conversation: Run ")
        }
        ", then send the message again" => {
            reason.ends_with("so it was not started once more. Run ")
                || reason.ends_with(
                    "so it was not started again. Resuming keeps them for the chat's draft, unsent. Run ",
                )
        }
        " again to restore the paired terminal" => reason.ends_with(". Run "),
        _ => false,
    };
    is_recovery.then_some(reason.len())
}

fn capacity_hint_start(message: &str) -> Option<usize> {
    const INSPECT: &str =
        "\n\nClose a chat you have finished with, then try again; `cagents chat capacity` lists ";
    const SET: &str = " To allow more at once, run `cagents chat capacity set ";
    let (heading, tail) = message.rsplit_once(INSPECT)?;
    if !heading
        .lines()
        .last()?
        .contains("No room for another chat: ")
    {
        return None;
    }
    let detail = if let Some((detail, limit)) = tail.split_once(SET) {
        limit.strip_suffix("`.")?.parse::<u32>().ok()?;
        detail
    } else {
        tail
    };
    (!detail.contains('`') && detail.ends_with("don't count.")).then_some(heading.len())
}

/// `word` quoted for a shell when it needs to be, which a `~` that shortens
/// a path doesn't.
pub(super) fn shell_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./~:@%+=,".contains(c))
    {
        word.to_owned()
    } else {
        cagents::process::shell_quote(word)
    }
}

/// `text` with the home directory in any path it holds shortened to `~`,
/// as [`location`] shows a path.
pub(super) fn home_shortened(text: &str) -> String {
    home_shortened_in(text, std::env::var("HOME").ok().as_deref())
}

fn home_shortened_in(text: &str, home: Option<&str>) -> String {
    match home.map(|home| home.trim_end_matches('/')) {
        Some(home) if home.starts_with('/') && home.len() > 1 => {
            text.replace(&format!("{home}/"), "~/")
        }
        _ => text.to_owned(),
    }
}

/// A byte count in the largest binary unit that keeps it at least one.
pub(super) fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

pub(super) fn relative_time(at_ms: u64, now_ms: u64) -> String {
    let future = at_ms > now_ms;
    let seconds = at_ms.abs_diff(now_ms) / 1000;
    let (amount, unit) = if seconds < 60 {
        (seconds, "sec")
    } else if seconds < 3600 {
        (seconds / 60, "min")
    } else if seconds < 86400 {
        (seconds / 3600, "hr")
    } else if seconds < 172800 {
        (1, "day")
    } else {
        (seconds / 86400, "days")
    };
    if seconds == 0 {
        "just now".into()
    } else if future {
        format!("in {amount} {unit}")
    } else {
        format!("{amount} {unit} ago")
    }
}

/// How long has passed since `since_ms` as of `now_ms`, for wait durations
/// such as `(waiting 12 min)`. Clock skew where `since_ms > now_ms` reads as
/// `<1 min`.
pub(crate) fn elapsed(since_ms: u64, now_ms: u64) -> String {
    let seconds = now_ms.saturating_sub(since_ms) / 1000;
    if seconds < 60 {
        "<1 min".into()
    } else if seconds < 3600 {
        format!("{} min", seconds / 60)
    } else if seconds < 86400 {
        format!("{} hr", seconds / 3600)
    } else if seconds < 172800 {
        "1 day".into()
    } else {
        format!("{} days", seconds / 86400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clipped_path_keeps_its_end_from_a_whole_name() {
        assert_eq!(clip_start("~/src/notes", 20), "~/src/notes");
        assert_eq!(
            clip_start("/home/person/repositories/notes", 22),
            "…/repositories/notes"
        );
        // A leaf wider than the room is cut within it.
        assert_eq!(
            clip_start("/a/very-long-directory-name", 12),
            "…ectory-name"
        );
    }

    /// Characters that show nothing are left out, so two names that look
    /// alike are told apart, and whitespace reads as one space, not a line's
    /// end or a gap between columns.
    #[test]
    fn a_chosen_name_is_shown_as_it_reads() {
        assert_eq!(visible("team\r\nplan"), "team plan");
        assert_eq!(visible("  team \t plan  "), "team plan");
        assert_eq!(visible("\u{202E}krow\u{2066}"), "krow");
        assert_eq!(visible("wo\u{200B}rk\u{FEFF}"), "work");
        // A combining accent stays on its letter.
        assert_eq!(visible("e\u{301}quipe"), "e\u{301}quipe");
        assert_eq!(shown("\u{200B}\u{200D} "), None);
        assert_eq!(shown(" a "), Some("a".into()));
    }

    #[test]
    fn daemon_hints_only_qualify_recognized_instructions() {
        fn qualify(message: &str) -> Cow<'_, str> {
            qualify_daemon_hint(message, || device_program("-desk"))
        }

        let session = "00000000-0000-4000-8000-000000000001";
        let before = format!(
            "Cannot reopen the agent's conversation: The daemon restarted since its provider last ran, so it cannot tell whether that process still writes the conversation. Once it has ended, resume it with `cagents resume {session}`"
        );
        for message in [
            before.clone(),
            format!("Not sent: Earlier message: {before}. Send this once it has"),
            format!(
                "Cannot reopen the agent's conversation: Run `cagents resume {session}` to reopen the conversation and its terminal before sending a prompt"
            ),
            format!(
                "Codex stopped again before it finished a turn, so it was not started once more. Run `cagents resume {session}`, then send the message again"
            ),
            format!(
                "Codex stopped with messages still queued, so it was not started again. Resuming keeps them for the chat's draft, unsent. Run `cagents resume {session}`, then send the message again"
            ),
        ] {
            assert_eq!(
                qualify(&message),
                message.replace("`cagents resume", "`cagents --device=-desk resume")
            );
        }
        let earlier = "The provider mentioned `cagents resume`.";
        let retry = "again to restore the paired terminal";
        let before = format!("{earlier} Run `cagents resume {session}` {retry}");
        assert_eq!(
            qualify(&before),
            format!("{earlier} Run `cagents --device=-desk resume {session}` {retry}")
        );
        let before = "No session or agent matches `cagents sessions --all`; list them with `cagents sessions --all`";
        assert_eq!(
            qualify(before),
            "No session or agent matches `cagents sessions --all`; list them with `cagents --device=-desk sessions --all`"
        );
        let draining = "The background service is stopping. It's waiting for its chats and terminals to close. Run `cagents daemon status` to check progress.";
        assert_eq!(
            qualify(draining),
            draining.replace(
                "`cagents daemon status`",
                "`cagents --device=-desk daemon status`"
            )
        );
        let refused = format!(
            "Muse stopped, and this chat can't start it again. Whoever started this agent can instead run `cagents agent close {session}`, then start another"
        );
        assert_eq!(
            qualify(&refused),
            refused.replace("`cagents agent", "`cagents --device=-desk agent")
        );
        let at_maximum = "No room for another chat: the limit is reached.\n\nClose a chat you have finished with, then try again; `cagents chat capacity` lists the open ones. Chats that only show saved history don't count.";
        assert_eq!(
            qualify(at_maximum),
            at_maximum.replace(
                "`cagents chat capacity`",
                "`cagents --device=-desk chat capacity`"
            )
        );
        for untouched in [
            "The provider said `cagents resume`",
            "Already qualified; list them with `cagents --device=-desk sessions --all`",
            "Link it again with `cagents device link`",
            "Session stopped. Resume its conversation first with `cagents resume $(command)`, or message another session from `cagents sessions --all`",
        ] {
            assert_eq!(qualify(untouched), untouched);
        }
    }

    #[test]
    fn a_listing_runs_only_the_requested_renderer() {
        let human = listing_output("fixture.list", "item", true, String::from, |_| {
            panic!("rendered JSON for a human listing")
        });
        assert_eq!(human.human, "item");
        assert_eq!(human.data, Value::Null);

        let json = listing_output(
            "fixture.list",
            "item",
            false,
            |_| panic!("rendered a human listing for JSON"),
            Value::from,
        );
        assert!(json.human.is_empty());
        assert_eq!(json.data, "item");
    }

    #[test]
    fn notes_shorten_the_home_directory_in_the_paths_they_quote() {
        let error = "fatal: cannot open /home/me/repo/.git: denied";
        assert_eq!(
            home_shortened_in(error, Some("/home/me/")),
            "fatal: cannot open ~/repo/.git: denied"
        );
        assert_eq!(
            home_shortened_in("/home/meg/x", Some("/home/me")),
            "/home/meg/x"
        );
        assert_eq!(home_shortened_in("/x", Some("/")), "/x");
        assert_eq!(home_shortened_in("/x", None), "/x");
    }

    #[test]
    fn hinted_words_are_quoted_for_the_shell() {
        assert_eq!(shell_word("redact"), "redact");
        assert_eq!(shell_word("~/a/b-c"), "~/a/b-c");
        assert_eq!(shell_word("Just Make Money"), "'Just Make Money'");
        assert_eq!(shell_word("it's"), r"'it'\''s'");
        assert_eq!(shell_word(""), "''");
    }

    #[test]
    fn cli_relative_times_handle_clock_skew_without_raw_epoch_values() {
        assert_eq!(relative_time(120_000, 120_000), "just now");
        assert_eq!(relative_time(60_000, 120_000), "1 min ago");
        assert_eq!(relative_time(180_000, 120_000), "in 1 min");
        assert_eq!(relative_time(0, 7_200_000), "2 hr ago");
        assert_eq!(relative_time(0, 172_800_000), "2 days ago");
    }

    #[test]
    fn cli_elapsed_formats_wait_durations_and_handles_clock_skew() {
        assert_eq!(elapsed(120_000, 120_000), "<1 min");
        assert_eq!(elapsed(180_000, 120_000), "<1 min");
        assert_eq!(elapsed(61_000, 120_000), "<1 min");
        assert_eq!(elapsed(60_000, 120_000), "1 min");
        assert_eq!(elapsed(0, 5 * 60_000), "5 min");
        assert_eq!(elapsed(0, 2 * 3_600_000), "2 hr");
        assert_eq!(elapsed(0, 86_400_000), "1 day");
        assert_eq!(elapsed(0, 3 * 86_400_000), "3 days");
    }

    #[test]
    fn cli_sizes_use_binary_units() {
        assert_eq!(size(0), "0 B");
        assert_eq!(size(1023), "1023 B");
        assert_eq!(size(1536), "1.5 KiB");
        assert_eq!(size(5 * 1024 * 1024 * 1024), "5.0 GiB");
    }

    #[test]
    fn cli_table_aligns_wide_and_combining_names_and_has_an_empty_state() {
        assert_eq!(
            table(["NAME", "DEFAULT"], vec![], "No accounts"),
            "No accounts"
        );
        assert_eq!(
            table(
                ["NAME", "DEFAULT"],
                vec![
                    ["界".into(), "yes".into()],
                    ["e\u{301}".into(), "no".into()],
                ],
                "No accounts"
            ),
            "NAME  DEFAULT\n界    yes\ne\u{301}     no"
        );
    }

    #[test]
    fn cli_table_keeps_control_characters_inside_one_plain_row() {
        let output = table(["NAME"], vec![["name\n\t\u{1b}end".into()]], "No accounts");
        assert_eq!(output, "NAME\nname   end");
        assert!(!output.contains('\u{1b}'));
    }

    #[test]
    fn listed_ids_are_the_shortest_prefixes_that_tell_them_apart() {
        let a = "9f005968-f150-4c49-b1aa-c5431bab72f8";
        let b = "a669dbd8-ae3c-496e-96c8-0a9e2dca8d16";
        assert_eq!(abbreviation([a, b]), MIN_ABBREVIATION);
        assert_eq!(prefix(a, abbreviation([a, b])), "9f005968");
        // A repeated ID is one ID.
        assert_eq!(abbreviation([a, a]), MIN_ABBREVIATION);
        // Sharing the first eight digits, a prefix runs past the hyphen.
        let c = "9f005968-f1aa-4000-8000-000000000000";
        assert_eq!(prefix(a, abbreviation([a, c])), "9f005968-f15");
        let d = "9f005968-0000-4000-8000-000000000000";
        assert_eq!(prefix(a, abbreviation([a, d])), "9f005968-f");
        assert_eq!(abbreviation(std::iter::empty()), MIN_ABBREVIATION);
        assert_eq!(prefix("system", MIN_ABBREVIATION), "system");
        assert_eq!(prefix("界界界", 2), "界界");
    }

    #[test]
    fn listed_ids_disambiguate_against_unlisted_known_ids_without_unrelated_inflation() {
        let a = "9f005968-f150-4c49-b1aa-c5431bab72f8";
        let b = "9f005968-f1aa-4000-8000-000000000000";
        let c = "9f005968-0000-4000-8000-000000000000";
        let d = "a669dbd8-ae3c-496e-96c8-0a9e2dca8d16";
        let unlisted_1 = "00000000-0000-4000-8000-000000000001";
        let unlisted_2 = "00000000-0000-4000-8000-000000000002";

        // Unlisted collisions with a displayed ID expand its prefix past the shared run.
        assert_eq!(prefix(a, abbreviation_among([a], [a, b])), "9f005968-f15");
        assert_eq!(prefix(a, abbreviation_among([a], [c])), "9f005968-f");
        // Collisions only between unlisted IDs do not inflate displayed prefixes.
        assert_eq!(
            abbreviation_among([d], [unlisted_1, unlisted_2]),
            MIN_ABBREVIATION
        );
        // Duplicates and empty inputs behave like abbreviation().
        assert_eq!(abbreviation_among([a, a], [a]), MIN_ABBREVIATION);
        assert_eq!(
            abbreviation_among(std::iter::empty(), [a, b]),
            MIN_ABBREVIATION
        );
    }

    #[test]
    fn clipped_text_fits_its_width_and_says_it_was_cut() {
        assert_eq!(clip("short", 10), "short");
        assert_eq!(clip("exactly10!", 10), "exactly10!");
        assert_eq!(clip("one two three", 9), "one two…");
        assert_eq!(clip("界界界界", 5), "界界…");
        assert_eq!(clip("#\u{fe0f}abc", 2), "…");
        assert_eq!(clip_start("abc#\u{fe0f}", 2), "…");
        assert_eq!(clip("👩‍💻abc", 3), "👩‍💻…");
        assert_eq!(clip_start("abc👩‍💻", 3), "…👩‍💻");
        assert_eq!(clip("abc", 0), "");
        assert_eq!(clip_start("abc", 0), "");
    }

    #[test]
    fn locations_are_relative_to_the_listed_checkout_or_home() {
        let home = Some(Path::new("/home/me"));
        let root = Some(Path::new("/home/me/repo"));
        let at = |path: &str, root| location_in(Path::new(path), root, home);
        assert_eq!(at("/home/me/repo", root), ".");
        assert_eq!(at("/home/me/repo/.worktrees/fix", root), ".worktrees/fix");
        assert_eq!(at("/home/me/repository", root), "~/repository");
        assert_eq!(at("/home/me/other", None), "~/other");
        assert_eq!(at("/home/me", None), "/home/me");
        assert_eq!(at("/var/tmp/linked", root), "/var/tmp/linked");
        assert_eq!(
            location_in(Path::new("/srv/x"), None, Some(Path::new("relative"))),
            "/srv/x"
        );
    }

    #[test]
    fn project_locations_strip_only_a_dot_git_component_and_shorten_home() {
        let home = Some(Path::new("/home/me"));
        let shown = |repository: &str| {
            location_in(
                cagents::workspace_model::primary_checkout(Path::new(repository)),
                None,
                home,
            )
        };
        assert_eq!(shown("/tmp/atlas/.git"), "/tmp/atlas");
        assert_eq!(shown("/home/me/atlas/.git"), "~/atlas");
        assert_eq!(shown("/tmp/atlas.git"), "/tmp/atlas.git");
        assert_eq!(shown("/home/me/atlas.git"), "~/atlas.git");
        assert_eq!(shown("/tmp/nongit"), "/tmp/nongit");
        assert_eq!(shown("/home/me/nongit"), "~/nongit");
    }

    #[test]
    fn hints_are_runnable_commands_in_one_line() {
        let worktree_refusal = "A chat is running in this worktree (7584e428, metrics). \
             Close it with `cagents agent close 99998888`, then try again.";
        assert_eq!(
            qualify_daemon_hint(worktree_refusal, || device_program("fw16")),
            "A chat is running in this worktree (7584e428, metrics). \
             Close it with `cagents --device fw16 agent close 99998888`, then try again."
        );
        let mixed_refusal = "A chat is running in this worktree (7584e428, metrics; a1b2c3d4). \
             Close your agent with `cagents agent close 99998888`, and ask the owners of the other running work before trying again.";
        assert_eq!(
            qualify_daemon_hint(mixed_refusal, || device_program("fw16")),
            "A chat is running in this worktree (7584e428, metrics; a1b2c3d4). \
             Close your agent with `cagents --device fw16 agent close 99998888`, and ask the owners of the other running work before trying again."
        );
        // A linked computer names itself to no one, so the command does.
        for command in ["usage", "bot list"] {
            let refusal = |program: &str| {
                format!(
                    "An agent can't do this on another computer. Ask the person to run `{program} {command}`."
                )
            };
            assert_eq!(
                qualify_daemon_hint(&refusal("cagents"), || device_program("fw16")),
                refusal("cagents --device fw16")
            );
        }
        assert_eq!(hint::<&str>(&[]), "");
        assert_eq!(
            hint(&[
                ("cagents transcript SESSION", "reads one"),
                ("cagents ls --all", "lists every project"),
            ]),
            "hint: `cagents transcript SESSION` reads one; `cagents ls --all` lists every project"
        );
    }

    #[test]
    fn sparse_tables_drop_columns_no_row_has() {
        assert_eq!(
            sparse_table(
                ["A", "B", "C"],
                vec![
                    ["1".into(), "-".into(), "x".into()],
                    ["2".into(), String::new(), "y".into()],
                ],
                "None"
            ),
            "A  C\n1  x\n2  y"
        );
        assert_eq!(sparse_table(["A"], vec![], "None"), "None");
        assert_eq!(
            columns_in_use(&[["a".into(), "-".into()], [String::new(), "b".into()]]),
            [true, true]
        );
    }
}
