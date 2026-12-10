//! An answer's Markdown as the parser has to be handed it.
//!
//! The local Markdown parser preserves the pinned document semantics, and
//! three document-oriented choices would lose text from an agent's answer:
//!
//! - a `---` or `+++` line with text straight after it opens a front-matter
//!   block, and everything up to the next such line is discarded - which is
//!   every section of an answer that separates its sections with `---`;
//! - whatever reads as an HTML tag is dropped, so `Option<String>` written
//!   outside backticks arrives as `Option`, and `<details>` not at all;
//! - an indented code block comes out as an empty box, with its lines run into
//!   the paragraph that follows.
//!
//! Source normalization keeps these product choices separate from CommonMark
//! parsing: a separator is given a fourth
//! dash, which is still a separator and no longer front matter; a `<` that is
//! neither an autolink nor a line break is escaped, which is how Markdown
//! spells a literal one; and an indented block is fenced. Text inside a fence
//! or a code span is never touched, because nothing is interpreted there and
//! an escape would be shown. Only the parser sees the result - copying a
//! message still copies what the agent wrote.
//!
//! An answer arrives a few bytes at a time and is parsed as it grows, so the
//! rewrite is a function of the whole text so far that is computed a line at a
//! time. Nearly always the rewrite of a longer text extends the rewrite of the
//! shorter one, and only the new bytes are handed on. Two things are only
//! known later than they are read. Whether a `<` starts a link or a line
//! break is known once its `>` arrives, so while an answer may still grow the
//! end of its last line is kept back from the first `<` that could yet be
//! either - a word at most, and handed over as soon as the answer is known to
//! have ended. Whether a backtick opens a code span that runs on over the
//! following lines is known once the paragraph has ended or the span has
//! closed, and until then the span is taken to close. Where that turns out
//! wrong the caller is told to parse the answer again, which is rare and
//! always right.
//!
//! Math in TeX's own delimiters, `\(…\)` inline and `\[…\]` display, is
//! the third. Markdown reads `\(` as an escaped parenthesis, so the parser
//! would show `(a+b)`; it is handed `$\(a+b\)$` instead, which it reads as
//! math written in parentheses. Display math that runs over several lines,
//! in either spelling, is handed over on one line, the line ends kept as
//! [`LINE`] and [`CRLF`], so that a line inside it that reads as a list item
//! or a heading stays TeX. Whether a delimiter opens math is known once it
//! closes; until then it is shown as written, with its backslash, and when
//! it closes the caller is told to parse again from where it opened, which
//! is in the paragraph still being parsed.

/// What a line end inside display math is handed over as, so that the math
/// stays on one line of Markdown. The parser turns it back into the line end.
pub const LINE: char = '\u{2028}';
/// A `\r\n` line end inside display math.
pub const CRLF: char = '\u{2029}';

/// The fence an indented block is given. Longer than any fence an answer is
/// likely to quote, since the block's own lines could otherwise close it.
const FENCE: &str = "~~~~~~~~";

/// What the parser is to be given after an answer grew.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// More of the same document.
    Append(String),
    /// The whole document again, because what was handed over for the end of
    /// the answer no longer begins what that end became.
    Restart(String),
    /// What was handed over from byte `from` on, which was in the answer's
    /// unfinished end, is to be replaced by `text`.
    Replace { from: usize, text: String },
}

/// The rewrite of one answer, resumable from the last line it was sure of.
#[derive(Debug, Default, Clone)]
pub struct Source {
    blocks: Blocks,
    /// The bytes of the answer that were whole lines read for good, which is
    /// all `blocks` has been told about.
    consumed: usize,
    /// How much was handed over for those lines.
    settled: usize,
    /// What was handed over for the lines past `consumed`.
    tail: String,
    /// Whether those lines were read as they are only because the answer may
    /// still grow, and so have to be read again once it cannot.
    provisional: bool,
    /// Continuation was released; the next supplied body must replace the
    /// parser's prior text rather than append a second copy of its prefix.
    suspended: bool,
    seen: usize,
    literal_tail: bool,
    #[cfg(any(test, feature = "test-support"))]
    rewritten_bytes: usize,
}

impl Source {
    /// The caller has verified that the previously seen source is an exact
    /// prefix. Ordinary single-line appends cannot change the source rewrite;
    /// retain the unfinished tail without rescanning or cloning its old bytes.
    pub fn advance_append(&mut self, body: &str, open: bool) -> Step {
        if open
            && self.literal_tail
            && let Some(suffix) = body.get(self.seen..)
            && suffix.chars().all(|ch| {
                ch.is_alphanumeric()
                    || matches!(
                        ch,
                        ' ' | '.' | ',' | ':' | ';' | '?' | '!' | '/' | '(' | ')' | '=' | '+' | '-'
                    )
            })
        {
            self.tail.push_str(suffix);
            self.seen = body.len();
            return Step::Append(suffix.to_owned());
        }
        self.advance(body, open)
    }

    /// Advances over `body` as [`Self::advance_append`] does and hands the
    /// result to `markdown`, the parse of what was handed over so far.
    /// Returns the whole document when it has to be parsed again instead.
    pub fn advance_into(
        &mut self,
        body: &str,
        open: bool,
        markdown: &mut super::markdown::Content,
    ) -> Option<String> {
        match self.advance_append(body, open) {
            Step::Append(text) => {
                markdown.push_str(&text);
                None
            }
            Step::Replace { from, text } if markdown.replace_from(from, &text) => None,
            Step::Replace { .. } => match self.restart(body, open) {
                Step::Append(text) | Step::Restart(text) | Step::Replace { text, .. } => Some(text),
            },
            Step::Restart(text) => Some(text),
        }
    }

    pub fn retained_capacity(&self) -> usize {
        self.tail.capacity() + self.blocks.items.capacity() * std::mem::size_of::<usize>()
    }

    /// Takes `body`, the answer so far, of which everything up to the bytes
    /// seen last time is unchanged. `open` is whether more may follow.
    pub fn advance(&mut self, body: &str, open: bool) -> Step {
        if self.suspended {
            return self.restart(body, open);
        }
        let Some(rest) = body.get(self.consumed..) else {
            return self.restart(body, open);
        };
        let mut text = String::new();
        // The lines not yet read for good are read by a copy: what an
        // unfinished line turns out to be is only known once it ends, and an
        // open code span is only known to close once it has.
        let mut blocks = self.blocks.clone();
        let (mut at, mut settled, mut sure) = (0, 0, true);
        self.provisional = false;
        for line in rest.split_inclusive('\n') {
            #[cfg(any(test, feature = "test-support"))]
            {
                self.rewritten_bytes += line.len();
            }
            at += line.len();
            let complete = line.ends_with('\n');
            let beyond = Beyond {
                complete,
                open,
                following: &rest[at..],
            };
            let read = blocks.line(line, beyond, &mut text);
            self.provisional |= read != Read::Final;
            sure &= complete && read == Read::Final;
            if sure {
                self.blocks.clone_from(&blocks);
                self.consumed += line.len();
                settled = text.len();
            }
        }
        // What was handed over for the lines not read for good has to begin
        // what they became. Where it does not, the parser is told to replace
        // it from where the two part.
        let base = self.settled;
        self.settled += settled;
        let shared = common_prefix(&text, &self.tail);
        let step = if shared == self.tail.len() {
            None
        } else {
            Some(base + shared)
        };
        let tail = text[settled..].to_owned();
        text.drain(..step.map_or(self.tail.len(), |_| shared));
        self.tail = tail;
        self.seen = body.len();
        self.literal_tail = body.get(self.consumed..).is_some_and(|raw| {
            raw == self.tail
                && !raw.contains('\n')
                // A backslash may yet open math in TeX's delimiters.
                && !raw.ends_with('\\')
                && raw.chars().next().is_some_and(char::is_alphabetic)
        });
        match step {
            Some(from) => Step::Replace { from, text },
            None => Step::Append(text),
        }
    }

    /// Whether the answer's end was read on the assumption that more follows,
    /// and has to be taken again once the answer is known to have ended.
    pub fn provisional(&self) -> bool {
        self.provisional
    }

    /// Release potentially large unfinished lines without discarding rendered
    /// Markdown. Preserve whether finalization still owes the parser bytes.
    pub fn suspend(&mut self) {
        *self = self.presentation();
    }

    pub fn presentation(&self) -> Self {
        Self {
            provisional: self.provisional,
            suspended: true,
            ..Self::default()
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn retained_tail_capacity(&self) -> usize {
        self.tail.capacity()
    }

    fn restart(&mut self, body: &str, open: bool) -> Step {
        *self = Self::default();
        match self.advance(body, open) {
            Step::Append(text) | Step::Restart(text) | Step::Replace { text, .. } => {
                Step::Restart(text)
            }
        }
    }
}

/// The length of the longest prefix `a` and `b` share, at a character
/// boundary of both.
fn common_prefix(a: &str, b: &str) -> usize {
    let mut shared = a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b).count();
    while !a.is_char_boundary(shared) {
        shared -= 1;
    }
    shared
}

/// The whole of `body`, an answer that has ended, as the parser is to be
/// given it.
pub fn rewrite(body: &str) -> String {
    match Source::default().advance(body, false) {
        Step::Append(text) | Step::Restart(text) | Step::Replace { text, .. } => text,
    }
}

/// What is known of the answer beyond the line being read.
#[derive(Clone, Copy)]
struct Beyond<'a> {
    /// Whether the line has ended. An unfinished line is one more bytes may
    /// still be appended to.
    complete: bool,
    /// Whether the answer may still grow.
    open: bool,
    /// The lines after this one, as far as they have arrived.
    following: &'a str,
}

