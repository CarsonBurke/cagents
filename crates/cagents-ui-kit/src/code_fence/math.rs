//! Math in the Markdown this viewer draws: read by the chat's rules and
//! typeset as it typesets it (see [`crate::math`]).

use std::{
    borrow::Cow,
    ops::{Range, RangeInclusive},
    sync::Arc,
};

use cosmic::widget::markdown::{self, Bullet, Item, Run, Text};
use pulldown_cmark::{Event, Options, Parser};

use crate::{
    markdown_source::{self, CRLF, LINE},
    math::{self, Delimiters, Formula},
};

/// A formula in a paragraph, and what it was written in.
#[derive(Debug, Clone)]
pub struct Written {
    pub formula: Arc<Formula>,
    delimiters: Delimiters,
}

impl Written {
    /// The formula as it was written, which is what it copies as.
    pub fn source(&self) -> String {
        self.delimiters.around(&self.formula.source)
    }

    fn of(drawn: &markdown::Drawn) -> Option<Arc<Self>> {
        drawn.drawing.clone().downcast().ok()
    }
}

/// The formulas in `text`, each with the index of its span.
pub fn formulas(text: &Text) -> Vec<(usize, Arc<Written>)> {
    text.drawn()
        .filter_map(|(index, drawn)| Some((index, Written::of(drawn)?)))
        .collect()
}

/// The bytes each formula's TeX takes of the text of `text`, in order.
pub fn formula_bytes(text: &Text) -> Vec<Range<usize>> {
    if text.drawn().next().is_none() {
        return Vec::new();
    }
    let mut end = 0;
    text.runs()
        .filter_map(|run| {
            let start = end;
            end += run.text.len();
            run.drawn.map(|_| start..end)
        })
        .collect()
}

/// The formula `text` is when it is display math on lines of its own.
fn display(text: &Text) -> Option<Arc<Written>> {
    let mut drawn = text.drawn();
    let (_, formula) = drawn.next()?;
    let formula = Written::of(formula).filter(|written| written.formula.display)?;
    (drawn.next().is_none() && text.runs().nth(1).is_none()).then_some(formula)
}

/// Whether `text` is display math on lines of its own, which is shown as a
/// centered block.
pub fn is_display(text: &Text) -> bool {
    display(text).is_some()
}

/// `document` with its math as the parser is to be given it, which reads it
/// with `options`.
///
/// The parser takes any two dollar signs for math and keeps what is between
/// them from being read as Markdown, so the first of two that are prices or
/// shell variables is escaped: "$5 to **$10**" keeps its bold text, and
/// "$5 for $x$" its formula.
pub(super) fn readable(document: &str, options: Options) -> Cow<'_, str> {
    /// An escaped sign frees the one it was paired with to pair with the
    /// next, which leaves about half as many each time.
    const PASSES: usize = 16;

    let mut text = markdown_source::rewrite_math(document, options);
    for _ in 0..PASSES {
        if !text.contains('$') {
            break;
        }
        let signs: Vec<usize> = Parser::new_ext(&text, options | Options::ENABLE_MATH)
            .into_offset_iter()
            .filter_map(|(event, range)| {
                let Event::InlineMath(tex) = event else {
                    return None;
                };
                let (delimiters, tex) = Delimiters::of(&tex, false);
                let next = text[range.end..].chars().next();
                (!delimiters.hold_math(tex, next)).then_some(range.start)
            })
            .collect();
        if signs.is_empty() {
            break;
        }
        let mut escaped = String::with_capacity(text.len() + signs.len());
        let mut copied = 0;
        for sign in signs {
            escaped.push_str(&text[copied..sign]);
            escaped.push('\\');
            copied = sign;
        }
        escaped.push_str(&text[copied..]);
        text = Cow::Owned(escaped);
    }
    text
}

/// The run that shows some math the parser read.
pub(super) fn read(math: markdown::Math<'_>) -> Run {
    let tex = math::lines(Cow::Borrowed(math.tex));
    let (delimiters, tex) = Delimiters::of(&tex, math.display);
    if delimiters.hold_math(tex, math.next) {
        shown(tex, delimiters, math.display)
    } else {
        plain(tex, delimiters)
    }
}

/// `tex` typeset, in display style or in its line, or its source as code
/// when it can't be.
fn shown(tex: &str, delimiters: Delimiters, display: bool) -> Run {
    match math::typeset(tex, display) {
        Some(formula) => Run {
            text: math::on_one_line(tex).collect(),
            drawn: Some(markdown::Drawn {
                advance: formula.advance(),
                line_height: formula.line(),
                drawing: Arc::new(Written {
                    formula,
                    delimiters,
                }),
            }),
            ..Run::default()
        },
        None => Run {
            code: true,
            ..plain(tex, delimiters)
        },
    }
}

fn plain(tex: &str, delimiters: Delimiters) -> Run {
    Run {
        text: delimiters.around(tex),
        ..Run::default()
    }
}

/// `items` with each formula where it belongs. Display math in a paragraph
/// is a block of its own: the text before it ends there, and the text after
/// it follows below. A heading, a table's cell or a link has no room for
/// that, so there it stays in its line, and a picture's description is plain
/// text.
pub(super) fn arranged(items: Vec<Item>) -> Vec<Item> {
    let mut arranged = Vec::with_capacity(items.len());
    for item in items {
        arrange(item, &mut arranged);
    }
    arranged
}

