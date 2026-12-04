//! Bounded Markdown rows for a message that cannot be presented whole.
use super::{Arc, Fence, HashMap, Key, Seam, chat, text};
use chat::{Item, ItemContent, TRANSCRIPT_PART_BYTES};

pub(super) const ROW_BYTES: usize = 3 * TRANSCRIPT_PART_BYTES;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Block {
    #[default]
    Prose,
    Code(Fence),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Line {
    Blank(u8),
    Marker {
        fence: Fence,
        suffix: bool,
        closes: bool,
        opens: bool,
        info_done: bool,
    },
    HtmlStart(HtmlStart),
    Text,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct HtmlStart {
    prefix: [u8; 9],
    len: u8,
    block: Option<Html>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Html {
    kind: HtmlKind,
    matched: u8,
    closed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum HtmlKind {
    Comment,
    Pre,
    Script,
    Style,
    Textarea,
}

impl HtmlKind {
    const OPENERS: [(&'static [u8], Self); 5] = [
        (b"<!--", Self::Comment),
        (b"<pre", Self::Pre),
        (b"<script", Self::Script),
        (b"<style", Self::Style),
        (b"<textarea", Self::Textarea),
    ];

    fn closing(self) -> &'static [u8] {
        match self {
            Self::Comment => b"-->",
            Self::Pre => b"</pre>",
            Self::Script => b"</script>",
            Self::Style => b"</style>",
            Self::Textarea => b"</textarea>",
        }
    }
}

impl HtmlStart {
    fn push(&mut self, mut bytes: &[u8]) -> bool {
        while self.block.is_none() {
            let Some((&byte, rest)) = bytes.split_first() else {
                return true;
            };
            let len = usize::from(self.len);
            let prefix = &self.prefix[..len];
            if let Some((_, kind)) = HtmlKind::OPENERS.iter().find(|(opener, kind)| {
                *opener == prefix
                    && (*kind == HtmlKind::Comment || matches!(byte, b' ' | b'\t' | b'\r' | b'>'))
            }) {
                self.block = Some(Html {
                    kind: *kind,
                    matched: 0,
                    closed: false,
                });
                break;
            }
            let Some(slot) = self.prefix.get_mut(len) else {
                return false;
            };
            *slot = byte.to_ascii_lowercase();
            self.len += 1;
            if !HtmlKind::OPENERS
                .iter()
                .any(|(opener, _)| opener.starts_with(&self.prefix[..=len]))
            {
                return false;
            }
            bytes = rest;
        }
        if let Some(block) = &mut self.block {
            block.push(bytes);
        }
        true
    }

    fn finish(mut self) -> Option<Html> {
        self.push(b" ");
        self.block.filter(|block| !block.closed)
    }
}

impl Html {
    fn push(&mut self, bytes: &[u8]) {
        if self.closed {
            return;
        }
        let closing = self.kind.closing();
        for &byte in bytes {
            if byte == closing[usize::from(self.matched)] {
                self.matched += 1;
                if usize::from(self.matched) == closing.len() {
                    self.closed = true;
                    break;
                }
            } else if self.kind == HtmlKind::Comment && self.matched == 2 && byte == b'-' {
                // The last two hyphens can still start a comment closer.
            } else {
                self.matched = u8::from(byte == closing[0]);
            }
        }
    }
}

/// The synthetic opener for code whose real opener is outside the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FenceContext {
    fence: Fence,
    line: Line,
}

impl FenceContext {
    #[cfg(test)]
    pub(in crate::app::chat_ui) fn after_prefix(prefix: &str) -> Self {
        let scan = Scan::from_prefix(prefix);
        Self {
            fence: scan.display_fence().expect("prefix ends inside a fence"),
            line: scan.line,
        }
    }

    #[cfg(test)]
    pub(in crate::app::chat_ui) fn add_opener(self, body: &str) -> String {
        self.rewrite(body).0
    }

    pub(in crate::app::chat_ui) fn rewrite(self, body: &str) -> (String, FenceRewrite) {
        let mut fence = self.fence;
        let mut text = String::with_capacity(body.len() + fence.length + 8);
        if self.line == Line::Blank(0) {
            fence.write_opener(&mut text);
            text.push_str(body);
            return (text, FenceRewrite::new(Some(fence), None, body));
        }

        // A storage cut can start between two bytes on a line. Classify
        // its suffix with the preceding bytes' line state. Use a synthetic
        // delimiter longer than any literal delimiter in the displayed code,
        // and replace only the real closing line in the parser's input.
        let mut lengths = [3, 3];
        let mut line = self.line;
        let mut code_end = 0;
        let mut close = None;
        for raw in body.split_inclusive('\n') {
            let bytes = raw.strip_suffix('\n').unwrap_or(raw).as_bytes();
            line.push(bytes);
            if line.closes(fence) {
                close = Some((code_end, code_end + raw.len()));
                break;
            }
            let mut literal = Line::Blank(0);
            literal.push(bytes);
            if let Line::Marker {
                fence: marker,
                closes: true,
                ..
            } = literal
            {
                let length = &mut lengths[usize::from(marker.marker == b'~')];
                *length = (*length).max(marker.length + 1);
            }
            line = Line::Blank(0);
            code_end += raw.len();
        }
        if let Some((0, after)) = close {
            text.push_str(&body[after..]);
            return (text, FenceRewrite::new(None, close, body));
        }
        let language = &fence.language[..fence.language_len as usize];
        (fence.marker, fence.length) = if lengths[0] <= lengths[1] && !language.contains(&b'`') {
            (b'`', lengths[0])
        } else {
            (b'~', lengths[1])
        };
        fence.write_opener(&mut text);
        if code_end != 0 {
            // Markdown removes the opener's indentation from the code. On
            // this first, partial line, some or all of that indent precedes
            // the visible bytes and must be supplied to the parser.
            let missing_indent = match self.line {
                Line::Blank(indent) => indent.min(fence.indent),
                _ => fence.indent,
            };
            text.extend(std::iter::repeat_n(' ', missing_indent as usize));
            text.push_str(&body[..code_end]);
        }
        if let Some((_, after)) = close {
            text.extend(std::iter::repeat_n(char::from(fence.marker), fence.length));
            text.push('\n');
            text.push_str(&body[after..]);
        }
        (text, FenceRewrite::new(Some(fence), close, body))
    }
}

/// The synthetic edits which can invalidate a proven append of raw source.
#[derive(Clone, Copy)]
pub(in crate::app::chat_ui) struct FenceRewrite {
    opener: Option<Fence>,
    close: Option<(usize, usize)>,
    bytes: usize,
}

impl FenceRewrite {
    fn new(opener: Option<Fence>, close: Option<(usize, usize)>, body: &str) -> Self {
        Self {
            opener,
            close,
            bytes: body.len(),
        }
    }

    pub(in crate::app::chat_ui) fn extends(self, previous: Self) -> bool {
        self.opener == previous.opener
            && self.bytes >= previous.bytes
            && match previous.close {
                Some(close) => self.close == Some(close),
                None => self.close.is_none_or(|(start, _)| start >= previous.bytes),
            }
    }
}

impl Line {
    fn closes(self, open: Fence) -> bool {
        matches!(self, Self::Marker { fence, closes: true, .. }
            if fence.marker == open.marker && fence.length >= open.length)
    }
    fn push(&mut self, bytes: &[u8]) {
        self.push_with_html(bytes, false);
    }

    fn push_with_html(&mut self, mut bytes: &[u8], allow_html: bool) {
        if let Self::Blank(indent) = self {
            let whitespace = bytes
                .iter()
                .take_while(|byte| matches!(byte, b' ' | b'\t' | b'\r'))
                .count();
            *indent = if bytes[..whitespace].iter().all(|byte| *byte == b' ') {
                (usize::from(*indent) + whitespace).min(4) as u8
            } else {
                4
            };
            bytes = &bytes[whitespace..];
            let Some(&marker) = bytes.first() else { return };
            if *indent <= 3 && allow_html && marker == b'<' {
                let mut start = HtmlStart {
                    prefix: [0; 9],
                    len: 0,
                    block: None,
                };
                *self = if start.push(bytes) {
                    Self::HtmlStart(start)
                } else {
                    Self::Text
                };
                return;
            }
            if *indent > 3 || !matches!(marker, b'`' | b'~') {
                *self = Self::Text;
                return;
            }
            *self = Self::Marker {
                fence: Fence {
                    marker,
                    length: 0,
                    indent: *indent,
                    language: [0; 32],
                    language_len: 0,
                },
                suffix: false,
                closes: true,
                opens: true,
                info_done: false,
            };
        }
        if let Self::HtmlStart(start) = self {
            if !start.push(bytes) {
                *self = Self::Text;
            }
            return;
        }
        if let Self::Marker {
            fence,
            suffix,
            closes,
            opens,
            info_done,
        } = self
        {
            if !*suffix {
                let markers = bytes
                    .iter()
                    .take_while(|byte| **byte == fence.marker)
                    .count();
                fence.length += markers;
                bytes = &bytes[markers..];
            }
            if !bytes.is_empty() {
                *suffix = true;
                *closes &= bytes
                    .iter()
                    .all(|byte| matches!(byte, b' ' | b'\t' | b'\r'));
                *opens &= fence.marker != b'`' || !bytes.contains(&b'`');
                if !*info_done {
                    for &byte in bytes {
                        if byte.is_ascii_whitespace() {
                            if fence.language_len != 0 {
                                *info_done = true;
                                break;
                            }
                        } else if let Some(slot) =
                            fence.language.get_mut(fence.language_len as usize)
                        {
                            *slot = byte;
                            fence.language_len += 1;
                        } else {
                            fence.language_len = 0;
                            *info_done = true;
                            break;
                        }
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Scan {
    block: Block,
    line: Line,
    html: Option<Html>,
}

impl Default for Scan {
    fn default() -> Self {
        Self {
            block: Block::Prose,
            line: Line::Blank(0),
            html: None,
        }
    }
}

impl Scan {
    #[cfg(test)]
    pub(super) fn from_prefix(body: &str) -> Self {
        let mut scan = Self::default();
        scan.push(body);
        scan
    }

    pub(super) fn push(&mut self, body: &str) {
        for line in body.split_inclusive('\n') {
            if let Some(line) = line.strip_suffix('\n') {
                self.push_line(line.as_bytes());
                self.finish_line();
            } else {
                self.push_line(line.as_bytes());
            }
        }
    }

    fn push_line(&mut self, bytes: &[u8]) {
        if let Some(html) = &mut self.html {
            html.push(bytes);
        }
        // The renderer escapes HTML. Its Markdown fences still count, even
        // where we keep the surrounding HTML source together for paging.
        self.line.push_with_html(
            bytes,
            self.html.is_none() && matches!(self.block, Block::Prose),
        );
    }

    fn finish_line(&mut self) {
        let line = std::mem::replace(&mut self.line, Line::Blank(0));
        if let Some(html) = &mut self.html {
            if html.closed {
                self.html = None;
            } else {
                html.matched = 0;
            }
        }
        if let Line::HtmlStart(start) = line {
            self.html = start.finish();
            return;
        }
        let Line::Marker { fence, opens, .. } = line else {
            return;
        };
        if fence.length < 3 {
            return;
        }
        match self.block {
            Block::Code(open) if line.closes(open) => self.block = Block::Prose,
            Block::Prose if opens => self.block = Block::Code(fence),
            _ => {}
        }
    }

    fn protects_html(self) -> bool {
        self.html.is_some() || matches!(self.line, Line::HtmlStart(_))
    }

    fn display_fence(self) -> Option<Fence> {
        if let Block::Code(fence) = self.block
            && fence.length <= TRANSCRIPT_PART_BYTES
        {
            Some(fence)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy)]
struct Part {
    input: Scan,
    end: Scan,
    blank: Option<usize>,
    trailing_blank: Option<usize>,
    newline: usize,
    references: bool,
    first_paragraph: bool,
}

/// Prefix state and the scans of the parts that were visible when the read
/// began. The UI can choose row boundaries without scanning that window again.
#[derive(Clone)]
pub struct PrefixScan {
    checkpoint: Scan,
    parts: Vec<(std::ops::Range<usize>, Part)>,
}

impl PrefixScan {
    pub(super) fn new(
        checkpoint: Scan,
        mut at: usize,
        parts: &[Arc<Item>],
        cancelled: impl Fn() -> bool,
    ) -> Option<Self> {
        let mut scans = Vec::with_capacity(parts.len());
        let mut scan = checkpoint;
        for part in parts {
            if cancelled() {
                return None;
            }
            let (body, ..) = text(part).expect("a run holds only text");
            let scanned = Part::scan(body, scan);
            scans.push((at..at + body.len(), scanned));
            at += body.len();
            scan = scanned.end;
        }
        Some(Self {
            checkpoint,
            parts: scans,
        })
    }
}

fn indented(line: &str) -> Option<&str> {
    let rest = line.trim_start_matches(' ');
    (line.len() - rest.len() <= 3 && !rest.starts_with('\t')).then_some(rest)
}

fn reference_definition(line: &str, next: &str) -> bool {
    let Some(line) = indented(line) else {
        return false;
    };
    let Some((_, destination)) = line
        .split_once("]:")
        .filter(|(label, _)| label.starts_with('['))
    else {
        return false;
    };
    let continued;
    let candidate = if destination.trim().is_empty() {
        continued = format!("{line}\n{}", next.lines().next().unwrap_or_default());
        &continued
    } else {
        line
    };
    pulldown_cmark::Parser::new(candidate)
        .reference_definitions()
        .iter()
        .next()
        .is_some()
}

fn paragraph_boundary(line: &str) -> bool {
    if line.trim().is_empty() {
        return false;
    }
    let Some(content) = indented(line) else {
        return false;
    };
    if content.starts_with('<')
        && matches!(
            pulldown_cmark::Parser::new(content).next(),
            Some(pulldown_cmark::Event::Start(pulldown_cmark::Tag::HtmlBlock))
        )
    {
        return false;
    }
    !line.starts_with([' ', '\t', '>', '-', '+', '*'])
        && !line
            .trim_start_matches(|ch: char| ch.is_ascii_digit())
            .starts_with(['.', ')'])
}

impl Part {
    fn scan(body: &str, input: Scan) -> Self {
        let mut end = input;
        let mut blank = None;
        let mut pending_blank = None;
        let mut reference = false;
        let mut references = false;
        let mut first_paragraph = None;
        let mut newline = 0;
        for at in memchr::memchr_iter(b'\n', body.as_bytes()) {
            let begins = matches!(end.line, Line::Blank(0));
            let line = &body[newline..at];
            end.push_line(line.as_bytes());
            if matches!(end.block, Block::Prose) {
                references |= memchr::memmem::find(line.as_bytes(), b"]:").is_some();
                if begins && reference_definition(line, &body[at + 1..]) {
                    reference = true;
                    blank = None;
                    pending_blank = None;
                }
                if !reference && !end.protects_html() {
                    if matches!(end.line, Line::Blank(_)) {
                        pending_blank = Some(at + 1);
                    } else if let Some(candidate) = pending_blank.take()
                        && paragraph_boundary(line)
                    {
                        blank = Some(candidate);
                    }
                }
            }
            if first_paragraph.is_none() && !matches!(end.line, Line::Blank(_)) {
                first_paragraph = Some(paragraph_boundary(line));
            }
            end.finish_line();
            newline = at + 1;
        }
        let remainder = &body[newline..];
        references |= matches!(end.block, Block::Prose)
            && (memchr::memmem::find(remainder.as_bytes(), b"]:").is_some()
                || remainder.ends_with(']'));
        if let Some(candidate) = pending_blank
            && !remainder.trim().is_empty()
        {
            pending_blank = None;
            // A storage part can end in the number of a list marker.
            if paragraph_boundary(remainder) && !remainder.bytes().all(|byte| byte.is_ascii_digit())
            {
                blank = Some(candidate);
            }
        }
        end.push_line(remainder.as_bytes());
        Self {
            input,
            end,
            blank,
            trailing_blank: pending_blank,
            newline,
            references,
            first_paragraph: first_paragraph.unwrap_or(false),
        }
    }
}

#[derive(Default)]
pub(super) struct Page {
    scans: HashMap<Bytes, Part>,
    /// By authoritative source offset so an overlapping page may enter a
    /// fence even when the daemon republishes its part Arcs on append.
    checkpoints: HashMap<(Key, usize), Scan>,
    rows: HashMap<Slice, Arc<Item>>,
}

#[derive(PartialEq, Eq, Hash)]
struct Slice {
    bytes: Bytes,
    fence: Option<FenceContext>,
}

#[derive(PartialEq, Eq, Hash)]
enum Bytes {
    Source(Key, std::ops::Range<usize>),
    Items(Vec<usize>, usize, usize),
}

struct Fragment<'a> {
    inputs: &'a [Arc<Item>],
    skip: usize,
    stop: usize,
    fence: Option<FenceContext>,
    source: Option<(&'a Key, std::ops::Range<usize>)>,
    tail: bool,
}

pub(super) struct Row {
    pub(super) last: usize,
    pub(super) item: Arc<Item>,
    pub(super) fence: Option<FenceContext>,
    pub(super) seam: Option<Seam>,
    pub(super) references: bool,
}

impl Page {
    pub(super) fn knows(&self, source: Option<&Key>, at: usize) -> bool {
        source.is_some_and(|key| self.checkpoints.contains_key(&(key.clone(), at)))
    }

    pub(super) fn install_prefix(&mut self, key: &Key, at: usize, scanned: PrefixScan) {
        self.checkpoints
            .insert((key.clone(), at), scanned.checkpoint);
        self.scans.extend(
            scanned
                .parts
                .into_iter()
                .map(|(range, part)| (Bytes::Source(key.clone(), range), part)),
        );
    }

    pub(super) fn rows(
        &mut self,
        previous: &mut Self,
        parts: &[Arc<Item>],
        source: Option<&Key>,
        mut at: usize,
    ) -> Vec<Row> {
        let mut rows = Vec::with_capacity(parts.len());
        let initial = source
            .and_then(|key| previous.checkpoints.get(&(key.clone(), at)).copied())
            .or_else(|| (at == 0).then(Scan::default));
        let Some(mut scan) = initial else {
            // A closing delimiter might be the first fence in a cold window.
            // Keep the resident bytes together until a read establishes context.
            let stop = text(parts.last().expect("a run holds parts"))
                .unwrap()
                .0
                .len();
            let end = at
                + parts
                    .iter()
                    .map(|part| text(part).unwrap().0.len())
                    .sum::<usize>();
            return vec![Row {
                last: parts.len() - 1,
                item: self.row(
                    previous,
                    Fragment {
                        inputs: parts,
                        skip: 0,
                        stop,
                        fence: None,
                        source: source.map(|key| (key, at..end)),
                        tail: true,
                    },
                ),
                fence: None,
                seam: None,
                references: false,
            }];
        };
        let mut fence = scan.display_fence().map(|fence| FenceContext {
            fence,
            line: scan.line,
        });
        let mut offset = at;
        let mut scans = Vec::with_capacity(parts.len());
        for part in parts {
            let (body, ..) = text(part).expect("a run holds only text");
            if let Some(key) = source {
                self.checkpoints.insert((key.clone(), offset), scan);
            }
            let part_key = source.map_or_else(
                || Bytes::Items(vec![Arc::as_ptr(part) as usize], 0, body.len()),
                |key| Bytes::Source(key.clone(), offset..offset + body.len()),
            );
            let scanned = previous
                .scans
                .remove(&part_key)
                .filter(|scanned| scanned.input == scan)
                .unwrap_or_else(|| Part::scan(body, scan));
            self.scans.insert(part_key, scanned);
            scan = scanned.end;
            offset += body.len();
            scans.push(scanned);
        }
        if let Some(key) = source {
            self.checkpoints.insert((key.clone(), offset), scan);
        }

        let mut first = 0;
        let mut skip = 0;
        let mut bytes = 0;
        let mut seam = None;
        let mut references = false;
        for (index, (part, scanned)) in parts.iter().zip(&scans).enumerate() {
            let (body, ..) = text(part).expect("a run holds only text");
            references |= scanned.references;
            let scan = scanned.end;
            at += body.len();
            bytes += body.len();

            let Some(next) = parts.get(index + 1) else {
                let row = self.row(
                    previous,
                    Fragment {
                        inputs: &parts[first..=index],
                        skip,
                        stop: body.len(),
                        fence,
                        source: source.map(|key| (key, at - bytes..at)),
                        tail: true,
                    },
                );
                rows.push(Row {
                    last: index,
                    item: row,
                    fence,
                    seam,
                    references,
                });
                break;
            };
            let (next, ..) = text(next).expect("a run holds only text");
            let trailing = scanned
                .trailing_blank
                .filter(|_| scanned.newline == body.len());
            let keep_trailing = trailing.is_some() && !scans[index + 1].first_paragraph;
            let trailing = trailing.filter(|_| !keep_trailing);
            let (stop, following_fence, next_seam) = if let Some(stop) = trailing.or(scanned.blank)
            {
                (stop, None, Seam::Paragraph)
            } else if bytes + next.len() > ROW_BYTES && !scan.protects_html() && !keep_trailing {
                // A physical line boundary also keeps a split code line
                // from being interpreted as a delimiter in the next row.
                let stop = if scanned.newline > 0 {
                    scanned.newline
                } else {
                    body.len()
                };
                let following_fence = scan.display_fence().map(|fence| FenceContext {
                    fence,
                    line: if scanned.newline > 0 {
                        Line::Blank(0)
                    } else {
                        scan.line
                    },
                });
                (stop, following_fence, Seam::Forced)
            } else {
                continue;
            };

            let row = self.row(
                previous,
                Fragment {
                    inputs: &parts[first..=index],
                    skip,
                    stop,
                    fence,
                    source: source.map(|key| (key, at - bytes..at - body.len() + stop)),
                    tail: false,
                },
            );
            rows.push(Row {
                last: index,
                item: row,
                fence,
                seam,
                references,
            });
            (first, skip) = if stop == body.len() {
                (index + 1, 0)
            } else {
                (index, stop)
            };
            bytes = body.len() - stop;
            fence = following_fence;
            seam = Some(next_seam);
            references = bytes != 0 && scanned.references;
        }
        rows
    }

    fn row(&mut self, previous: &mut Self, fragment: Fragment<'_>) -> Arc<Item> {
        let Fragment {
            inputs,
            skip,
            stop,
            fence,
            source,
            tail,
        } = fragment;
        let anchor = &inputs[usize::from(skip != 0)];
        let (body, thinking, phase) = text(anchor).expect("text part");
        // Only the last displayed fragment carries the message timestamp.
        // Earlier fragments can keep their exact Arc during an append even
        // when the daemon updates the timestamp on every raw part.
        let at = anchor.at.filter(|_| tail);
        if inputs.len() == 1 && stop == body.len() && fence.is_none() && anchor.at == at {
            return anchor.clone();
        }
        let slice = Slice {
            bytes: source.map_or_else(
                || {
                    Bytes::Items(
                        inputs
                            .iter()
                            .map(|part| Arc::as_ptr(part) as usize)
                            .collect(),
                        skip,
                        stop,
                    )
                },
                |(key, range)| Bytes::Source(key.clone(), range),
            ),
            fence,
        };
        let row = previous
            .rows
            .remove(&slice)
            .filter(|row| {
                row.id == anchor.id
                    && row.role == anchor.role
                    && row.at == at
                    && row.started_at == anchor.started_at
                    && text(row)
                        .is_some_and(|(_, thought, slot)| (thought, slot) == (thinking, phase))
            })
            .unwrap_or_else(|| {
                let capacity = match &slice.bytes {
                    Bytes::Source(_, range) => range.len(),
                    Bytes::Items(..) => 0,
                };
                let mut joined = String::with_capacity(capacity);
                for (offset, part) in inputs.iter().enumerate() {
                    let (body, ..) = text(part).expect("a run holds only text");
                    let start = if offset == 0 { skip } else { 0 };
                    let end = if offset + 1 == inputs.len() {
                        stop
                    } else {
                        body.len()
                    };
                    joined.push_str(&body[start..end]);
                }
                Arc::new(Item {
                    id: anchor.id.clone(),
                    role: anchor.role,
                    at,
                    started_at: anchor.started_at,
                    content: ItemContent::Text {
                        text: joined,
                        thinking,
                        phase,
                    },
                })
            });
        self.rows.insert(slice, row.clone());
        row
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(parts: &[&str]) -> Vec<String> {
        let items = parts
            .iter()
            .enumerate()
            .map(|(index, body)| {
                Arc::new(Item {
                    id: index.to_string(),
                    role: chat::Role::Assistant,
                    at: None,
                    started_at: None,
                    content: ItemContent::Text {
                        text: (*body).to_owned(),
                        thinking: false,
                        phase: chat::Phase::Final,
                    },
                })
            })
            .collect::<Vec<_>>();
        Page::default()
            .rows(&mut Page::default(), &items, None, 0)
            .iter()
            .map(|row| text(&row.item).unwrap().0.to_owned())
            .collect()
    }

    #[test]
    fn a_later_unsuitable_blank_keeps_the_earlier_cut_before_a_table() {
        let table = "| Check | Result |\n|---|---|\n| First | Passed |\n";
        let first = format!("Introduction.\n\n{table}\n- One\n");
        let rendered = rows(&[&first, "  continued\n"]);
        assert_eq!(rendered.len(), 2);
        assert_eq!(rendered[0], "Introduction.\n\n");
        let parsed = super::super::markdown::Content::parse(&rendered[1]);
        assert!(matches!(
            parsed.items().first(),
            Some(super::super::markdown::Item::Table { .. })
        ));
    }

    #[test]
    fn a_trailing_blank_waits_for_the_following_part() {
        let first = "- List item\n\n";
        let nested = "    Continuation of the item.\n";
        assert_eq!(rows(&[first, nested]), [format!("{first}{nested}")]);
        assert_eq!(
            rows(&[first, "New paragraph.\n"]),
            [first, "New paragraph.\n"]
        );
        assert_eq!(rows(&[first, "1"]), [format!("{first}1")]);
        assert_eq!(
            rows(&["- List item\n\n1", ". Numbered item.\n"]),
            ["- List item\n\n1. Numbered item.\n"]
        );
    }

    #[test]
    fn blank_lines_do_not_split_multiline_html() {
        for (opener, rest, closer) in [
            ("<!", "-- comment\n", "--->"),
            ("<PRE", ">\n", "</pre>"),
            ("<scr", "ipt type=\"text/javascript\">\n", "</script>"),
        ] {
            let body = format!(
                "{rest}\n```\n\n{}```\n\n",
                "content\n".repeat(ROW_BYTES / 8)
            );
            let following = format!("{closer}\n\nPlain prose.\n");
            let rendered = rows(&[opener, &body, &following, "Last line.\n"]);
            assert_eq!(
                rendered,
                [
                    format!("{opener}{body}{closer}\n\n"),
                    "Plain prose.\nLast line.\n".into(),
                ]
            );
        }
    }

    #[test]
    fn a_split_delimiter_requires_the_same_marker_and_enough_characters() {
        let start = Part::scan("Paragraph.\r\n\r\n   ``", Scan::default());
        assert!(matches!(
            start.end.line,
            Line::Marker {
                fence: Fence {
                    marker: b'`',
                    length: 2,
                    indent: 3,
                    ..
                },
                ..
            }
        ));
        let middle = Part::scan("``rust\r\nfoo\r\n\r\n~~~\n```\n    ````\n\n", start.end);
        assert!(middle.blank.is_none());
        assert_eq!(middle.end.display_fence().unwrap().length, 4);
        let end = Part::scan("  ````` \n\nOutside.\n", middle.end);
        assert!(end.end.display_fence().is_none());
        assert!(end.blank.is_some());
    }

    #[test]
    fn ordinary_angle_brackets_and_log_labels_leave_paragraph_cuts_available() {
        let text = "[INFO]: this is a log label\nWith Arc<str>.\n\nCheck a < b.";
        assert!(Part::scan(text, Scan::default()).blank.is_some());
        assert!(
            Part::scan("Prefix\n\n<https://example.test>", Scan::default())
                .blank
                .is_some()
        );
        assert!(
            Part::scan("Prefix\n\n<script>\n", Scan::default())
                .blank
                .is_none()
        );
        assert!(
            Part::scan("[label]: /test\n\nUse [label].", Scan::default())
                .blank
                .is_none()
        );
    }

    #[test]
    fn a_bare_fence_after_a_paragraph_opens_in_prose() {
        let body = "ordinary prose\n\n```\ncode\n```\n\nMore prose.\n";
        let part = Part::scan(body, Scan::default());
        assert!(part.end.display_fence().is_none());
        assert!(part.blank.is_some());
    }

    #[test]
    fn a_reference_destination_on_the_next_line_keeps_the_definition_with_its_use() {
        let body = "[label]:\n  /test\n\nUse [label].";
        assert!(Part::scan(body, Scan::default()).blank.is_none());
    }

    #[test]
    fn a_partial_code_line_does_not_become_a_closing_fence() {
        let scan = Scan::from_prefix("```rust\nvalue contains ");
        let context = FenceContext {
            fence: scan.display_fence().unwrap(),
            line: scan.line,
        };
        let parsed = super::super::markdown::Content::parse(
            &context.add_opener("```\nNext code line.\n```\n\nAfter.\n"),
        );
        assert!(
            matches!(parsed.items(), [super::super::markdown::Item::CodeBlock { code, language: Some(language), .. }, super::super::markdown::Item::Paragraph(_)]
            if code.as_ref() == "```\nNext code line.\n" && language == "rust")
        );
    }

    #[test]
    fn an_actual_closing_fence_can_start_before_the_storage_cut() {
        let context = FenceContext::after_prefix("```rust\ncode\n``");
        let parsed = super::super::markdown::Content::parse(&context.add_opener("`\n\nAfter.\n"));
        assert!(matches!(
            parsed.items(),
            [super::super::markdown::Item::Paragraph(text)] if text.plain().as_ref() == "After."
        ));
    }
}