/// How far a line's reading can be relied on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Read {
    /// As it will stay, whatever follows.
    Final,
    /// With a code span taken to close in text that has not arrived.
    Open,
    /// Up to a `<` that may yet start a link or a line break.
    Held,
}

/// An open fenced block, which runs until a fence that closes it.
#[derive(Debug, Clone, Copy)]
struct Fence {
    marker: u8,
    length: usize,
    /// The column the fence was opened at. A closing fence may sit up to
    /// three columns further in, and one inside a list item sits at the
    /// item's own indentation.
    indent: usize,
    /// How many block quotes the fence was opened inside. A line quoted less
    /// deeply has left the quote, and the fence with it.
    quote: usize,
    /// The column the text of the list item around the fence starts at, or
    /// zero outside one. A line that starts short of it has left the item,
    /// and the fence with it.
    item: usize,
}

/// The block structure a line is read against: only as much of Markdown's as
/// decides whether to normalize a line as prose.
#[derive(Debug, Clone)]
struct Blocks {
    fence: Option<Fence>,
    /// An indented block being fenced, with the blank lines seen since its
    /// last line. They are kept back until the next line says whether they
    /// are inside the block or after it.
    indented: Option<usize>,
    /// The columns the text of each list item that may still be open starts
    /// at, outermost first. An indented line under a list item continues the
    /// item rather than starting a code block, so this errs towards keeping
    /// an item: a block that goes unfenced is no worse off than before, and a
    /// list item fenced as code would be.
    items: Vec<usize>,
    /// Whether the previous line was blank. An indented line can only start a
    /// code block there, since anywhere else it continues a paragraph.
    blank: bool,
    /// If the preceding line ended a block, the column of its container
    /// relative to its quote markers.
    ended_block: Option<usize>,
    /// The preceding line's quote depth, to recognize a newly opened quote.
    quote: usize,
    /// The length of the backtick run that opened a code span the paragraph's
    /// last line left open, or zero.
    span: usize,
    /// Display math the paragraph's last line opened and left open.
    display: Option<Display>,
    /// Whether the paragraph so far has a dollar sign that math written in
    /// TeX's delimiters, handed over in dollar signs, could pair with.
    dollars: bool,
}

/// Display math that runs on over the lines after the one that opened it.
#[derive(Debug, Clone, Copy)]
struct Display {
    closer: Closer,
    /// How many block quotes it was opened inside. Its lines are all in them.
    quote: usize,
    /// Whether its end has arrived, so that it is math, handed over on one
    /// line. Until then its lines are handed over as text.
    closed: bool,
}

/// What closes math.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Closer {
    /// `\)`, of math opened by `\(`.
    Parenthesis,
    /// `\]`, of math opened by `\[`.
    Bracket,
    /// `$$`.
    Dollars,
}

impl Default for Blocks {
    fn default() -> Self {
        Self {
            fence: None,
            indented: None,
            items: Vec::new(),
            blank: true,
            ended_block: None,
            quote: 0,
            span: 0,
            display: None,
            dollars: false,
        }
    }
}

impl Blocks {
    /// Writes `line` as the parser is to see it.
    fn line(&mut self, line: &str, beyond: Beyond<'_>, out: &mut String) -> Read {
        let complete = beyond.complete;
        let (text, ending) = match line.strip_suffix('\n') {
            Some(text) => match text.strip_suffix('\r') {
                Some(text) => (text, "\r\n"),
                None => (text, "\n"),
            },
            None => (line, ""),
        };
        if let Some(fence) = self.fence {
            // Only the markers of the quotes the fence is in are the quotes':
            // one more is the code's own.
            let (quote, quoted) = quote_prefix(text, fence.quote);
            let inner = &text[quoted..];
            let indent = indentation(inner);
            if quote == fence.quote && (inner.trim().is_empty() || indent >= fence.item) {
                if complete && fence.closed_by(inner) {
                    self.fence = None;
                    self.blank = false;
                    self.ended_block = Some(fence.item);
                }
                out.push_str(line);
                return Read::Final;
            }
            // The line has left the quote or the list item, and is read as
            // any other.
            self.fence = None;
            self.ended_block = Some(0);
            if fence.quote == 0 {
                self.items.retain(|column| *column <= indent);
            }
        }
        if let Some(display) = self.display.take()
            && let Some(read) = self.display_line(text, ending, display, beyond, out)
        {
            return read;
        }
        // Outside a fence the white space ending a line means nothing until
        // something follows it, and what follows decides what the line is.
        // A quote's own marker may end with the space set aside here.
        let text = if complete { text } else { text.trim_end() };
        let (quote, quoted) = quote_prefix(text, usize::MAX);
        let previous_quote = std::mem::replace(&mut self.quote, quote);
        if text.trim().is_empty() {
            if !complete {
                return Read::Final;
            }
            match &mut self.indented {
                Some(blanks) => *blanks += 1,
                None => out.push_str(line),
            }
            self.blank = true;
            self.span = 0;
            self.dollars = false;
            return Read::Final;
        }
        let indent = indentation(text);
        if let Some(blanks) = self.indented {
            if indent >= 4 {
                out.extend(std::iter::repeat_n('\n', blanks));
                out.push_str(outdented(text));
                out.push_str(ending);
                self.indented = Some(0);
                self.blank = false;
                return Read::Final;
            }
            out.push_str(FENCE);
            out.push('\n');
            out.extend(std::iter::repeat_n('\n', blanks));
            self.indented = None;
            self.ended_block = Some(0);
        } else if indent >= 4 && self.blank && self.items.is_empty() {
            out.push_str(FENCE);
            out.push('\n');
            out.push_str(outdented(text));
            out.push_str(ending);
            self.indented = Some(0);
            self.blank = false;
            return Read::Final;
        }
        let (item, content) = list_prefix(&text[quoted..]);
        let content = quoted + content;
        let content_indent = indentation(&text[content..]);
        let column = content - quoted + content_indent;
        let trimmed = text[content..].trim_start();
        let opener = fence_opener(trimmed);
        // The list items of a quote are not followed: their columns are
        // counted from the quote's marker, and the quote ends with them.
        if quote == 0 {
            if item {
                self.items.retain(|column| *column <= indent);
                self.items.push(content);
            } else if self.blank || opener.is_some() || text.starts_with('#') || rule(text) {
                // Only a line that cannot continue an item ends it: one after
                // a blank line, a fence, a heading or a rule, starting short
                // of the item's text.
                self.items.retain(|column| *column <= indent);
            }
        }
        if let Some((marker, length)) = opener
            && (quote > 0 || indent < 4 || !self.items.is_empty())
        {
            self.fence = Some(Fence {
                marker,
                length,
                indent: column,
                quote,
                item: match quote {
                    0 => self.items.last().copied().unwrap_or(0),
                    _ if item => content - quoted,
                    _ => 0,
                },
            });
            self.blank = false;
            self.ended_block = None;
            self.span = 0;
            out.push_str(text);
            out.push_str(ending);
            return Read::Final;
        }
        if !continues(text) {
            self.span = 0;
            self.dollars = false;
        }
        let trailing_indent = if quoted > 0 && text.as_bytes().get(content) == Some(&b'\t') {
            // A quote marker can consume the first column of a tab, with
            // the rest counting toward the indentation inside the quote.
            let prefix = &text[..content];
            let column = prefix.rsplit('\t').next().unwrap_or_default().len();
            indentation_after(&text[content..], column)
                .saturating_sub(usize::from(prefix.ends_with('>')))
        } else {
            content_indent
        };
        let tracked = if quote == 0 && !item {
            self.items.last().copied().unwrap_or(0)
        } else {
            0
        };
        let previous = self
            .ended_block
            .filter(|&column| !item && quote == previous_quote && column <= trailing_indent)
            .unwrap_or(0);
        let item_indent = tracked.max(previous);
        let can_open_block = trailing_indent.saturating_sub(item_indent) < 4;
        let prose = Prose {
            complete,
            open: beyond.open,
            block_start: if can_open_block
                && (self.blank || self.ended_block.is_some() || item || quote > previous_quote)
            {
                leading_angle(trimmed, item).map(|content| text.len() - content.len())
            } else {
                None
            },
            // A heading is one line, and a table's cells are read apart, so
            // a code span left open in either does not run on.
            following: (!trimmed.starts_with('#') && !text.contains('|'))
                .then_some(beyond.following),
            quote,
            content_start: Some(text.len() - trimmed.len()),
        };
        self.blank = false;
        self.ended_block = (trimmed.is_empty() || (can_open_block && single_line_block(trimmed)))
            .then_some(if item { column } else { item_indent });
        let read = if let Some(rest) = text.strip_prefix("---")
            && rest.trim().is_empty()
        {
            // Four dashes are the same separator, or the same underline of a
            // heading, and are not the three that open front matter. The
            // fourth waits for the line to end, so nothing already handed
            // over changes.
            out.push_str(if complete { "----" } else { "---" });
            out.push_str(rest);
            Read::Final
        } else if let Some(rest) = text.strip_prefix("+++")
            && self.span == 0
        {
            // Front matter in the other spelling. Pluses mean nothing else at
            // the start of a line, so an escaped one reads the same.
            out.push_str("++\\+");
            inline(
                rest,
                &mut self.span,
                &mut self.dollars,
                &mut self.display,
                Prose {
                    content_start: None,
                    ..prose
                },
                out,
            )
        } else {
            inline(
                text,
                &mut self.span,
                &mut self.dollars,
                &mut self.display,
                prose,
                out,
            )
        };
        self.end_line(ending, out);
        read
    }

