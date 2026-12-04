//! Bounded Markdown rows for a message that cannot be presented whole.
use super::{Arc, Fence, HashMap, Key, Seam, chat, text};
use chat::{Item, ItemContent, TRANSCRIPT_PART_BYTES};

pub(super) const ROW_BYTES: usize = 3 * TRANSCRIPT_PART_BYTES;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Block {
    /// The opening of the message lies outside this window.
    Unknown,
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
    Text,
}

/// The synthetic opener for code whose real opener is outside the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FenceContext {
    fence: Fence,
    line: Line,
}

impl FenceContext {
    pub(in crate::app::chat_ui) fn mid_line(self) -> bool {
        self.line != Line::Blank(0)
    }

    pub(in crate::app::chat_ui) fn add_opener(self, body: &str) -> String {
        let mut fence = self.fence;
        let mut text = String::with_capacity(body.len() + fence.length + 8);
        if !self.mid_line() {
            fence.write_opener(&mut text);
            text.push_str(body);
            return text;
        }

        // A storage cut can start between two bytes on a line. Classify
        // its suffix with the preceding bytes' line state. Use a synthetic
        // delimiter longer than any literal delimiter in the displayed code,
        // and replace only the real closing line in the parser's input.
        let mut lengths = [3, 3];
        let mut line = self.line;
        let mut code_end = 0;
        let mut following = None;
        for raw in body.split_inclusive('\n') {
            let bytes = raw.strip_suffix('\n').unwrap_or(raw).as_bytes();
            line.push(bytes);
            if line.closes(fence) {
                following = Some(&body[code_end + raw.len()..]);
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
        if let Some(following) = following {
            text.extend(std::iter::repeat_n(char::from(fence.marker), fence.length));
            text.push('\n');
            text.push_str(following);
        }
        text
    }
}

impl Line {
    fn closes(self, open: Fence) -> bool {
        matches!(self, Self::Marker { fence, closes: true, .. }
            if fence.marker == open.marker && fence.length >= open.length)
    }
    fn push(&mut self, mut bytes: &[u8]) {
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
pub struct Scan {
    block: Block,
    line: Line,
    proven: bool,
}

impl Scan {
    pub(super) fn from_prefix(body: &str) -> Self {
        let mut scan = Self::new(0);
        for line in body.split_inclusive('\n') {
            if let Some(line) = line.strip_suffix('\n') {
                scan.line.push(line.as_bytes());
                scan.finish_line();
            } else {
                scan.line.push(line.as_bytes());
            }
        }
        scan
    }

    fn new(at: usize) -> Self {
        if at == 0 {
            Self {
                block: Block::Prose,
                line: Line::Blank(0),
                proven: true,
            }
        } else {
            // The first bytes may be the end of an arbitrary line.
            Self {
                block: Block::Unknown,
                line: Line::Text,
                proven: false,
            }
        }
    }

    fn finish_line(&mut self) {
        let line = std::mem::replace(&mut self.line, Line::Blank(0));
        let Line::Marker { fence, opens, .. } = line else {
            return;
        };
        if fence.length < 3 {
            return;
        }
        match self.block {
            Block::Code(open) if line.closes(open) => self.block = Block::Prose,
            Block::Prose | Block::Unknown if opens => self.block = Block::Code(fence),
            _ => {}
        }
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
    newline: usize,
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

fn paragraph_boundary(tail: &str) -> bool {
    let line = tail.lines().next().unwrap_or_default();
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
        let mut reference = false;
        let mut newline = 0;
        for at in memchr::memchr_iter(b'\n', body.as_bytes()) {
            let begins = matches!(end.line, Line::Blank(0));
            let line = &body[newline..at];
            end.line.push(line.as_bytes());
            if !matches!(end.block, Block::Code(_)) {
                if begins && reference_definition(line, &body[at + 1..]) {
                    reference = true;
                    blank = None;
                }
                if !reference && matches!(end.line, Line::Blank(_)) {
                    blank = Some(at + 1);
                }
            }
            end.finish_line();
            newline = at + 1;
        }
        end.line.push(
            body.as_bytes()
                .get(newline..)
                .expect("line ends inside part"),
        );
        Self {
            input,
            end,
            blank: blank.filter(|&at| paragraph_boundary(&body[at..])),
            newline,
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
}

impl Page {
    pub(super) fn knows(&self, source: Option<&Key>, at: usize) -> bool {
        source.is_some_and(|key| self.checkpoints.contains_key(&(key.clone(), at)))
    }

    pub(super) fn rows(
        &mut self,
        previous: &mut Self,
        parts: &[Arc<Item>],
        source: Option<&Key>,
        mut at: usize,
        initial: Option<Scan>,
    ) -> Vec<Row> {
        let mut rows = Vec::with_capacity(parts.len());
        let mut scan = source
            .and_then(|key| previous.checkpoints.get(&(key.clone(), at)).copied())
            .or(initial)
            .unwrap_or_else(|| Scan::new(at));
        let mut first = 0;
        let mut skip = 0;
        let mut bytes = 0;
        let mut fence = scan.display_fence().map(|fence| FenceContext {
            fence,
            line: scan.line,
        });
        let mut seam = None;
        for (index, part) in parts.iter().enumerate() {
            let (body, ..) = text(part).expect("a run holds only text");
            if scan.proven
                && let Some(key) = source
            {
                self.checkpoints.insert((key.clone(), at), scan);
            }
            let part_key = source.map_or_else(
                || Bytes::Items(vec![Arc::as_ptr(part) as usize], 0, body.len()),
                |key| Bytes::Source(key.clone(), at..at + body.len()),
            );
            let scanned = previous
                .scans
                .remove(&part_key)
                .filter(|scanned| scanned.input == scan)
                .unwrap_or_else(|| Part::scan(body, scan));
            self.scans.insert(part_key, scanned);
            scan = scanned.end;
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
                });
                break;
            };
            let next_bytes = text(next).expect("a run holds only text").0.len();
            let (stop, following_fence, next_seam) = if let Some(stop) = scanned.blank {
                (stop, None, Seam::Paragraph)
            } else if bytes + next_bytes > ROW_BYTES {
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
            });
            (first, skip) = if stop == body.len() {
                (index + 1, 0)
            } else {
                (index, stop)
            };
            bytes = body.len() - stop;
            fence = following_fence;
            seam = Some(next_seam);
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
                let mut joined = String::new();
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

    #[test]
    fn a_split_delimiter_requires_the_same_marker_and_enough_characters() {
        let start = Part::scan("Paragraph.\r\n\r\n   ``", Scan::new(0));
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
        assert!(Part::scan(text, Scan::new(0)).blank.is_some());
        assert!(
            Part::scan("Prefix\n\n<https://example.test>", Scan::new(0))
                .blank
                .is_some()
        );
        assert!(
            Part::scan("Prefix\n\n<script>\n", Scan::new(0))
                .blank
                .is_none()
        );
        assert!(
            Part::scan("[label]: /test\n\nUse [label].", Scan::new(0))
                .blank
                .is_none()
        );
    }

    #[test]
    fn a_bare_fence_after_a_paragraph_opens_in_a_cold_window() {
        let body = "ordinary prose\n\n```\ncode\n```\n\nMore prose.\n";
        let part = Part::scan(body, Scan::new(TRANSCRIPT_PART_BYTES));
        assert!(part.end.display_fence().is_none());
        assert!(part.blank.is_some());
    }

    #[test]
    fn a_reference_destination_on_the_next_line_keeps_the_definition_with_its_use() {
        let body = "[label]:\n  /test\n\nUse [label].";
        assert!(Part::scan(body, Scan::new(0)).blank.is_none());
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
        let scan = Scan::from_prefix("```rust\ncode\n``");
        let context = FenceContext {
            fence: scan.display_fence().unwrap(),
            line: scan.line,
        };
        let parsed = super::super::markdown::Content::parse(&context.add_opener("`\n\nAfter.\n"));
        assert!(parsed.items().iter().any(
            |item| matches!(item, super::super::markdown::Item::Paragraph(text)
            if text.plain().contains("After."))
        ));
    }
}