/// Adds `item` to `arranged` as [`arranged`] says.
pub(super) fn arrange(item: Item, arranged: &mut Vec<Item>) {
    let nested = self::arranged;
    let bullet = |bullet| match bullet {
        Bullet::Point { items } => Bullet::Point {
            items: nested(items),
        },
        Bullet::Task { items, done } => Bullet::Task {
            items: nested(items),
            done,
        },
    };
    arranged.push(match item {
        Item::Paragraph(text) => return paragraphs(text, arranged),
        Item::Heading(level, text) => Item::Heading(level, in_line(text)),
        Item::List { start, bullets } => Item::List {
            start,
            bullets: bullets.into_iter().map(bullet).collect(),
        },
        Item::Quote(items) => Item::Quote(nested(items)),
        Item::Table {
            mut columns,
            mut rows,
        } => {
            let cells = columns
                .iter_mut()
                .map(|column| &mut column.header)
                .chain(rows.iter_mut().flat_map(|row| &mut row.cells));
            for item in cells.flatten() {
                if let Item::Paragraph(text) = item {
                    *text = in_line(std::mem::replace(text, Text::from_runs([])));
                }
            }
            Item::Table { columns, rows }
        }
        Item::Image { url, title, alt } => Item::Image {
            url,
            title,
            alt: mapped(alt, |run, written| Run {
                text: written.source(),
                drawn: None,
                ..run
            }),
        },
        item @ (Item::CodeBlock { .. } | Item::Rule) => item,
    });
}

/// `text` with each of its formulas' runs changed by `change`.
fn mapped(text: Text, change: impl Fn(Run, &Written) -> Run) -> Text {
    if text.drawn().next().is_none() {
        return text;
    }
    Text::from_runs(
        text.runs()
            .map(|run| match run.drawn.as_ref().and_then(Written::of) {
                Some(written) => change(run, &written),
                None => run,
            }),
    )
}

/// `run`, set in its line whichever delimiters `written` has.
fn set_in_line(run: Run, written: &Written) -> Run {
    if !written.formula.display {
        return run;
    }
    Run {
        link: run.link,
        ..shown(&written.formula.source, written.delimiters, false)
    }
}

fn in_line(text: Text) -> Text {
    mapped(text, set_in_line)
}

/// `text` as paragraphs, each piece of display math in one of its own.
fn paragraphs(text: Text, arranged: &mut Vec<Item>) {
    let blocks = |text: &Text| {
        text.drawn()
            .filter_map(|(_, drawn)| Written::of(drawn))
            .any(|written| written.formula.display)
    };
    if !blocks(&text) {
        arranged.push(Item::Paragraph(text));
        return;
    }
    let mut end = |runs: &mut Vec<Run>| {
        trim(runs);
        if !runs.is_empty() {
            arranged.push(Item::Paragraph(Text::from_runs(runs.drain(..))));
        }
    };
    let mut line = Vec::new();
    for run in text.runs() {
        match run.drawn.as_ref().and_then(Written::of) {
            Some(written) if written.formula.display => {
                if run.link.is_some() {
                    line.push(set_in_line(run, &written));
                } else {
                    end(&mut line);
                    end(&mut vec![run]);
                }
            }
            _ => line.push(run),
        }
    }
    end(&mut line);
}

/// Drops the white space around `runs`, such as the line break before
/// display math.
fn trim(runs: &mut Vec<Run>) {
    let words = |run: &Run| run.code || run.drawn.is_some() || !run.text.trim().is_empty();
    let Some(last) = runs.iter().rposition(words) else {
        return runs.clear();
    };
    runs.truncate(last + 1);
    let first = runs.iter().position(words).unwrap_or(last);
    runs.drain(..first);
    let text = |run: &Run| !run.code && run.drawn.is_none();
    if let Some(run) = runs.last_mut().filter(|run| text(run)) {
        run.text.truncate(run.text.trim_end().len());
    }
    if let Some(run) = runs.first_mut().filter(|run| text(run)) {
        run.text
            .drain(..run.text.len() - run.text.trim_start().len());
    }
}

/// The lines of `parts`, the paragraphs that `written`, a paragraph as the
/// parser was given it, was split into at its display math. `line_of` is the
/// line a byte of `written` is on.
pub(super) fn lines_of(
    parts: &[Item],
    written: &str,
    line_of: impl Fn(usize) -> u32,
) -> Vec<RangeInclusive<u32>> {
    let source = math::lines(Cow::Borrowed(written));
    // Where each part of the text ends and the next begins.
    let mut formulas = Vec::new();
    let mut end = 0;
    for part in parts {
        let formula = match part {
            Item::Paragraph(text) => display(text),
            _ => None,
        };
        formulas.push(formula.and_then(|written| {
            let written = written.source();
            let mut from = end + source[end..].find(&written)?;
            let mut to = from + written.len();
            // TeX's own delimiters are handed over in dollar signs.
            if written.starts_with('\\')
                && source[end..from].ends_with("$$")
                && source[to..].starts_with("$$")
            {
                from -= 2;
                to += 2;
            }
            end = to;
            Some(from..to)
        }));
    }
    // Where the lines of `source` start in `written`.
    let starts: Vec<usize> = std::iter::once(0)
        .chain(
            written
                .match_indices(['\n', LINE, CRLF])
                .map(|(index, end)| index + end.len()),
        )
        .collect();
    let line = |byte: usize| line_of(starts[source[..byte].matches('\n').count()]);
    let mut at = 0;
    formulas
        .iter()
        .enumerate()
        .map(|(index, formula)| {
            let range = formula.clone().unwrap_or_else(|| {
                let next = formulas[index..].iter().flatten().next();
                at..next.map_or(source.len(), |next| next.start)
            });
            at = range.end;
            let text = &source[range.clone()];
            let from = range.start + (text.len() - text.trim_start().len());
            let to = from + text.trim().len();
            line(from)..=line(to)
        })
        .collect()
}

#[cfg(test)]
mod tests;