    /// Ends a line of prose: with its line end, or within display math it
    /// opened, with what stands for it.
    fn end_line(&self, ending: &str, out: &mut String) {
        match self.display {
            Some(Display { closed: true, .. }) => out.push(joined(ending)),
            _ => out.push_str(ending),
        }
    }

    /// Writes a line after one that opened display math, or returns `None`
    /// when the line has left it and is read as any other.
    fn display_line(
        &mut self,
        text: &str,
        ending: &str,
        display: Display,
        beyond: Beyond<'_>,
        out: &mut String,
    ) -> Option<Read> {
        let (quote, quoted) = quote_prefix(text, usize::MAX);
        let inner = text[quoted..].trim_start();
        if quote != display.quote || inner.trim_end().is_empty() {
            return None;
        }
        self.blank = false;
        self.ended_block = None;
        self.span = 0;
        self.quote = quote;
        let prose = Prose {
            complete: beyond.complete,
            open: beyond.open,
            block_start: None,
            following: Some(beyond.following),
            quote,
            content_start: None,
        };
        if !display.closed {
            // Shown as text until it closes, with nothing in it read as the
            // start of a block, which would only last until then.
            out.push_str(&text[..text.len() - inner.len()]);
            let inner = if beyond.complete {
                inner
            } else {
                inner.trim_end()
            };
            if let Some(at) = block_marker(inner) {
                out.push_str(&inner[..at]);
                out.push('\\');
                inline(&inner[at..], &mut 0, &mut true, &mut None, prose, out);
            } else {
                inline(inner, &mut 0, &mut true, &mut None, prose, out);
            }
            self.display = Some(display);
            out.push_str(ending);
            return Some(Read::Open);
        }
        // Its end was found ahead, so this line is in it, as far as the
        // closing delimiter if it holds it. Only the markers of the quotes
        // and the list item it is in are the Markdown's: its indentation
        // past them is the TeX's, which Copy gives back.
        let container = match quote {
            0 => self.items.last().copied().unwrap_or(0),
            _ => 0,
        };
        let inner = past_columns(&text[quoted..], container);
        let Some(end) = Tex::default().read(inner, display.closer, true) else {
            out.push_str(inner);
            self.display = Some(display);
            self.end_line(ending, out);
            return Some(if beyond.complete {
                Read::Final
            } else {
                Read::Open
            });
        };
        let end = end + 2;
        out.push_str(&inner[..end]);
        if display.closer == Closer::Bracket {
            out.push_str("$$");
        }
        let read = inline(
            &inner[end..],
            &mut self.span,
            &mut self.dollars,
            &mut self.display,
            prose,
            out,
        );
        self.end_line(ending, out);
        Some(read)
    }
}

/// `line` less up to `columns` columns of its indentation.
fn past_columns(line: &str, columns: usize) -> &str {
    let mut column = 0;
    for (index, byte) in line.bytes().enumerate() {
        let next = match byte {
            b' ' => column + 1,
            b'\t' => column + 4 - column % 4,
            _ => return &line[index..],
        };
        if next > columns {
            return &line[index..];
        }
        column = next;
    }
    ""
}

/// What stands for `ending`, a line end inside display math.
fn joined(ending: &str) -> char {
    if ending == "\r\n" { CRLF } else { LINE }
}

/// Where the marker is that would make `line`, inside display math shown as
/// text, start a block: a list item, a heading, a quote, a rule or a table.
fn block_marker(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    match bytes.first()? {
        b'-' | b'+' | b'*' | b'#' | b'>' | b'=' | b'|' | b'_' | b'~' => Some(0),
        b'0'..=b'9' => {
            let digits = run_while(bytes, u8::is_ascii_digit);
            matches!(bytes.get(digits), Some(b'.' | b')')).then_some(digits)
        }
        _ => None,
    }
}

fn run_while(bytes: &[u8], test: impl Fn(&u8) -> bool) -> usize {
    bytes.iter().take_while(|byte| test(byte)).count()
}

impl Fence {
    /// Whether `line`, less the quote markers before it, closes this fence.
    fn closed_by(self, line: &str) -> bool {
        let content = line.trim_start();
        let run = run_length(content.as_bytes(), self.marker);
        run >= self.length
            && content[run..].trim().is_empty()
            && indentation(line) <= self.indent + 3
    }
}

/// The depth of block quote `line` sits in, counted no further than `limit`,
/// and where its text starts.
fn quote_prefix(line: &str, limit: usize) -> (usize, usize) {
    let bytes = line.as_bytes();
    let (mut depth, mut start) = (0, 0);
    while depth < limit {
        let mut at = start;
        while at < bytes.len() && at - start < 3 && bytes[at] == b' ' {
            at += 1;
        }
        if bytes.get(at) != Some(&b'>') {
            break;
        }
        depth += 1;
        start = at + 1;
        if bytes.get(start) == Some(&b' ') {
            start += 1;
        }
    }
    (depth, start)
}

/// The start of the paragraph may follow alternating quote and list markers
/// or a task marker. An angle bracket there can open an HTML block.
fn leading_angle(mut content: &str, mut item: bool) -> Option<&str> {
    loop {
        let after = match content.as_bytes() {
            [b'<', ..] => return Some(content),
            [b'>', ..] => &content[quote_prefix(content, usize::MAX).1..],
            [b'[', b' ' | b'\t' | b'x' | b'X', b']', b' ' | b'\t', ..] if item => &content[3..],
            _ => return None,
        };
        let (nested, prefix) = list_prefix(after);
        let after = &after[prefix..];
        if indentation(after) >= 4 {
            return None;
        }
        content = after.trim_start();
        item = nested;
    }
}

/// Headings, underlines and thematic breaks leave the next line free to
/// start a block. In an ordinary paragraph a leading `<br>` remains inline,
/// where it can also occur inside a link destination or title.
fn single_line_block(content: &str) -> bool {
    let marker = content.as_bytes()[0];
    match marker {
        b'#' => {
            let run = run_length(content.as_bytes(), marker);
            run <= 6 && matches!(content.as_bytes().get(run), None | Some(b' ' | b'\t'))
        }
        b'=' => content
            .trim_end_matches([' ', '\t'])
            .bytes()
            .all(|byte| byte == marker),
        b'-' | b'*' | b'_' => {
            let content = content.trim_end_matches([' ', '\t']);
            let mut marks = content.bytes().filter(|byte| !matches!(byte, b' ' | b'\t'));
            let enough = marks.clone().take(3).count() == 3
                || (marker == b'-' && !content.contains([' ', '\t']));
            enough && marks.all(|byte| byte == marker)
        }
        _ => false,
    }
}

/// Whether `line` can be the next line of the paragraph before it, which is
/// what lets a code span run on into it. A line that could start a block of
/// its own is taken to: text read as past a span's end is at worst shown
/// with its backslash, where text read as inside one loses its tags.
fn continues(line: &str) -> bool {
    let content = line.trim_start();
    !(content.is_empty()
        || content.starts_with(['#', '>', '|', '='])
        || list_prefix(line).0
        || fence_opener(content).is_some()
        || rule(line))
}

/// Whether `line` holds nothing but what a rule, a heading's underline or
/// the line under a table's header is drawn with.
fn rule(line: &str) -> bool {
    let line = line.trim();
    !line.is_empty()
        && line
            .bytes()
            .all(|byte| matches!(byte, b'-' | b'*' | b'_' | b':' | b'|' | b' ' | b'\t'))
}

/// Whether `line` opens a list item, and where the item's own text starts.
fn list_prefix(line: &str) -> (bool, usize) {
    let bytes = line.as_bytes();
    let (mut item, mut start) = (false, 0);
    loop {
        let mut at = start;
        while matches!(bytes.get(at), Some(b' ' | b'\t')) {
            at += 1;
        }
        let digits = bytes[at..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        let marker = match bytes.get(at) {
            Some(b'-' | b'*' | b'+') => at + 1,
            Some(_) if (1..=9).contains(&digits) => match bytes.get(at + digits) {
                Some(b'.' | b')') => at + digits + 1,
                _ => return (item, start),
            },
            _ => return (item, start),
        };
        match bytes.get(marker) {
            Some(b' ' | b'\t') => start = marker + 1,
            None => start = marker,
            Some(_) => return (item, start),
        }
        item = true;
    }
}

/// The marker and length of the fence `content` opens, if it opens one.
fn fence_opener(content: &str) -> Option<(u8, usize)> {
    let marker = *content.as_bytes().first()?;
    let length = run_length(content.as_bytes(), marker);
    let opens = match marker {
        // A backtick fence's info string cannot hold a backtick: such a line
        // is a paragraph that starts with a code span.
        b'`' => !content[length..].contains('`'),
        b'~' => true,
        _ => false,
    };
    (opens && length >= 3).then_some((marker, length))
}

fn run_length(bytes: &[u8], marker: u8) -> usize {
    bytes.iter().take_while(|byte| **byte == marker).count()
}

/// The column `line`'s text starts at, a tab reaching the next multiple of
/// four.
fn indentation(line: &str) -> usize {
    indentation_after(line, 0)
}

fn indentation_after(line: &str, start: usize) -> usize {
    let mut column = start;
    for byte in line.bytes() {
        match byte {
            b' ' => column += 1,
            b'\t' => column += 4 - column % 4,
            _ => break,
        }
    }
    column - start
}

/// `line` less the four columns that made it code.
fn outdented(line: &str) -> &str {
    let mut columns = 0;
    for (index, byte) in line.bytes().enumerate() {
        match byte {
            _ if columns >= 4 => return &line[index..],
            b' ' => columns += 1,
            b'\t' => return &line[index + 1..],
            _ => return &line[index..],
        }
    }
    ""
}

/// What a line of prose is read against.
#[derive(Clone, Copy)]
struct Prose<'a> {
    complete: bool,
    open: bool,
    block_start: Option<usize>,
    /// The lines after this one, where a code span or display math it leaves
    /// open could run on into them.
    following: Option<&'a str>,
    /// How many block quotes the line is in.
    quote: usize,
    /// Where the line's text starts, after its quote and list markers, if
    /// this is the whole line. Display math opened there with `$$` may run on
    /// over the lines after it.
    content_start: Option<usize>,
}

/// Writes a line of prose with every `<` that would start a tag escaped.
///
/// `span` is the length of the backtick run that opened a code span the line
/// before left open, and is left as this line leaves it. A span that is not
/// closed on its own line runs on if a later line of the paragraph closes it,
/// and is otherwise a backtick and nothing more.
fn inline(
    text: &str,
    span: &mut usize,
    dollars: &mut bool,
    display: &mut Option<Display>,
    prose: Prose<'_>,
    out: &mut String,
) -> Read {
    let bytes = text.as_bytes();
    let (mut at, mut copied) = (0, 0);
    if *span > 0 {
        match closing_run(bytes, 0, *span) {
            Some(end) => {
                at = end;
                *span = 0;
            }
            None => {
                out.push_str(text);
                return Read::Final;
            }
        }
    }
    let mut read = Read::Final;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' if matches!(bytes.get(at + 1), Some(b'(' | b'[')) => {
                let closer = if bytes[at + 1] == b'(' {
                    Closer::Parenthesis
                } else {
                    Closer::Bracket
                };
                match math(text, at, closer, prose, *dollars) {
                    Math::Inline(end) => {
                        // `$\(…\)$` or `$$\[…\]$$`: math, which the parser
                        // knows was written in TeX's delimiters.
                        let dollars = if closer == Closer::Bracket { "$$" } else { "$" };
                        out.push_str(&text[copied..at]);
                        out.push_str(dollars);
                        out.push_str(&text[at..end]);
                        out.push_str(dollars);
                        (at, copied) = (end, end);
                    }
                    Math::Lines => {
                        out.push_str(&text[copied..at]);
                        out.push_str("$$");
                        out.push_str(&text[at..]);
                        *display = Some(Display {
                            closer,
                            quote: prose.quote,
                            closed: true,
                        });
                        return read;
                    }
                    Math::Unknown => {
                        // Shown as written until it is known to be math.
                        out.push_str(&text[copied..at]);
                        out.push_str("\\\\");
                        copied = at;
                        at += 2;
                        read = Read::Open;
                        if closer == Closer::Bracket {
                            *display = Some(Display {
                                closer,
                                quote: prose.quote,
                                closed: false,
                            });
                        }
                    }
                    Math::Not => at += 2,
                }
            }
            b'$' if prose.content_start == Some(at)
                && bytes.get(at + 1) == Some(&b'$')
                && bytes.get(at + 2) != Some(&b'$') =>
            {
                match math(text, at, Closer::Dollars, prose, *dollars) {
                    Math::Lines => {
                        out.push_str(&text[copied..]);
                        *display = Some(Display {
                            closer: Closer::Dollars,
                            quote: prose.quote,
                            closed: true,
                        });
                        return read;
                    }
                    Math::Unknown => {
                        read = Read::Open;
                        *display = Some(Display {
                            closer: Closer::Dollars,
                            quote: prose.quote,
                            closed: false,
                        });
                        at += 2;
                    }
                    Math::Inline(_) | Math::Not => at += 2,
                }
            }
            b'\\' if bytes.get(at + 1).is_some_and(u8::is_ascii_punctuation) => at += 2,
            b'$' => {
                *dollars = !*dollars;
                at += 1;
            }
            b'`' => {
                let run = run_length(&bytes[at..], b'`');
                if let Some(end) = closing_run(bytes, at + run, run) {
                    at = end;
                    continue;
                }
                let runs_on = match prose.following {
                    // The span may yet close, and the far likelier reading of
                    // an unfinished line is that it will.
                    _ if !prose.complete => (!prose.open).then_some(false),
                    Some(following) => closes(following, run, prose.open),
                    None => Some(false),
                };
                if runs_on == Some(false) {
                    at += run;
                    continue;
                }
                if runs_on.is_none() {
                    read = Read::Open;
                }
                *span = run;
                at = bytes.len();
            }
            b'<' => {
                let before = text[..at].trim_end();
                if before.ends_with("](") || before.ends_with("]:") {
                    // A link destination in angle brackets.
                    at += 1;
                    continue;
                }
                let (link, line_break) = (autolink(&bytes[at..]), line_break(&bytes[at..]));
                if let Scan::Whole(length) = link {
                    at += length;
                } else if let Scan::Whole(length) = line_break {
                    out.push_str(&text[copied..at]);
                    // A standalone <br> at a block start would make the parser
                    // treat the following lines as HTML. An entity decodes to
                    // the same newline in the rendered text.
                    out.push_str(if prose.block_start == Some(at) {
                        "&#10;"
                    } else {
                        "<br>"
                    });
                    at += length;
                    copied = at;
                } else if !prose.complete
                    && prose.open
                    && (link == Scan::Unfinished || line_break == Scan::Unfinished)
                {
                    // Escaped now, it could not become the link or the break
                    // its next bytes may make it, so it waits for them.
                    out.push_str(&text[copied..at]);
                    return Read::Held;
                } else {
                    out.push_str(&text[copied..at]);
                    out.push('\\');
                    copied = at;
                    at += 1;
                }
            }
            _ => at += 1,
        }
    }
    out.push_str(&text[copied..]);
    read
}

/// What a math delimiter in a line of prose opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Math {
    /// Math that closes in its line, ending at this byte.
    Inline(usize),
    /// Display math that closes in a later line of the paragraph.
    Lines,
    /// Possibly math, which has not closed in what has arrived.
    Unknown,
    /// Not math.
    Not,
}

/// What the delimiter at `at` in `text`, closed by `closer`, opens.
///
/// `\(` and `\[` are also how Markdown writes a literal parenthesis or
/// bracket, as in prose about a regular expression, a citation \[1\] or a
/// task box. So TeX's delimiters are math only where they are not joined to
/// a word on the outside, hold balanced TeX that typesets, and, for `\[`
/// in one line, have what makes it math rather than a word in brackets. `\(`
/// holding nothing but words, as in "\( and \)", is not math either.
fn math(text: &str, at: usize, closer: Closer, prose: Prose<'_>, dollars: bool) -> Math {
    if closer != Closer::Dollars && (dollars || !free(&text[..at])) {
        return Math::Not;
    }
    let start = at + 2;
    let mut tex = Tex::default();
    let Some(end) = tex.read(&text[start..], closer, prose.complete || !prose.open) else {
        // Inline math is one line, and display math over several starts with
        // its delimiter on a line to itself.
        if !tex.valid
            || closer == Closer::Parenthesis
            || (closer == Closer::Bracket && !text[start..].trim().is_empty())
        {
            return if tex.valid && !prose.complete && prose.open {
                Math::Unknown
            } else {
                Math::Not
            };
        }
        return match prose.following {
            Some(following) if prose.complete => {
                match display_closes(following, &mut tex, closer, prose) {
                    Some(true) => Math::Lines,
                    Some(false) => Math::Not,
                    None => Math::Unknown,
                }
            }
            _ if !prose.complete && prose.open => Math::Unknown,
            _ => Math::Not,
        };
    };
    if closer == Closer::Dollars {
        // Math in one line, which the parser reads as it is.
        return Math::Not;
    }
    let source = &text[start..start + end];
    let end = start + end + 2;
    let after = text[end..].chars().next();
    let math = tex.balanced()
        && after.is_none_or(|after| !after.is_alphanumeric() && !matches!(after, '(' | '['))
        && source.contains(char::is_alphanumeric)
        // A table's cells are split at `|` before math is read.
        && (prose.following.is_some() || !source.contains('|'))
        && match closer {
            Closer::Parenthesis => !words(source) && !pattern(source),
            // Alone on its line, it is display math whatever it holds.
            _ => {
                source.contains(['\\', '^', '_', '=', '+', '<', '>'])
                    || (prose.content_start == Some(at) && text[end..].trim().is_empty())
            }
        }
        && super::math::typeset(source, closer == Closer::Bracket).is_some();
    if math { Math::Inline(end) } else { Math::Not }
}

/// Whether a delimiter after `before` stands apart from what precedes it:
/// at the start of the line, or after white space or opening punctuation,
/// and not in a web address or a link's destination, which escape their
/// parentheses as `Avatar_\(2009_film\)`.
fn free(before: &str) -> bool {
    let Some(last) = before.chars().next_back() else {
        return true;
    };
    let word = before
        .rsplit(char::is_whitespace)
        .next()
        .unwrap_or_default();
    (last.is_whitespace() || matches!(last, '(' | '[' | '{' | '"' | '\'' | '*' | '“' | '‘'))
        && !word.contains("](")
        && !word.contains("]:")
        && !word.contains("://")
}

/// Whether `source` reads as a regular expression rather than TeX.
fn pattern(source: &str) -> bool {
    ["[^", ".*", ".+", "]+", "]*", "]?", ")+", ")*"]
        .iter()
        .any(|pattern| source.contains(pattern))
}

/// Whether `source` is nothing but words, at least one of them longer than
/// TeX's usual one or two letter names, so prose rather than math.
fn words(source: &str) -> bool {
    source
        .chars()
        .all(|character| character.is_ascii_alphabetic() || character == ' ')
        && source.split(' ').any(|word| word.len() > 2)
}

/// Whether display math whose first line is read into `tex` closes in the
/// lines `following` it, in the same paragraph and block quotes: `None`
/// while the lines that would say have not all arrived.
fn display_closes(
    following: &str,
    tex: &mut Tex,
    closer: Closer,
    prose: Prose<'_>,
) -> Option<bool> {
    // Read no further than the longest formula typeset.
    const LIMIT: usize = 4096;
    let mut read = 0;
    for line in following.split_inclusive('\n') {
        let complete = line.ends_with('\n');
        let text = match line.strip_suffix('\n') {
            Some(text) => text.strip_suffix('\r').unwrap_or(text),
            None => line,
        };
        let (quote, quoted) = quote_prefix(text, usize::MAX);
        let inner = text[quoted..].trim_start();
        if quote != prose.quote || inner.trim_end().is_empty() || fence_opener(inner).is_some() {
            // A paragraph ends at a blank line, and math with it.
            return (complete || !prose.open).then_some(false);
        }
        read += line.len();
        if read > LIMIT {
            return Some(false);
        }
        if let Some(end) = tex.read(inner, closer, complete || !prose.open) {
            let after = inner[end + 2..].chars().next();
            return match after {
                // What follows `\]` decides, and has not arrived.
                None if closer == Closer::Bracket && !complete && prose.open => None,
                _ if !tex.balanced() => Some(false),
                Some(after)
                    if closer == Closer::Bracket
                        && (after.is_alphanumeric() || matches!(after, '(' | '[')) =>
                {
                    Some(false)
                }
                _ => Some(true),
            };
        }
        if !tex.valid {
            return Some(false);
        }
        if !complete {
            return if prose.open { None } else { Some(false) };
        }
    }
    (!prose.open).then_some(false)
}

/// TeX read up to the delimiter that closes it, as the parser will read the
/// math it is handed: braces balanced, and no `$` or backtick inside.
#[derive(Debug, Clone, Copy)]
struct Tex {
    depth: usize,
    valid: bool,
}

impl Default for Tex {
    fn default() -> Self {
        Self {
            depth: 0,
            valid: true,
        }
    }
}

impl Tex {
    /// Reads `text` up to `closer`, returning where it starts if `text` holds
    /// it. `complete` is whether `text` is all there will be of its line.
    fn read(&mut self, text: &str, closer: Closer, complete: bool) -> Option<usize> {
        let bytes = text.as_bytes();
        let mut at = 0;
        while at < bytes.len() && self.valid {
            match bytes[at] {
                b'\\' if bytes.get(at + 1).is_some_and(u8::is_ascii_punctuation) => {
                    match (closer, bytes[at + 1]) {
                        (Closer::Parenthesis, b')') | (Closer::Bracket, b']') => return Some(at),
                        _ => at += 2,
                    }
                    continue;
                }
                b'$' if closer == Closer::Dollars && bytes.get(at + 1) == Some(&b'$') => {
                    return Some(at);
                }
                // The second dollar sign of a line still arriving.
                b'$' if closer == Closer::Dollars && at + 1 == bytes.len() && !complete => {}
                b'$' | b'`' => self.valid = false,
                b'{' => self.depth += 1,
                b'}' => match self.depth.checked_sub(1) {
                    Some(depth) => self.depth = depth,
                    None => self.valid = false,
                },
                _ => {}
            }
            at += 1;
        }
        None
    }

    fn balanced(&self) -> bool {
        self.valid && self.depth == 0
    }
}

/// Where the code span opened by a run of `run` backticks ends: just past the
/// next run of exactly that length.
fn closing_run(bytes: &[u8], mut at: usize, run: usize) -> Option<usize> {
    while at < bytes.len() {
        if bytes[at] == b'`' {
            let length = run_length(&bytes[at..], b'`');
            at += length;
            if length == run {
                return Some(at);
            }
        } else {
            at += 1;
        }
    }
    None
}

/// Whether the code span a run of `run` backticks left open at the end of
/// its line is closed in `following`, the lines after it: `None` while the
/// lines that would say have not all arrived.
fn closes(following: &str, run: usize, open: bool) -> Option<bool> {
    for line in following.split_inclusive('\n') {
        let text = match line.strip_suffix('\n') {
            Some(text) => text.strip_suffix('\r').unwrap_or(text),
            // An unfinished line may yet become one that ends the paragraph.
            None if open => return None,
            None => line,
        };
        if !continues(text) {
            return Some(false);
        }
        if closing_run(text.as_bytes(), 0, run).is_some() {
            return Some(true);
        }
    }
    (!open).then_some(false)
}

/// What a `<` turned out to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scan {
    /// The thing looked for, of this length.
    Whole(usize),
    /// What may still become it: the bytes ran out before any ruled it out.
    Unfinished,
    Nothing,
}

/// The autolink `bytes` starts with: `<scheme:…>` or `<name@host>`, as the
/// parser reads them, with no white space inside. Read no further than the
/// first byte that settles it, since a line is read once for each `<` in it.
fn autolink(bytes: &[u8]) -> Scan {
    match uri(bytes) {
        Scan::Nothing => email(bytes),
        found => found,
    }
}

fn uri(bytes: &[u8]) -> Scan {
    let scheme = bytes[1..]
        .iter()
        .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-'))
        .count();
    if bytes.get(1).is_some_and(|byte| !byte.is_ascii_alphabetic()) || scheme > 32 {
        return Scan::Nothing;
    }
    let mut at = 1 + scheme;
    match bytes.get(at) {
        None => return Scan::Unfinished,
        Some(b':') if scheme >= 2 => at += 1,
        Some(_) => return Scan::Nothing,
    }
    // The parser would take `<std::string>` for a link to the scheme `std`.
    // No address starts with a colon, and a path written between a
    // generic's brackets always does.
    if bytes.get(at) == Some(&b':') {
        return Scan::Nothing;
    }
    loop {
        match bytes.get(at) {
            None => return Scan::Unfinished,
            Some(b'>') => return Scan::Whole(at + 1),
            Some(0..=b' ' | b'<') => return Scan::Nothing,
            Some(_) => at += 1,
        }
    }
}

fn email(bytes: &[u8]) -> Scan {
    let mut at = 1;
    loop {
        match bytes.get(at) {
            None => return Scan::Unfinished,
            Some(b'@') if at > 1 => break,
            Some(byte)
                if byte.is_ascii_alphanumeric() || b".!#$%&'*+/=?^_`{|}~-".contains(byte) =>
            {
                at += 1
            }
            Some(_) => return Scan::Nothing,
        }
    }
    // A host is labels joined by dots, none empty, over 63 bytes long, or
    // with a hyphen at either end.
    loop {
        at += 1;
        let label = bytes[at..]
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'-')
            .count();
        let Some(next) = bytes.get(at + label) else {
            return Scan::Unfinished;
        };
        let hyphens = [bytes[at], bytes[at + label - usize::from(label > 0)]];
        if label == 0 || label > 63 || hyphens.contains(&b'-') {
            return Scan::Nothing;
        }
        at += label;
        match next {
            b'.' => {}
            b'>' => return Scan::Whole(at + 1),
            _ => return Scan::Nothing,
        }
    }
}

/// The line break `bytes` starts with: `<br>`, `<br/>` or `<br />`, in
/// either case.
fn line_break(bytes: &[u8]) -> Scan {
    let mut at = 1;
    for letter in [b'b', b'r'] {
        match bytes.get(at) {
            None => return Scan::Unfinished,
            Some(byte) if byte.eq_ignore_ascii_case(&letter) => at += 1,
            Some(_) => return Scan::Nothing,
        }
    }
    while bytes.get(at) == Some(&b' ') {
        at += 1;
    }
    if bytes.get(at) == Some(&b'/') {
        at += 1;
    }
    match bytes.get(at) {
        None => Scan::Unfinished,
        Some(b'>') => Scan::Whole(at + 1),
        Some(_) => Scan::Nothing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspended_rewriter_releases_large_tail_and_restarts_exact_whole_body() {
        let body = "x".repeat(512 * 1024);
        let mut source = Source::default();
        assert_eq!(source.advance(&body, true), Step::Append(body.clone()));
        assert!(source.tail.capacity() >= body.len());
        source.suspend();
        source.suspend();
        assert_eq!(source.tail.capacity(), 0);
        let next = format!("{body}\ncontinued");
        assert_eq!(source.advance(&next, false), Step::Restart(rewrite(&next)));
    }

    #[test]
    fn suspended_rewriter_preserves_provisional_finalization_at_every_cut() {
        for body in [
            "Use Vec<Option<α>> and <https://example.com>",
            "before\n\n    indented\n    more\n\nafter",
            "```rust\nlet text = \"α\";\n```\nend",
            "`one\ntwo` <br /> end",
            "<BR />\nfollowing text",
        ] {
            for end in (0..=body.len()).filter(|end| body.is_char_boundary(*end)) {
                let mut source = Source::default();
                source.advance(&body[..end], true);
                let provisional = source.provisional();
                source.suspend();
                assert_eq!(source.provisional(), provisional);
                assert_eq!(source.tail.capacity(), 0);
                assert_eq!(source.advance(body, false), Step::Restart(rewrite(body)));
            }
        }
    }

    /// What the reader loses today, and what the parser is given instead.
    #[test]
    fn verified_plain_appends_do_not_rewrite_the_unfinished_line_again() {
        let mut source = Source::default();
        let mut body = "Answer".to_owned();
        let mut given = unfinished(&body);
        source.advance(&body, true);
        let rewritten = source.rewritten_bytes;
        for _ in 0..10000 {
            body.push_str(" ordinary α text");
            take(source.advance_append(&body, true), &mut given);
        }
        assert_eq!(source.rewritten_bytes, rewritten);
        assert_eq!(given, body);
        for suffix in [
            " <",
            "Type",
            ">",
            " `code",
            " span`",
            "\n",
            "    indented",
            "\n\n",
            "---\nnext",
        ] {
            body.push_str(suffix);
            take(source.advance_append(&body, true), &mut given);
            let expected = unfinished(&body);
            assert_eq!(
                given, expected,
                "syntax/newlines return to the normal rewrite: {suffix:?}"
            );
        }
    }

    #[test]
    fn text_the_parser_would_drop_is_rewritten_so_it_is_kept() {
        for (source, expected) in [
            // A separator with text straight after it is not front matter.
            (
                "Intro\n\n---\nNext part\n\n---\nLast\n",
                "Intro\n\n----\nNext part\n\n----\nLast\n",
            ),
            ("---\ntitle: x\n---\nbody\n", "----\ntitle: x\n----\nbody\n"),
            ("---  \ntext\n", "----  \ntext\n"),
            ("+++\ntext\n+++\n", "++\\+\ntext\n++\\+\n"),
            // An underline and a longer rule were never front matter.
            ("Title\n---\n", "Title\n----\n"),
            ("-----\ntext\n", "-----\ntext\n"),
            ("   ---\ntext\n", "   ---\ntext\n"),
            ("--- not a rule\n", "--- not a rule\n"),
            // Generics and tags outside backticks.
            (
                "Use Option<String> or Vec<Option<String>>.\n",
                "Use Option\\<String> or Vec\\<Option\\<String>>.\n",
            ),
            ("HashMap<K, V> maps\n", "HashMap\\<K, V> maps\n"),
            (
                "<details>\n<summary>More</summary>\n\nbody\n</details>\n",
                "\\<details>\n\\<summary>More\\</summary>\n\nbody\n\\</details>\n",
            ),
            ("Press <kbd>Ctrl</kbd>\n", "Press \\<kbd>Ctrl\\</kbd>\n"),
            ("<!-- note -->\n", "\\<!-- note -->\n"),
            ("a < b and a <= b\n", "a \\< b and a \\<= b\n"),
            ("already \\<escaped>\n", "already \\<escaped>\n"),
            // The break survives, in the spelling the parser knows.
            (
                "one<br>two<br/>three<BR />four\n",
                "one<br>two<br>three<br>four\n",
            ),
            ("  <BR />\nfollowing text\n", "  &#10;\nfollowing text\n"),
            ("> <br>\n> following text\n", "> &#10;\n> following text\n"),
            ("- <br>\n  following text\n", "- &#10;\n  following text\n"),
            // Autolinks and bracketed destinations are links, not tags.
            (
                "See <https://example.com/a?b=c> and <me@example.com>.\n",
                "See <https://example.com/a?b=c> and <me@example.com>.\n",
            ),
            ("[docs](<my file.md>)\n", "[docs](<my file.md>)\n"),
            ("[docs](\n<br>\n)\n", "[docs](\n<br>\n)\n"),
            (
                "[docs](/a<br>b \"title\n<br>\nsuffix\")\n",
                "[docs](/a<br>b \"title\n<br>\nsuffix\")\n",
            ),
            (
                "[ref]: <https://example.com>\n",
                "[ref]: <https://example.com>\n",
            ),
            ("[ref]:\n  <br>\n", "[ref]:\n  <br>\n"),
            ("<not a link>\n", "\\<not a link>\n"),
            (
                "<mailto:me@example.com> <file:///tmp/a> <a.b+c@d-e.example>\n",
                "<mailto:me@example.com> <file:///tmp/a> <a.b+c@d-e.example>\n",
            ),
            // A path between a generic's brackets is not an address, though
            // the parser would take its first segment for a scheme.
            (
                "Vec<std::string> or Option<std::path::PathBuf>\n",
                "Vec\\<std::string> or Option\\<std::path::PathBuf>\n",
            ),
            (
                "<a:b> <T:Clone> <x@-y.z> <x@y..z>\n",
                "\\<a:b> \\<T:Clone> \\<x@-y.z> \\<x@y..z>\n",
            ),
            // Nothing is interpreted in a code span, so nothing is escaped.
            (
                "`Vec<T>` and ``a ` <b>`` then <c>\n",
                "`Vec<T>` and ``a ` <b>`` then \\<c>\n",
            ),
            ("a lone ` then <c>\n", "a lone ` then \\<c>\n"),
            ("a lone ` then <c>", "a lone ` then \\<c>"),
            // An indented block is fenced, without the blank lines after it.
            (
                "Run:\n\n    cargo test\n\n    cargo fmt\n\nThen <done>.\n",
                "Run:\n\n~~~~~~~~\ncargo test\n\ncargo fmt\n~~~~~~~~\n\nThen \\<done>.\n",
            ),
            ("\tfn a<T>() {}\n", "~~~~~~~~\nfn a<T>() {}\n"),
            ("      deeper\n", "~~~~~~~~\n  deeper\n"),
            // An indented line continues a paragraph or a list item.
            ("text\n    more <b>\n", "text\n    more \\<b>\n"),
            (
                "- item\n\n    still the item\n\nAfter\n\n    code\n",
                "- item\n\n    still the item\n\nAfter\n\n~~~~~~~~\ncode\n",
            ),
        ] {
            assert_eq!(rewrite(source), expected, "{source:?}");
        }
    }

    /// A fence's text reaches the parser byte for byte, whatever it holds.
    #[test]
    fn fenced_code_is_never_rewritten() {
        const CODE: &str = "---\nlet x: Vec<T> = <br>;\n+++\n\n    indented\n";
        for (open, close) in [
            ("```", "```"),
            ("```rust", "```"),
            ("```rust,ignore", "```"),
            ("```ts title=\"x.ts\"", "```"),
            ("~~~", "~~~"),
            ("~~~~ text", "~~~~~"),
            ("   ```", "   ```"),
            ("> ```rust", "> ```"),
        ] {
            let quoted = open.starts_with('>');
            let body = if quoted {
                CODE.lines()
                    .map(|line| format!("> {line}\n"))
                    .collect::<String>()
            } else {
                CODE.to_owned()
            };
            let source = format!("Before <a>\n\n{open}\n{body}{close}\n\nAfter <b>\n");
            let expected = format!("Before \\<a>\n\n{open}\n{body}{close}\n\nAfter \\<b>\n");
            assert_eq!(rewrite(&source), expected, "{open:?}");
        }
        // A longer fence holds a shorter one, and only its own length closes it.
        let nested = "````md\n```rust\nVec<T>\n```\n---\n<b>\n````\n<c>\n";
        assert_eq!(
            rewrite(nested),
            "````md\n```rust\nVec<T>\n```\n---\n<b>\n````\n\\<c>\n"
        );
        // A tilde fence is not closed by backticks, nor the other way round.
        let mixed = "~~~\n```\n<a>\n~~~\n<b>\n";
        assert_eq!(rewrite(mixed), "~~~\n```\n<a>\n~~~\n\\<b>\n");
        // A fence inside a list item, at the item's indentation and deeper.
        let listed = "1. Step\n\n   ```rust\n   Vec<T>\n   ```\n\n   - nested\n\n     ```\n     <x>\n     ```\n\nDone <y>\n";
        assert_eq!(
            rewrite(listed),
            "1. Step\n\n   ```rust\n   Vec<T>\n   ```\n\n   - nested\n\n     ```\n     <x>\n     ```\n\nDone \\<y>\n"
        );
        // A fence opened on the item's own line.
        assert_eq!(rewrite("- ```\n  <x>\n  ```\n"), "- ```\n  <x>\n  ```\n");
        // A quote that ends takes its unclosed fence with it.
        assert_eq!(rewrite("> ```\n> <a>\n\n<b>\n"), "> ```\n> <a>\n\n\\<b>\n");
        // An unclosed fence runs to the end.
        assert_eq!(rewrite("```\n<a>\n---\n"), "```\n<a>\n---\n");
        // Backticks with a backtick in their info string open no fence.
        assert_eq!(rewrite("```a`b <c>\n"), "```a`b \\<c>\n");
    }

    /// A fence is left by a line that leaves the quote or the list item it
    /// is in, and by nothing that only looks like its closing line.
    #[test]
    fn a_fence_ends_where_its_container_does() {
        for (source, expected) in [
            // A quoted fence inside a fence is the code's own text.
            (
                "```\n> ```\nVec<T>\n---\n```\n<a>\n",
                "```\n> ```\nVec<T>\n---\n```\n\\<a>\n",
            ),
            (
                "> ```\n> > ```\n> <a>\n> ```\n> <b>\n",
                "> ```\n> > ```\n> <a>\n> ```\n> \\<b>\n",
            ),
            // A line that starts short of the item's text has left the item.
            (
                "- ```\n  code <a>\nout <x>\n",
                "- ```\n  code <a>\nout \\<x>\n",
            ),
            (
                "1. Step\n\n   ```\n   <a>\n\n  <b>\n",
                "1. Step\n\n   ```\n   <a>\n\n  \\<b>\n",
            ),
            ("> - ```\n>   <a>\n> <b>\n", "> - ```\n>   <a>\n> \\<b>\n"),
            // So a fence at the margin does not close the item's: it opens
            // one of its own.
            (
                "- ```\n  <a>\n```\n<x>\n```\n<y>\n",
                "- ```\n  <a>\n```\n<x>\n```\n\\<y>\n",
            ),
            // Blank lines and deeper lines stay in the item's fence.
            (
                "- a\n  - ```\n\n      <a>\n    <b>\n    ```\n  <c>\n",
                "- a\n  - ```\n\n      <a>\n    <b>\n    ```\n  \\<c>\n",
            ),
        ] {
            assert_eq!(rewrite(source), expected, "{source:?}");
        }
    }

    /// A code span runs on over the lines of its paragraph, and a backtick
    /// that no later line of the paragraph answers is only a backtick.
    #[test]
    fn a_code_span_runs_on_to_the_line_that_closes_it() {
        for (source, expected) in [
            (
                "a `code <x>\nstill` b <y>\n",
                "a `code <x>\nstill` b \\<y>\n",
            ),
            (
                "a ``code <x>\nmore ` <y>\n  still`` b <z>\n",
                "a ``code <x>\nmore ` <y>\n  still`` b \\<z>\n",
            ),
            (
                "- a `code <x>\n  still` <y>\n",
                "- a `code <x>\n  still` \\<y>\n",
            ),
            (
                "a `code <x>\r\nstill` <y>\r\n",
                "a `code <x>\r\nstill` \\<y>\r\n",
            ),
            ("a `code <x>\nstill` <y>", "a `code <x>\nstill` \\<y>"),
            // The paragraph ends first, so the span never opened.
            (
                "a ` lone <x>\nnext <y>\n\nafter` <z>\n",
                "a ` lone \\<x>\nnext \\<y>\n\nafter` \\<z>\n",
            ),
            ("a ` lone <x>\nnext <y>", "a ` lone \\<x>\nnext \\<y>"),
            ("a `b <x>\n- item` <y>\n", "a `b \\<x>\n- item` \\<y>\n"),
            ("a `b <x>\n# head` <y>\n", "a `b \\<x>\n# head` \\<y>\n"),
            ("a `b <x>\n```\n<c>`\n", "a `b \\<x>\n```\n<c>`\n"),
            ("a `b <x>\n---\nc` <y>\n", "a `b \\<x>\n----\nc` \\<y>\n"),
            // A heading is one line, and a table's cells are read apart.
            ("# a `b <x>\nc` <y>\n", "# a `b \\<x>\nc` \\<y>\n"),
            (
                "| a `b <x> | c |\n| d` | <y> |\n",
                "| a `b \\<x> | c |\n| d` | \\<y> |\n",
            ),
        ] {
            assert_eq!(rewrite(source), expected, "{source:?}");
        }
    }

    const CORPUS: &[&str] = &[
        "Intro\n\n---\nNext <part>\n\n---\n\n+++\nLast\n+++\n",
        "Use Vec<Option<String>> and HashMap<K, V>, then `Vec<T>`.\n\nSee <https://example.com/a> or <me@example.com>.\n",
        "| a | b |\n|---|---|\n| one<br>two | x<br/>y |\n| `Vec<T>` | Option<T> |\n",
        "Before\n\n```rust,ignore\nfn a<T>() {}\n---\n```\n\n~~~\n<b>\n~~~\n\nAfter <c>\n",
        "Run:\n\n    cargo test\n\n    cargo fmt  \n\nThen:\n\n\tmake <all>\n",
        "1. One\n\n   ```sh\n   echo <x>\n   ```\n\n       not fenced\n\n2. Two <kbd>k</kbd>\n\nλ → <é>\r\n---\r\ntext\r\n",
        "<details>\n<summary>S</summary>\n\nbody\n</details>\n\ntrailing <br",
        "a `code <x>\nstill` b <y>\n\n  \n   \n    late\n",
        "a ` lone <x>\nnext <y>\n\nb ``two <x>\nmore\n- item`` <z>\n",
        "> quoted <b>\n> \n> - item <c>\n>\n> ```\n> <code>\n> ```\n> \n\nafter <d>\n",
        "- ```\n  <a>\n```\n> ```\n<x>\n```\nVec<std::string> <br /> <https://a.b/c> <me@x.y\n",
        "## Notes\n<BR />\nfollowing\n- <br>\n  nested\n> a\n>\n> <br>\n> following\n",
        "So \\(x^2 + y\\) and \\(\\alpha_i\\) hold, but f\\(x\\), \\(.*\\) and `\\(a\\)` do not.\n",
        "Then\n\\[\n\\begin{cases}\n- x & x < 0 \\\\\n+ x & x \\ge 0\n\\end{cases}\n\\]\nafter <b>\r\n",
        "> Quoted\n> \\[\n> a = \\frac{1}{2}\n> \\]\n\n$$\n1. x\n# y\n$$ done\n\n\\[\nnever\n\nclosed \\]\n",
        "Inline \\[ \\sum_i i \\] mid, \\[1\\] cites, \\[x\\] boxes, and \\[\\frac{a}{b\\]x.\n",
    ];

    /// The whole of `body`, an answer that may still grow, as the parser is
    /// given it meanwhile.
    fn unfinished(body: &str) -> String {
        match Source::default().advance(body, true) {
            Step::Append(text) | Step::Restart(text) | Step::Replace { text, .. } => text,
        }
    }

    /// What the parser holds once it has been given `step`.
    fn take(step: Step, given: &mut String) {
        match step {
            Step::Append(text) => given.push_str(&text),
            Step::Restart(text) => *given = text,
            Step::Replace { from, text } => {
                given.truncate(from);
                given.push_str(&text);
            }
        }
    }

    /// However an answer is cut into deltas, the parser ends up holding the
    /// rewrite of the whole of it: every append extends what it was given,
    /// a restart hands over the whole rewrite again, and what was kept back
    /// while the answer grew is handed over once it has ended.
    #[test]
    fn a_streamed_answer_is_rewritten_as_the_whole_one_is() {
        for body in CORPUS {
            let whole = rewrite(body);
            let boundaries: Vec<usize> = (0..=body.len())
                .filter(|index| body.is_char_boundary(*index))
                .collect();
            // Every delta one character long, then every way of cutting the
            // answer in two and in three.
            let mut cuts: Vec<Vec<usize>> = vec![boundaries.clone()];
            for (index, first) in boundaries.iter().enumerate() {
                cuts.push(vec![*first, body.len()]);
                for second in boundaries[index..].iter().step_by(7) {
                    cuts.push(vec![*first, *second, body.len()]);
                }
            }
            for cut in cuts {
                let mut source = Source::default();
                let mut given = String::new();
                for end in &cut {
                    take(source.advance(&body[..*end], true), &mut given);
                    assert_eq!(given, unfinished(&body[..*end]), "{body:?} cut at {cut:?}");
                    // Only the end of the last line is ever kept back.
                    let ended = rewrite(&body[..*end]);
                    assert!(
                        source.provisional() || given == ended,
                        "{body:?} cut at {cut:?}"
                    );
                }
                take(source.advance(body, false), &mut given);
                assert_eq!(given, whole, "{body:?} cut at {cut:?}");
                assert!(!source.provisional());
            }
        }
    }

    /// The parser reads again only where a backtick turned out not to open
    /// a code span, and from there. A tag that turns out to be a link or a
    /// break was kept back until it had, however the answer was cut.
    #[test]
    fn only_a_stray_backtick_is_read_again() {
        let restarts = |body: &str| {
            let mut source = Source::default();
            (1..=body.len())
                .filter(|end| body.is_char_boundary(*end))
                .filter(|end| !matches!(source.advance(&body[..*end], true), Step::Append(_)))
                .count()
        };
        assert_eq!(
            restarts(
                "Intro\n\n---\nUse Vec<Option<String>> and `Vec<T>` here.  \n\n    code\n\n+++\n```rust\nfn a<T>() {}\n```\n- item\n"
            ),
            0
        );
        assert_eq!(
            restarts(
                &"| a<br>b<BR />c | <https://example.com/a?b=c> <me@example.com> x < y <kbd>k</kbd> |\n"
                    .repeat(64)
            ),
            0
        );
        assert_eq!(restarts("a `code <x>\nstill` b <y>\n\nnext\n"), 0);
        assert_eq!(restarts("a ` lone <x>\n\nnext `b`\n"), 1);
    }

    /// What is kept back is the one unfinished word, and it is handed over
    /// with the byte that says what it is.
    #[test]
    fn an_unfinished_tag_is_kept_back_until_it_is_known() {
        let mut source = Source::default();
        let mut advance = |body: &str, open: bool| match source.advance(body, open) {
            Step::Append(text) => (text, source.provisional()),
            step => panic!("{step:?}"),
        };
        assert_eq!(advance("see <", true), ("see ".into(), true));
        assert_eq!(advance("see <https://exa", true), (String::new(), true));
        assert_eq!(
            advance("see <https://example.com> or one<b", true),
            ("<https://example.com> or one".into(), true)
        );
        assert_eq!(
            advance("see <https://example.com> or one<br /", true),
            (String::new(), true)
        );
        assert_eq!(
            advance("see <https://example.com> or one<br />two Vec<Opt", true),
            ("<br>two Vec".into(), true)
        );
        assert_eq!(
            advance(
                "see <https://example.com> or one<br />two Vec<Option<",
                true
            ),
            ("\\<Option".into(), true)
        );
        // The answer ended there, so the `<` is only that.
        assert_eq!(
            advance(
                "see <https://example.com> or one<br />two Vec<Option<",
                false
            ),
            ("\\<".into(), false)
        );
    }

    /// Reading a `<` looks no further than the word it starts, so a line of
    /// them is not read once for each.
    #[test]
    fn a_tag_is_read_no_further_than_its_word() {
        for (tag, rest) in [
            ("<https://example.com/a b", " c>"),
            ("<me@example.com b", " c>"),
            ("<Option<", "String>>"),
            ("<details ", "open>"),
        ] {
            let whole = format!("{tag}{rest}");
            assert_eq!(
                autolink(tag.as_bytes()),
                Scan::Nothing,
                "{tag:?} is settled by its own last byte"
            );
            assert_eq!(autolink(whole.as_bytes()), Scan::Nothing, "{whole:?}");
            assert_eq!(
                line_break(tag.as_bytes()),
                line_break(whole.as_bytes()),
                "{whole:?}"
            );
        }
        // Whitespace can still precede a line break's closing delimiter.
        assert_eq!(line_break(b"<br "), Scan::Unfinished);
        assert_eq!(line_break(b"<br x>"), Scan::Nothing);
        assert_eq!(line_break(b"<br />"), Scan::Whole(6));
    }

    /// TeX's delimiters are handed over in dollar signs, display math over
    /// several lines on one, and what Markdown writers mean literally is
    /// left as it is.
    #[test]
    fn tex_delimiters_are_handed_over_as_math() {
        for (body, expected) in [
            ("So \\(x^2\\) holds.", "So $\\(x^2\\)$ holds."),
            ("(\\( a_i \\)).", "($\\( a_i \\)$)."),
            (
                "Sum \\[ \\sum_i i \\] here.",
                "Sum $$\\[ \\sum_i i \\]$$ here.",
            ),
            (
                "Then\n\\[\na = b\n\\]\nafter\n",
                "Then\n$$\\[\u{2028}a = b\u{2028}\\]$$\nafter\n",
            ),
            (
                "\\[\r\na = 1\r\n\\]\r\n",
                "$$\\[\u{2029}a = 1\u{2029}\\]$$\r\n",
            ),
            ("> \\[\n> a\n> \\]\n", "> $$\\[\u{2028}a\u{2028}\\]$$\n"),
            (
                "- item\n  \\[\n  - x \\\\\n  + y\n  \\] done\n",
                "- item\n  $$\\[\u{2028}- x \\\\\u{2028}+ y\u{2028}\\]$$ done\n",
            ),
            ("$$\n- x\n# y\n$$\n", "$$\u{2028}- x\u{2028}# y\u{2028}$$\n"),
            // Indentation inside the math is the TeX's, past the list item's.
            (
                "- \\[\n    a &= b\n  \\]\n",
                "- $$\\[\u{2028}  a &= b\u{2028}\\]$$\n",
            ),
            ("\\[ x \\]\n", "$$\\[ x \\]$$\n"),
            ("$5 and $6, then \\(x\\).", "$5 and $6, then $\\(x\\)$."),
        ] {
            assert_eq!(rewrite(body), expected, "{body:?}");
        }
        // Not math: joined to a word, regular expressions, words, citations,
        // task boxes, intervals, escaped backslashes, code, unbalanced or
        // dollar-holding TeX, TeX that does not typeset, and display math
        // a blank line or the answer's end leaves unclosed.
        for body in [
            "Call f\\(x\\) or \\(x\\)y.",
            "Match \\(.*\\) or \\([^)]*\\) or \\(\\d+\\).",
            "Escape \\( and \\) like \\(foo\\).",
            "See \\[1\\], \\[x\\] done, \\[WIP\\], \\[0, 1\\] and \\[a\\](b).",
            "A literal \\\\(x\\\\) backslash.",
            "Code `\\(x\\)` and\n\n```\n\\[\nx^2\n\\]\n```\n",
            "Braces \\(\\frac{1}{\\) and \\(a $ b\\).",
            "Bad \\(\\undefinedmacro\\) here.",
            "\\[\nnever\n\nclosed \\]\n",
            "\\[\nstill open",
            "\\[ x^2\nsplit \\]\n",
            // Escaped in addresses, and where a price's dollar sign could
            // pair with the one math is handed over in.
            "See [Avatar](https://en.wikipedia.org/wiki/Avatar_\\(2009_film\\)) now",
            "Open https://x.org/wiki/F_\\(2009_film\\) or [a](\\(x_1\\)).",
            "Costs $5 (\\(x\\)) and more",
            "Match \\([a-z]+\\) or \\(a.*b\\).",
        ] {
            assert_eq!(rewrite(body), body, "{body:?}");
        }
    }

    /// Math in TeX's delimiters shows as written while it streams, and when
    /// it closes, or turns out not to be math, the parser is told to read
    /// it again from where it opened rather than the whole answer again.
    #[test]
    fn open_tex_delimiters_show_as_written_until_they_close() {
        let mut source = Source::default();
        let mut given = String::new();
        take(source.advance("Area \\(\\pi r", true), &mut given);
        assert_eq!(given, "Area \\\\\\(\\pi r");
        assert!(source.provisional());
        let step = source.advance("Area \\(\\pi r^2\\) is", true);
        assert_eq!(
            step,
            Step::Replace {
                from: 5,
                text: "$\\(\\pi r^2\\)$ is".into()
            }
        );
        take(step, &mut given);
        assert_eq!(given, unfinished("Area \\(\\pi r^2\\) is"));

        // Display math over lines.
        let mut source = Source::default();
        let mut given = String::new();
        let body = "Intro\n\n\\[\n- a\n";
        take(source.advance(body, true), &mut given);
        assert_eq!(given, "Intro\n\n\\\\\\[\n\\- a\n");
        let step = source.advance("Intro\n\n\\[\n- a\n\\]\n", true);
        assert_eq!(
            step,
            Step::Replace {
                from: 7,
                text: "$$\\[\u{2028}- a\u{2028}\\]$$\n".into()
            }
        );

        // A blank line ends it as text.
        let mut source = Source::default();
        let mut given = String::new();
        take(source.advance("\\[\nx\n", true), &mut given);
        take(source.advance("\\[\nx\n\nnext", true), &mut given);
        assert_eq!(given, "\\[\nx\n\nnext");

        // A backslash at the end of a delta may yet open math, so the
        // letters after it are not taken as plain text.
        let mut source = Source::default();
        let mut given = String::new();
        take(source.advance_append("Intro \\", true), &mut given);
        take(source.advance_append("Intro \\(x + y", true), &mut given);
        assert_eq!(given, unfinished("Intro \\(x + y"));

        // No restart for any cut of the math corpus.
        for body in &CORPUS[CORPUS.len() - 4..] {
            let mut source = Source::default();
            for end in (1..=body.len()).filter(|end| body.is_char_boundary(*end)) {
                let step = source.advance(&body[..end], true);
                assert!(!matches!(step, Step::Restart(_)), "{body:?} at {end}");
            }
        }
    }

    #[test]
    fn a_rewritten_body_is_not_trusted_as_an_append() {
        let mut source = Source::default();
        assert_eq!(
            source.advance("one\ntwo\nthree", true),
            Step::Append("one\ntwo\nthree".into())
        );
        // Shorter than what was consumed: the caller's body is another text.
        assert_eq!(source.advance("one", true), Step::Restart("one".into()));
        assert_eq!(
            source.advance("one\n<b>", true),
            Step::Append("\n\\<b>".into())
        );
    }
}
