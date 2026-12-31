//! Native Markdown model and parser, without discarded widget highlighting.
//!
//! Adapted from iced_widget/src/markdown.rs at libcosmic revision
//! caec74c2559924443f12fc6faf97a5bcefe6271d. Rendering remains in prose.rs.
//! Keeping the parser model here exposes cheap logical text/byte ranges to
//! selection and virtualization without forcing styled spans for hidden rows.
/*
Copyright 2019 Héctor Ramón, Iced contributors

Permission is hereby granted, free of charge, to any person obtaining a copy of
this software and associated documentation files (the "Software"), to deal in
the Software without restriction, including without limitation the rights to
use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software is furnished to do so,
subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS
FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
*/
use super::table_layout::{Face, Measure, Run as TableRun};
use super::{image_preview, math, pull_request_links};
use crate::document_link::{EXTENSIONLESS_FILES, file_extension, names_host, written_position};
use crate::ui_controls::ReferenceState;
use cosmic::iced::widget::{span, text};
use cosmic::iced::{Font, font};
pub use cosmic::widget::markdown::{HeadingLevel, Settings, Style};
use imbl::Vector;
#[cfg(any(test, feature = "test-support"))]
use std::cell::Cell;
use std::{
    borrow::{BorrowMut, Cow},
    cell::{OnceCell, RefCell},
    collections::{HashMap, HashSet},
    mem,
    ops::Range,
    rc::Rc,
    sync::{Arc, Mutex, OnceLock},
};
use unicase::UniCase;
pub type Uri = Arc<str>;

/// An immutable snapshot of parsed blocks, sharing the parser's persistent
/// sequence without taking its mutable state or its flattened view.
pub struct Items(pub(crate) Vector<Arc<Item>>);

impl Items {
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &Item> {
        self.0.iter().map(Arc::as_ref)
    }
}

/// A bunch of Markdown that has been parsed.
#[derive(Debug, Default, Clone)]
pub struct Content {
    items: Vector<Arc<Item>>,
    // Compatibility for consumers that need a contiguous slice. Streaming
    // publication and rendering use the persistent sequence directly.
    flat: OnceCell<Vec<Item>>,
    unchanged: usize,
    incomplete: HashMap<usize, Section>,
    state: State,
    open_fence: Option<OpenFence>,
    open_plain: bool,
    /// Raw EOF spaces become rendered only when later nonspace arrives.
    pending_spaces: usize,
    // A partially typed table row can temporarily parse as a following
    // paragraph. Keep both items in the unfinished source until separated.
    reparse_items: usize,
    /// How much of a growing message its scope was last read from.
    scoped: usize,
    #[cfg(any(test, feature = "test-support"))]
    parsed_bytes: usize,
    #[cfg(any(test, feature = "test-support"))]
    disposal: Option<Arc<Disposal>>,
}
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
struct Disposal(std::sync::mpsc::Sender<std::thread::ThreadId>);
#[cfg(any(test, feature = "test-support"))]
impl Drop for Disposal {
    fn drop(&mut self) {
        let _ = self.0.send(std::thread::current().id());
    }
}

#[derive(Debug, Clone)]
struct Section {
    // One raw CommonMark unit may produce several display items (images
    // surrounded by text). Rebuild the whole unit exactly once.
    items: usize,
    content: String,
    references: HashSet<ReferenceLabel>,
}

impl Content {
    #[cfg(any(test, feature = "test-support"))]
    pub fn has_open_fence_for_test(&self) -> bool {
        self.open_fence.is_some()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn parsed_work_bytes(&self) -> usize {
        self.parsed_bytes
    }

    /// Creates a new empty [`Content`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Shows source whose surrounding Markdown context is unavailable.
    pub fn literal(source: String) -> Self {
        Self {
            items: std::iter::once(Arc::new(Item::Paragraph(Text::literal(source)))).collect(),
            ..Self::default()
        }
    }

    /// Creates some new [`Content`] by parsing the given Markdown.
    #[cfg(any(test, feature = "test-support"))]
    pub fn parse(markdown: &str) -> Self {
        Self::parse_labelled(markdown, Arc::default())
    }

    /// Parses `markdown`, a whole message, with its pull request links read
    /// as `labels` say.
    pub fn parse_labelled(markdown: &str, labels: Arc<pull_request_links::Labels>) -> Self {
        let scope = Arc::new(pull_request_links::Scope::of(markdown, false));
        Self::parse_scoped(markdown, labels, scope)
    }

    /// Parses `markdown` with its pull request links read as `labels` say,
    /// and its references by number in `scope`, the scope of the message
    /// it is all or the start of.
    pub fn parse_scoped(
        markdown: &str,
        labels: Arc<pull_request_links::Labels>,
        scope: Arc<pull_request_links::Scope>,
    ) -> Self {
        let mut content = Self::new();
        content.state.labels = labels;
        content.state.scope = scope;
        content.push_str(markdown);
        content
    }

    /// Supply the definitions found in other rows before parsing a paged
    /// document. The caller restarts the parse if that set changes.
    pub fn set_reference_definitions(&mut self, definitions: Option<Arc<ReferenceDefinitions>>) {
        self.state.external_references = definitions;
    }

    /// The scope references by number are read in.
    pub fn scope(&self) -> &Arc<pull_request_links::Scope> {
        &self.state.scope
    }

    /// Reads references by number parsed from now on in `scope`.
    pub fn set_scope(&mut self, scope: Arc<pull_request_links::Scope>) {
        self.state.scope = scope;
    }

    /// Reads references by number from now on in the scope of `body`, the
    /// whole message so far, of which this is the parse. Returns whether
    /// what was parsed already reads otherwise in it, as when a message goes
    /// on to name the repository an earlier `#N` was in, so the caller must
    /// parse `body` again.
    pub fn rescope(&mut self, body: &str, growing: bool) -> bool {
        // Appended Markdown delimiters can also turn an earlier number into
        // code or link text. A finished message is always read whole.
        let scoped = std::mem::replace(&mut self.scoped, body.len());
        let scope = if let Some(appended) = body.get(scoped..).filter(|_| growing && scoped != 0) {
            let inside_fence = self.open_fence.clone().is_some_and(|mut fence| {
                !appended.contains(['\r', '\0']) && !fence.advance(appended)
            });
            let has_reference =
                body[pull_request_links::rescan_from(body, scoped)..].contains(['#', '/']);
            let changes_markup = !inside_fence
                && appended.contains(['`', '[', ']', ')', ':', '>', '~'])
                && body.contains("#1")
                && body.contains("#2");
            if !has_reference && !changes_markup {
                return false;
            }
            if inside_fence {
                self.state.scope.extend_open_fence(body)
            } else {
                pull_request_links::Scope::of(body, true)
            }
        } else {
            pull_request_links::Scope::of(body, growing)
        };
        if *self.state.scope == scope {
            return false;
        }
        let previous = std::mem::replace(&mut self.state.scope, Arc::new(scope));
        !self.items.is_empty()
            && pull_request_links::reads_otherwise(
                body,
                &self.state.labels,
                &previous,
                &self.state.scope,
            )
    }

    /// How text parsed from now on reads its pull request links. What was
    /// parsed already keeps its labels; a caller whose labels changed for
    /// what it holds parses it again.
    pub fn set_labels(&mut self, labels: Arc<pull_request_links::Labels>) {
        self.state.labels = labels;
    }

    pub fn labels(&self) -> &Arc<pull_request_links::Labels> {
        &self.state.labels
    }

    /// Append source while retaining completed parsed blocks. The unfinished
    /// block may be reparsed; syntax-free paragraphs and open top-level fences
    /// have specialized append paths. This does not promise linear work for
    /// every growing CommonMark document.
    pub fn push_str(&mut self, markdown: &str) {
        if markdown.is_empty() {
            return;
        }

        self.flat.take();
        let last = self.items.len().saturating_sub(1);

        // A syntax-free single-line paragraph cannot change interpretation
        // while more ordinary text arrives. Delimiters/newlines return to the
        // CommonMark path, including markers split across provider deltas.
        // The word being written can become a bare reference that `linked`
        // turns into a link, so that word is parsed again.
        if self.open_plain
            && markdown.chars().all(plain_character)
            && !may_reference(&self.state.leftover, markdown)
            && matches!(self.items.back().map(Arc::as_ref), Some(Item::Paragraph(_)))
        {
            let suffix = visible_suffix(markdown, &mut self.pending_spaces);
            self.state.leftover.push_str(markdown);
            if !suffix.is_empty() {
                self.unchanged = self.unchanged.min(last);
                if let Some(Item::Paragraph(text)) = self.items.back_mut().map(Arc::make_mut) {
                    text.append_plain(&suffix);
                }
            }
            return;
        }
        self.open_plain = false;

        // Once a top-level fence is open, its body has no Markdown syntax.
        // Append directly until a possible closing line requires the parser.
        if !markdown.contains(['\r', '\0'])
            && let Some(mut fence) = self.open_fence.take()
            && !fence.advance(markdown)
            && let Some(Item::CodeBlock {
                code,
                reader_source,
                source,
                ..
            }) = self.items.back_mut().map(Arc::make_mut)
        {
            self.unchanged = self.unchanged.min(last);
            self.state.leftover.push_str(markdown);
            reader_source.append(code, markdown);
            let mut appended = String::with_capacity(code.len() + markdown.len());
            appended.push_str(code);
            appended.push_str(markdown);
            *code = Arc::from(appended);
            *source = code.clone();
            self.open_fence = Some(fence);
            return;
        }
        self.open_fence = None;
        self.reparse(markdown);
    }

    /// Replaces what was parsed from byte `from` of the source on with
    /// `markdown`, which is cheap when `from` is in the unfinished block the
    /// parser reads again anyway. Returns `false`, changing nothing, when it
    /// is not, and only a whole parse can.
    pub fn replace_from(&mut self, from: usize, markdown: &str) -> bool {
        let Some(keep) = from
            .checked_sub(self.state.leftover_origin)
            .filter(|keep| self.state.leftover.is_char_boundary(*keep))
        else {
            return false;
        };
        self.flat.take();
        self.state.leftover.truncate(keep);
        self.open_plain = false;
        self.open_fence = None;
        self.pending_spaces = 0;
        self.reparse(markdown);
        true
    }

    /// Parses the unfinished block again, with `markdown` after it.
    fn reparse(&mut self, markdown: &str) {
        // Append to last leftover text
        let mut leftover = std::mem::take(&mut self.state.leftover);
        leftover.push_str(markdown);

        let input = if leftover.trim_end().ends_with('|') {
            leftover.trim_end().trim_end_matches('|')
        } else {
            leftover.as_str()
        };

        #[cfg(any(test, feature = "test-support"))]
        {
            self.parsed_bytes += input.len();
            PARSER_WORK_BYTES.with(|bytes| bytes.set(bytes.get() + input.len()));
        }
        // Retain only enough prior parser state to prove a rendered styled
        // prefix after reparsing. Raw-source append alone is insufficient.
        let reparse = self.reparse_items.min(self.items.len());
        let previous_index = self.items.len().saturating_sub(reparse);
        self.unchanged = self.unchanged.min(previous_index);
        let previous = (reparse == 1).then(|| self.items.pop_back()).flatten();
        self.items.truncate(previous_index);
        self.incomplete.retain(|index, _| *index < previous_index);
        let mut table_tail = None;
        let input_origin = self.state.leftover_origin;
        let previous_references = self.state.references.clone();
        self.state
            .pictured
            .retain(|_, shown| shown.at < input_origin);

        // Re-parse the unfinished source, including a table whose next row
        // was not yet recognizable at the preceding publication boundary.
        let mut last_unit_items = 0;
        for (unit, source, references) in parse_with(&mut self.state, input, Some(input_origin)) {
            let start = source.as_ptr().addr() - input.as_ptr().addr();
            if matches!(unit.as_slice(), [Item::Table { .. }]) {
                table_tail = Some((self.items.len(), start));
            } else if table_tail.is_some() {
                let prefix = input[..start].strip_suffix('\n').unwrap_or(&input[..start]);
                let separated = prefix
                    .rsplit('\n')
                    .next()
                    .is_some_and(|line| line.trim().is_empty());
                // A paragraph's linked pictures stand beside or for it.
                let paragraph = unit
                    .iter()
                    .all(|item| matches!(item, Item::Paragraph(_) | Item::Image { .. }));
                if separated || !paragraph {
                    table_tail = None;
                }
            }
            if !references.is_empty() {
                self.incomplete.insert(
                    self.items.len(),
                    Section {
                        items: unit.len(),
                        content: source.to_owned(),
                        references,
                    },
                );
            }
            last_unit_items = unit.len();
            self.items.extend(unit.into_iter().map(Arc::new));
        }

        self.reparse_items = last_unit_items;
        if self.reparse_items == 0 {
            // Definitions and metadata can consume raw source without
            // producing a widget. Keep that tail, but do not remove a prior
            // completed block when the next provider delta arrives.
            self.state.leftover = input.to_owned();
            self.state.leftover_origin = input_origin;
        }
        if let Some((index, start)) = table_tail {
            let count = self.items.len() - index;
            if count > 1 {
                self.state.leftover = input[start..].to_owned();
                self.state.leftover_origin = input_origin + start;
                self.reparse_items = count;
            }
        }
        self.state.leftover.push_str(&leftover[input.len()..]);

        self.open_fence = self.items.back().map(Arc::as_ref).and_then(|item| {
            let Item::CodeBlock { code, .. } = item else {
                return None;
            };
            OpenFence::detect(&self.state.leftover, code)
        });

        let rendered_source = self.state.leftover.trim_end_matches(' ');
        self.pending_spaces = self.state.leftover.len() - rendered_source.len();
        self.open_plain = self
            .state
            .leftover
            .chars()
            .next()
            .is_some_and(char::is_alphabetic)
            && self.state.leftover.chars().all(plain_character)
            && !may_reference(&self.state.leftover, "")
            && matches!(self.items.back().map(Arc::as_ref), Some(Item::Paragraph(text)) if text.is_plain_source(rendered_source));

        // A reference destination/title may grow, disappear, or be shadowed
        // while its definition is unfinished. Keep dependent sections even
        // after their first resolution and update them from exact current
        // definitions, including changes in their number of rendered items.
        let changed = previous_references
            .keys()
            .chain(self.state.references.keys())
            .filter(|label| previous_references.get(*label) != self.state.references.get(*label))
            .cloned()
            .collect::<HashSet<_>>();
        let mut previous_index = previous_index;
        if !changed.is_empty() {
            let old_tail = previous_index;
            let mut sections = std::mem::take(&mut self.incomplete);
            let mut rebuilt = Vector::new();
            let mut old_items = std::mem::take(&mut self.items).into_iter().enumerate();
            while let Some((index, item)) = old_items.next() {
                let section = sections.remove(&index);
                if index < old_tail
                    && section.as_ref().is_some_and(|section| {
                        section
                            .references
                            .iter()
                            .any(|label| changed.contains(label))
                    })
                {
                    let section = section.unwrap();
                    self.unchanged = self.unchanged.min(rebuilt.len());
                    for _ in 1..section.items {
                        old_items.next().expect("complete raw unit items");
                    }
                    #[cfg(any(test, feature = "test-support"))]
                    {
                        self.parsed_bytes += section.content.len();
                        PARSER_WORK_BYTES
                            .with(|bytes| bytes.set(bytes.get() + section.content.len()));
                    }
                    let mut state = State {
                        references: self.state.references.clone(),
                        external_references: self.state.external_references.clone(),
                        labels: self.state.labels.clone(),
                        scope: self.state.scope.clone(),
                        ..State::default()
                    };
                    let before = rebuilt.len();
                    for (unit, source, references) in parse_with(&mut state, &section.content, None)
                    {
                        if !references.is_empty() {
                            self.incomplete.insert(
                                rebuilt.len(),
                                Section {
                                    items: unit.len(),
                                    content: source.to_owned(),
                                    references,
                                },
                            );
                        }
                        rebuilt.extend(unit.into_iter().map(Arc::new));
                    }
                    previous_index = previous_index + rebuilt.len() - before - section.items;
                } else {
                    if let Some(section) = section {
                        self.incomplete.insert(rebuilt.len(), section);
                    }
                    rebuilt.push_back(item);
                }
            }
            self.items = rebuilt;
            let mut images = HashSet::new();
            collect_images(self.iter(), &mut images);
            self.state.images = Arc::new(images);
        }
        if let Some(previous) = previous.as_deref()
            && let Some(current) = self.items.get_mut(previous_index).map(Arc::make_mut)
        {
            match (previous, current) {
                (Item::Paragraph(previous), Item::Paragraph(current)) => {
                    current.record_prefix(previous)
                }
                (Item::Heading(old_level, previous), Item::Heading(level, current))
                    if old_level == level =>
                {
                    current.record_prefix(previous)
                }
                (
                    Item::CodeBlock {
                        language: old_language,
                        code: old,
                        reader_source: previous,
                        ..
                    },
                    Item::CodeBlock {
                        language,
                        code,
                        reader_source,
                        ..
                    },
                ) if old_language == language => {
                    **reader_source = super::reader_source::Source::updated(previous, old, code);
                }
                _ => {}
            }
        }
    }

    /// Release parser-only source after its publication has finished. The
    /// owning normalizer forces a complete restart before another append.
    pub fn discard_continuation(&mut self) {
        self.state.leftover = String::new();
        self.state.references = Arc::default();
        self.state.external_references = None;
        self.state.pictured = HashMap::new();
        self.incomplete = HashMap::new();
        self.open_fence = None;
        self.open_plain = false;
        self.pending_spaces = 0;
        self.reparse_items = 0;
    }

    /// A document can own substantial references or unfinished input without
    /// producing a single rendered item. Cache disposal must account for all
    /// these owners, using constant-time container checks.
    pub fn has_retained_allocations(&self) -> bool {
        !self.items.is_empty()
            || self.flat.get().is_some_and(|items| items.capacity() != 0)
            || self.incomplete.capacity() != 0
            || self.state.leftover.capacity() != 0
            || self.state.references.capacity() != 0
            || self.state.external_references.is_some()
            || self.state.images.capacity() != 0
            || self.state.pictured.capacity() != 0
            || self.open_fence.is_some()
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn watch_disposal(&mut self, sender: std::sync::mpsc::Sender<std::thread::ThreadId>) {
        self.disposal = Some(Arc::new(Disposal(sender)));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn watch_first_raw_spans(
        &mut self,
        disposed: std::sync::mpsc::Sender<(std::thread::ThreadId, usize)>,
    ) -> usize {
        self.flat.take();
        self.unchanged = 0;
        let Some(Item::Paragraph(text)) = self.items.front_mut().map(Arc::make_mut) else {
            panic!("a real paragraph owns the observed raw spans")
        };
        text.watch_raw_spans(disposed);
        text.len()
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn reference_count(&self) -> usize {
        self.state.references.len()
    }

    /// The prefix whose items still belong to the last publication.
    pub fn take_unchanged_prefix(&mut self) -> usize {
        std::mem::replace(&mut self.unchanged, self.items.len())
    }

    /// A presentation owns the same blocks without cloning the live parser's
    /// unfinished source or reference dependencies.
    pub fn presentation(&self) -> Self {
        Self {
            items: self.items.clone(),
            state: State {
                references: self.state.references.clone(),
                images: self.state.images.clone(),
                labels: self.state.labels.clone(),
                scope: self.state.scope.clone(),
                ..State::default()
            },
            #[cfg(any(test, feature = "test-support"))]
            parsed_bytes: self.parsed_bytes,
            #[cfg(any(test, feature = "test-support"))]
            disposal: self.disposal.clone(),
            ..Self::default()
        }
    }

    pub(crate) fn shared_items(&self) -> &Vector<Arc<Item>> {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn iter_from(&self, start: usize) -> impl ExactSizeIterator<Item = &Item> {
        (start..self.len()).map(|index| &*self.items[index])
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = &Item> {
        self.items.iter().map(Arc::as_ref)
    }

    pub fn snapshot_items(&self) -> Items {
        Items(self.items.clone())
    }

    /// Returns the Markdown items, ready to be rendered.
    ///
    /// You can use [`view`] to turn them into an [`Element`].
    pub fn items(&self) -> &[Item] {
        self.flat.get_or_init(|| self.iter().cloned().collect())
    }

    /// Returns the URLs of the Markdown images present in the [`Content`].
    pub fn images(&self) -> &HashSet<Uri> {
        &self.state.images
    }

    /// Each image the [`Content`] shows and how it came to, in reading order.
    /// One shown twice is here twice.
    pub fn pictures(&self) -> Vec<(&Uri, Place)> {
        let mut pictures = Vec::new();
        each_image(self.iter(), &mut |url, place| pictures.push((url, place)));
        pictures
    }
}

/// CommonMark discards ASCII spaces at paragraph EOF. Keep them in raw source
/// and publish them only when a subsequent nonspace makes them interior text.
fn visible_suffix(suffix: &str, pending: &mut usize) -> String {
    let visible = suffix.trim_end_matches(' ');
    if visible.is_empty() {
        *pending += suffix.len();
        return String::new();
    }
    let mut result = String::with_capacity(*pending + visible.len());
    result.extend(std::iter::repeat_n(' ', *pending));
    result.push_str(visible);
    *pending = suffix.len() - visible.len();
    result
}

fn plain_character(ch: char) -> bool {
    ch.is_alphanumeric()
        || matches!(
            ch,
            ' ' | '.' | ',' | ':' | ';' | '?' | '!' | '/' | '(' | ')' | '=' | '+' | '-'
        )
}

/// Whether `appended`, which can finish the last word of `text`, has a word
/// that [`linked`] could turn into a link: one with a position or a scheme, a
/// folder, or an extension.
fn may_reference(text: &str, appended: &str) -> bool {
    let start = text.rfind(' ').map_or(0, |space| space + 1);
    let mut after_dot = false;
    text[start..].chars().chain(appended.chars()).any(|ch| {
        let extension = after_dot && ch.is_ascii_alphabetic();
        after_dot = ch == '.';
        extension || matches!(ch, ':' | '/')
    })
}

/// Only a zero-indented top-level fence is fast-pathed. Nested/indented
/// fences, CRLF and parser-normalized content retain the general parser path.
#[derive(Debug, Clone)]
struct OpenFence {
    marker: u8,
    length: usize,
    leading: usize,
    markers: usize,
    trailing: bool,
    other: bool,
}
impl OpenFence {
    fn detect(source: &str, code: &str) -> Option<Self> {
        let (header, body) = source.split_once('\n')?;
        let marker = *header.as_bytes().first()?;
        if !matches!(marker, b'`' | b'~') || body.contains(['\r', '\0']) || body != code {
            return None;
        }
        let length = header.bytes().take_while(|byte| *byte == marker).count();
        if length < 3 {
            return None;
        }
        let mut fence = Self {
            marker,
            length,
            leading: 0,
            markers: 0,
            trailing: false,
            other: false,
        };
        if fence.advance(body) {
            None
        } else {
            Some(fence)
        }
    }
    /// A possible closing fence delegates the complete block to CommonMark;
    /// otherwise only finite line-prefix state is needed across appends.
    fn advance(&mut self, text: &str) -> bool {
        for byte in text.bytes() {
            if byte == b'\n' {
                if !self.other && self.markers >= self.length {
                    return true;
                }
                self.leading = 0;
                self.markers = 0;
                self.trailing = false;
                self.other = false;
            } else if !self.other {
                if self.markers == 0 && byte == b' ' && self.leading < 3 {
                    self.leading += 1;
                } else if byte == self.marker && !self.trailing {
                    self.markers += 1;
                } else if matches!(byte, b' ' | b'\t') && self.markers > 0 {
                    self.trailing = true;
                } else {
                    self.other = true;
                }
            }
        }
        !self.other && self.markers >= self.length
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! { static ITEM_CLONES: Cell<usize> = const { Cell::new(0) }; }
#[cfg(any(test, feature = "test-support"))]
pub fn cloned_items() -> usize {
    ITEM_CLONES.with(Cell::get)
}

/// A Markdown item.
#[derive(Debug)]
#[cfg_attr(not(any(test, feature = "test-support")), derive(Clone))]
pub enum Item {
    /// A heading.
    Heading(pulldown_cmark::HeadingLevel, Text),
    /// A paragraph.
    Paragraph(Text),
    /// A code block. Highlighting is prepared only by the native renderer.
    CodeBlock {
        /// The language of the code block, if any.
        language: Option<String>,
        /// The raw code of the code block.
        code: Arc<str>,
        /// Immutable display input prepared once with this parser revision.
        source: Arc<str>,
        /// Stable source digest and bounded append proof for nested reader geometry.
        reader_source: Box<super::reader_source::Source>,
    },
    /// A list.
    List {
        /// The first number of the list, if it is ordered.
        start: Option<u64>,
        /// The items of the list.
        bullets: Vec<Bullet>,
    },
    /// An image.
    Image {
        /// The destination URL of the image.
        url: Uri,
        /// The title of the image.
        title: String,
        /// Literal title text prepared alongside the image, never parsed as Markdown.
        title_text: Box<Text>,
        /// The alternative text of the image.
        alt: Box<Text>,
        /// How the answer came to show it.
        place: Place,
    },
    /// A quote.
    Quote(Vec<Item>),
    /// A horizontal separator.
    Rule,
    /// A table.
    Table {
        /// The columns of the table.
        columns: Vec<Column>,
        /// The rows of the table.
        rows: Vec<Row>,
    },
}

/// How an answer came to show an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Place {
    /// It was written as an image, so one that can't be shown says why.
    Written,
    /// The text above links or names its file. Without a picture there,
    /// nothing is added to that text.
    Beneath,
    /// It stands for the link it was written as, which is its title's text.
    /// Without a picture there, that link is shown alone.
    Instead,
}

impl Item {
    pub fn is_image(&self) -> bool {
        matches!(self, Self::Image { .. })
    }

    /// The text drawn above an image, which a reader can select and find:
    /// its title, the link it stands for, or, `together` with other images,
    /// its alternative text. Text above one that is [`Place::Beneath`] it
    /// already says what it is.
    pub fn caption(&self, together: bool) -> Option<&Text> {
        let Self::Image {
            title,
            title_text,
            alt,
            place,
            ..
        } = self
        else {
            return None;
        };
        if !title.is_empty() || *place == Place::Instead {
            return Some(title_text);
        }
        (together && *place == Place::Written && alt.with_str(|alt| !alt.trim().is_empty()))
            .then_some(&**alt)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Clone for Item {
    fn clone(&self) -> Self {
        ITEM_CLONES.with(|count| count.set(count.get() + 1));
        match self {
            Self::Heading(level, text) => Self::Heading(*level, text.clone()),
            Self::Paragraph(text) => Self::Paragraph(text.clone()),
            Self::CodeBlock {
                language,
                code,
                source,
                reader_source,
            } => Self::CodeBlock {
                language: language.clone(),
                code: code.clone(),
                source: source.clone(),
                reader_source: reader_source.clone(),
            },
            Self::List { start, bullets } => Self::List {
                start: *start,
                bullets: bullets.clone(),
            },
            Self::Image {
                url,
                title,
                title_text,
                alt,
                place,
            } => Self::Image {
                url: url.clone(),
                title: title.clone(),
                title_text: title_text.clone(),
                alt: alt.clone(),
                place: *place,
            },
            Self::Quote(items) => Self::Quote(items.clone()),
            Self::Rule => Self::Rule,
            Self::Table { columns, rows } => Self::Table {
                columns: columns.clone(),
                rows: rows.clone(),
            },
        }
    }
}

/// The column of a table.
#[derive(Debug, Clone)]
pub struct Column {
    /// The header of the column.
    pub header: Vec<Item>,
    /// The alignment of the column.
    pub alignment: pulldown_cmark::Alignment,
}

/// The row of a table.
#[derive(Debug, Clone)]
pub struct Row {
    /// The cells of the row.
    pub cells: Vec<Vec<Item>>,
}

#[cfg(any(test, feature = "test-support"))]
thread_local! { static PARSER_WORK_BYTES: Cell<usize> = const { Cell::new(0) }; }
#[cfg(any(test, feature = "test-support"))]
pub fn parser_work_bytes_on_thread() -> usize {
    PARSER_WORK_BYTES.with(Cell::get)
}

#[cfg(any(test, feature = "test-support"))]
thread_local! { static MATERIALIZED_BYTES: Cell<usize> = const { Cell::new(0) }; }
#[cfg(any(test, feature = "test-support"))]
pub fn materialized_bytes() -> usize {
    MATERIALIZED_BYTES.with(Cell::get)
}

/// A bunch of parsed Markdown text.
#[derive(Debug)]
pub struct Text {
    spans: Arc<Spans>,
    plain: OnceLock<Arc<str>>,
    plain_source: OnceLock<Box<super::reader_source::Source>>,
    // Most parsed nodes are never styled. Keep the large Style and empty
    // Arc allocation out of every cold Text (and therefore every Item).
    styled_cache: Mutex<Option<Box<StyledCache>>>,
    lineage: Arc<std::sync::Mutex<StyledLineage>>,
}
impl Clone for Text {
    fn clone(&self) -> Self {
        Self {
            spans: self.spans.clone(),
            plain: self.plain.clone(),
            plain_source: self.plain_source.clone(),
            styled_cache: Mutex::new(self.styled_cache().clone()),
            lineage: self.lineage.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct StyledCache {
    style: Style,
    spans: Arc<[text::Span<'static, Uri>]>,
}

#[derive(Debug, Default)]
struct StyledLineage {
    edges: std::collections::VecDeque<(std::sync::Weak<Spans>, std::sync::Weak<Spans>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Attributes {
    strikethrough: bool,
    strong: bool,
    emphasis: bool,
    code: bool,
}
#[derive(Debug, Clone)]
struct Run {
    end: usize,
    link: Option<Uri>,
    attributes: Attributes,
    /// What this run is of a pull request link shown by its label, or the
    /// formula it is.
    inline: Option<Inline>,
}

/// Runs drawn as something other than their text: the parts of a pull
/// request link that its label replaces the address with (see
/// [`super::pull_request_links`]), and math.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Inline {
    /// The room the link's state glyph is drawn in, when its state is known.
    Glyph(ReferenceState),
    /// The reference and title that stand for the address.
    Label,
    /// A formula, drawn typeset in a box as wide as it is. The run's text is
    /// its TeX on one line, which Find and selection read; see
    /// [`SpanBuffer::push_math`]. The formula itself is the paragraph's
    /// [`Inlines::formulas`] entry for the run, which keeps runs small.
    Math {
        /// What it was written in, which it copies as.
        delimiters: Delimiters,
    },
}

/// The delimiters a formula was written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delimiters {
    /// `$…$`
    Dollar,
    /// `$$…$$`
    Dollars,
    /// `\(…\)`
    Parentheses,
    /// `\[…\]`
    Brackets,
}

impl Delimiters {
    /// The math the parser read as `tex`, which [`super::markdown_source`]
    /// hands over in dollar signs around TeX's own delimiters when they
    /// were written, and the delimiters it was written in.
    fn of(tex: &str, display: bool) -> (Self, Cow<'_, str>) {
        let tex = math_source(tex);
        let (open, close, written, dollars) = if display {
            ("\\[", "\\]", Self::Brackets, Self::Dollars)
        } else {
            ("\\(", "\\)", Self::Parentheses, Self::Dollar)
        };
        let inner = tex
            .strip_prefix(open)
            .and_then(|tex| tex.strip_suffix(close))
            .map(str::to_owned);
        match inner {
            Some(inner) => (written, Cow::Owned(inner)),
            None => (dollars, tex),
        }
    }

    fn open(self) -> &'static str {
        match self {
            Self::Dollar => "$",
            Self::Dollars => "$$",
            Self::Parentheses => "\\(",
            Self::Brackets => "\\[",
        }
    }

    fn close(self) -> &'static str {
        match self {
            Self::Dollar => "$",
            Self::Dollars => "$$",
            Self::Parentheses => "\\)",
            Self::Brackets => "\\]",
        }
    }

    /// `tex` in these delimiters, as it was written.
    fn around(self, tex: &str) -> String {
        format!("{}{tex}{}", self.open(), self.close())
    }
}

/// Where a paragraph's pull request links put their glyphs, and what Copy
/// gives for the text that stands in for their addresses.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Inlines {
    /// The span each glyph is drawn over, in span order.
    pub glyphs: Box<[(usize, ReferenceState)]>,
    /// Shown text that copies as something else, in text order: a label
    /// copies as what the source wrote, its address or its reference, and a
    /// glyph's room as nothing.
    pub(crate) copies: Box<[(Range<usize>, Uri)]>,
    /// The spans of each link and what hovering it opens, in span order.
    pub tips: Box<[(Range<usize>, Arc<pull_request_links::LinkTip>)]>,
    /// The span each formula is drawn over, in span order. A formula copies
    /// as its TeX in the delimiters it was written in.
    pub formulas: Box<[(usize, Arc<math::Formula>)]>,
}

impl Inlines {
    /// What hovering the link drawn by span `index` opens.
    pub fn tip(&self, index: usize) -> Option<&Arc<pull_request_links::LinkTip>> {
        self.tip_span_range(index).map(|(_, tip)| tip)
    }

    /// The full span range and tip of the link drawn by span `index`.
    pub fn tip_span_range(
        &self,
        index: usize,
    ) -> Option<(Range<usize>, &Arc<pull_request_links::LinkTip>)> {
        let at = self.tips.partition_point(|(spans, _)| spans.end <= index);
        self.tips
            .get(at)
            .filter(|(spans, _)| spans.contains(&index))
            .map(|(spans, tip)| (spans.clone(), tip))
    }
    /// `plain[range]` as Copy gives it. A label any part of which is
    /// selected copies whole, as its address, since a part of it names no
    /// pull request.
    pub fn copy(&self, plain: &str, range: Range<usize>) -> String {
        let first = self.copies.partition_point(|(at, _)| at.end <= range.start);
        let mut copied = String::with_capacity(range.len());
        let mut from = range.start;
        for (at, copy) in self.copies[first..]
            .iter()
            .take_while(|(at, _)| at.start < range.end)
        {
            if from < at.start {
                copied.push_str(&plain[from..at.start]);
            }
            copied.push_str(copy);
            from = at.end;
        }
        if from < range.end {
            copied.push_str(&plain[from..range.end]);
        }
        copied
    }
}

#[derive(Debug)]
struct Spans {
    // Keep this growable: syntax-free streaming appends to this buffer.
    text: String,
    runs: Box<[Run]>,
    /// Present when a pull request link is shown by its label.
    inlines: Option<Arc<Inlines>>,
    #[cfg(any(test, feature = "test-support"))]
    disposed: Option<std::sync::mpsc::Sender<(std::thread::ThreadId, usize)>>,
}
impl Clone for Spans {
    fn clone(&self) -> Self {
        Self {
            text: self.text.clone(),
            runs: self.runs.clone(),
            inlines: self.inlines.clone(),
            #[cfg(any(test, feature = "test-support"))]
            disposed: None,
        }
    }
}
impl Spans {
    fn new(spans: Vec<Span>) -> Self {
        let bytes = spans.iter().map(|span| span.text().len()).sum::<usize>();
        let mut runs = Vec::with_capacity(spans.len());
        let mut spans = spans.into_iter();
        let mut text = String::new();
        if let Some(Span::Standard {
            text: first,
            strikethrough,
            link,
            strong,
            emphasis,
            code,
        }) = spans.next()
        {
            text = first;
            text.reserve_exact(bytes - text.len());
            runs.push(Run {
                end: text.len(),
                link,
                attributes: Attributes {
                    strikethrough,
                    strong,
                    emphasis,
                    code,
                },
                inline: None,
            });
        }
        for Span::Standard {
            text: next,
            strikethrough,
            link,
            strong,
            emphasis,
            code,
        } in spans
        {
            text.push_str(&next);
            runs.push(Run {
                end: text.len(),
                link,
                attributes: Attributes {
                    strikethrough,
                    strong,
                    emphasis,
                    code,
                },
                inline: None,
            });
        }
        Self {
            text,
            runs: runs.into_boxed_slice(),
            inlines: None,
            #[cfg(any(test, feature = "test-support"))]
            disposed: None,
        }
    }
    fn len(&self) -> usize {
        self.runs.len()
    }
    fn span(&self, index: usize) -> SpanRef<'_> {
        let start = if index == 0 {
            0
        } else {
            self.runs[index - 1].end
        };
        let run = &self.runs[index];
        let formula = match run.inline {
            Some(Inline::Math { .. }) => self.inlines.as_ref().and_then(|inlines| {
                let at = inlines
                    .formulas
                    .binary_search_by_key(&index, |(span, _)| *span)
                    .ok()?;
                Some(&inlines.formulas[at].1)
            }),
            _ => None,
        };
        SpanRef {
            text: &self.text[start..run.end],
            run,
            formula,
        }
    }
    fn iter(&self) -> impl ExactSizeIterator<Item = SpanRef<'_>> {
        (0..self.runs.len()).map(|index| self.span(index))
    }
}
#[cfg(any(test, feature = "test-support"))]
impl Drop for Spans {
    fn drop(&mut self) {
        let bytes = self.text.len();
        // Observe disposal of the actual text and run owners.
        drop(std::mem::take(&mut self.text));
        drop(std::mem::take(&mut self.runs));
        if let Some(disposed) = self.disposed.take() {
            let _ = disposed.send((std::thread::current().id(), bytes));
        }
    }
}
struct SpanRef<'a> {
    text: &'a str,
    run: &'a Run,
    /// The formula a math run draws.
    formula: Option<&'a Arc<math::Formula>>,
}
impl std::fmt::Debug for SpanRef<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Standard")
            .field("text", &self.text)
            .field("strikethrough", &self.run.attributes.strikethrough)
            .field("link", &self.run.link)
            .field("strong", &self.run.attributes.strong)
            .field("emphasis", &self.run.attributes.emphasis)
            .field("code", &self.run.attributes.code)
            .finish()
    }
}

/// Immutable input for a shared Flow owner. UI-local Text cells never cross
/// this boundary. Capture only existing backing, without plain/style work.
pub struct FlowText {
    spans: Arc<Spans>,
    plain: std::sync::OnceLock<Arc<str>>,
    // Retain every source/cache owner until raw Flow retirement, including
    // already-primed proof state and a cached style captured from the Text.
    captured: Option<Box<FlowCaches>>,
    lineage: Arc<std::sync::Mutex<StyledLineage>>,
}
struct FlowCaches {
    _plain_source: Option<super::reader_source::Source>,
    styled: Option<StyledCache>,
}

impl FlowText {
    pub fn len(&self) -> usize {
        self.spans.text.len()
    }
    pub fn is_empty(&self) -> bool {
        self.spans.text.is_empty()
    }
    pub fn inlines(&self) -> Option<Arc<Inlines>> {
        self.spans.inlines.clone()
    }
    pub fn append_proven(&self, previous: &Self) -> bool {
        append_proven(
            &self.spans,
            &previous.spans,
            &self.lineage,
            &previous.lineage,
        )
    }
    pub fn plain(&self) -> Arc<str> {
        self.plain
            .get_or_init(|| {
                #[cfg(any(test, feature = "test-support"))]
                MATERIALIZED_BYTES.with(|bytes| bytes.set(bytes.get() + self.len()));
                Arc::from(self.spans.text.as_str())
            })
            .clone()
    }
    pub fn spans(&self, style: Style) -> Arc<[text::Span<'static, Uri>]> {
        if let Some(cached) = self
            .captured
            .as_ref()
            .and_then(|capture| capture.styled.as_ref())
            && cached.style == style
        {
            cached.spans.clone()
        } else {
            #[cfg(any(test, feature = "test-support"))]
            MATERIALIZED_BYTES.with(|bytes| bytes.set(bytes.get() + self.len()));
            self.spans.iter().map(|span| span.view(&style)).collect()
        }
    }
}

fn append_proven(
    spans: &Arc<Spans>,
    previous: &Arc<Spans>,
    lineage: &Arc<std::sync::Mutex<StyledLineage>>,
    old_lineage: &Arc<std::sync::Mutex<StyledLineage>>,
) -> bool {
    if Arc::ptr_eq(spans, previous) {
        return true;
    }
    if !Arc::ptr_eq(lineage, old_lineage) {
        return false;
    }
    let mut cursor = Arc::downgrade(previous);
    let target = Arc::downgrade(spans);
    let lineage = lineage.lock().unwrap_or_else(|poison| poison.into_inner());
    for (old, next) in &lineage.edges {
        if !old.ptr_eq(&cursor) {
            continue;
        }
        if next.ptr_eq(&target) {
            return true;
        }
        cursor = next.clone();
    }
    false
}

impl Text {
    fn styled_cache(&self) -> std::sync::MutexGuard<'_, Option<Box<StyledCache>>> {
        self.styled_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Plain literal source; this never interprets Markdown or creates links.
    pub fn literal(text: String) -> Self {
        Self::literal_linked(text, None)
    }
    /// The pictures this paragraph links and what it calls each, and whether
    /// it is nothing but links to pictures, each in words of its own. A path
    /// written out is text the reader may want, so it isn't one of those.
    fn linked_pictures(&self) -> (Vec<(Uri, String)>, bool) {
        let mut links: Vec<(Uri, String)> = Vec::new();
        let mut alone = true;
        let mut continues = false;
        for span in self.spans.iter() {
            let Some(link) = &span.run.link else {
                alone &= !span.text.contains(char::is_alphanumeric);
                continues = false;
                continue;
            };
            match links.last_mut() {
                Some((last, words)) if continues && *last == *link => words.push_str(span.text),
                _ => links.push((link.clone(), span.text.to_owned())),
            }
            continues = true;
        }
        links.retain_mut(|(link, words)| {
            let shown = image_preview::shows_link(link, words);
            alone &= shown && words.as_str() != &**link && !words.trim().is_empty();
            if words.as_str() == &**link {
                *words = image_preview::file_name(link).to_owned();
            }
            shown
        });
        alone &= !links.is_empty();
        (links, alone)
    }
    pub fn literal_linked(text: String, link: Option<Uri>) -> Self {
        Self::new(vec![Span::Standard {
            text,
            strikethrough: false,
            link,
            strong: false,
            emphasis: false,
            code: false,
        }])
    }
    pub fn prepared_plain_proof(&self) -> Option<std::sync::Weak<str>> {
        self.plain.get().map(Arc::downgrade)
    }
    /// Semantic parser output, excluding materialization caches and weak
    /// append-proof lineage. Tests retain every raw span attribute and link.
    #[cfg(any(test, feature = "test-support"))]
    pub fn semantic_spans(&self) -> impl std::fmt::Debug + '_ {
        self.spans.iter().collect::<Vec<_>>()
    }
    fn new(spans: Vec<Span>) -> Self {
        Self::from_spans(Spans::new(spans))
    }

    fn from_spans(spans: Spans) -> Self {
        Self {
            spans: Arc::new(spans),
            plain: OnceLock::new(),
            plain_source: OnceLock::new(),
            styled_cache: Mutex::default(),
            lineage: Default::default(),
        }
    }

    fn is_plain_source(&self, source: &str) -> bool {
        matches!(self.spans.runs.as_ref(), [Run { link: None,
            attributes: Attributes { strikethrough: false, strong: false, emphasis: false, code: false }, .. }]
            if self.spans.text == source)
    }
    fn append_plain(&mut self, suffix: &str) {
        let previous = Arc::downgrade(&self.spans);
        if let Some(source) = self.plain_source.get_mut() {
            source.append(&self.spans.text, suffix);
        }
        let spans = Arc::make_mut(&mut self.spans);
        let [run] = spans.runs.as_mut() else {
            unreachable!("plain append requires one plain span")
        };
        spans.text.push_str(suffix);
        run.end = spans.text.len();
        self.plain.take();
        *self
            .styled_cache
            .get_mut()
            .unwrap_or_else(|error| error.into_inner()) = None;
        self.record_edge(previous);
    }

    fn record_edge(&mut self, previous: std::sync::Weak<Spans>) {
        let mut lineage = self
            .lineage
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if lineage.edges.len() == 256 {
            lineage.edges.pop_front();
        }
        lineage
            .edges
            .push_back((previous, Arc::downgrade(&self.spans)));
    }
    fn record_prefix(&mut self, previous: &Text) {
        if self.spans.len() < previous.spans.len() {
            return;
        }
        if !previous
            .spans
            .iter()
            .zip(self.spans.iter())
            .enumerate()
            .all(|(index, (old, new))| old.prefix_of(&new, index + 1 == previous.spans.len()))
        {
            return;
        }
        self.lineage = previous.lineage.clone();
        self.record_edge(Arc::downgrade(&previous.spans));
    }
    /// Bounded, lineage-only proof for a previously rendered styled prefix.
    /// This never scans text or materializes plain/styled spans. Reparsing
    /// records exact conservative proofs before publication; rewrites and
    /// Markdown reinterpretation establish a new lineage instead.
    #[cfg(any(test, feature = "test-support"))]
    pub fn append_proven(&self, previous: &Text) -> bool {
        append_proven(
            &self.spans,
            &previous.spans,
            &self.lineage,
            &previous.lineage,
        )
    }

    pub fn flow_source(&self) -> FlowText {
        let plain = std::sync::OnceLock::new();
        if let Some(ready) = self.plain.get() {
            let _ = plain.set(ready.clone());
        }
        let source = self
            .plain_source
            .get()
            .map(|source| source.as_ref().clone());
        let styled = self.styled_cache().as_deref().cloned();
        let captured = (source.is_some() || styled.is_some()).then(|| {
            Box::new(FlowCaches {
                _plain_source: source,
                styled,
            })
        });
        FlowText {
            spans: self.spans.clone(),
            plain,
            captured,
            lineage: self.lineage.clone(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn watch_raw_spans(
        &mut self,
        disposed: std::sync::mpsc::Sender<(std::thread::ThreadId, usize)>,
    ) {
        Arc::make_mut(&mut self.spans).disposed = Some(disposed);
    }

    /// Logical text without constructing styled presentation spans. Shared by
    /// the active transcript's selection/find index and bounded visible rows.
    #[cfg(any(test, feature = "test-support"))]
    pub fn plain_ready(&self) -> bool {
        self.plain.get().is_some()
    }
    pub fn plain(&self) -> Arc<str> {
        self.plain
            .get_or_init(|| {
                #[cfg(any(test, feature = "test-support"))]
                MATERIALIZED_BYTES.with(|bytes| bytes.set(bytes.get() + self.len()));
                Arc::from(self.spans.text.as_str())
            })
            .clone()
    }
    pub fn plain_prefixes(&self) -> Arc<Vec<[u8; 32]>> {
        self.plain_source
            .get_or_init(|| Box::new(super::reader_source::Source::new(&self.plain())))
            .prefixes()
    }
    pub fn len(&self) -> usize {
        self.spans.text.len()
    }
    pub fn is_empty(&self) -> bool {
        self.spans.text.is_empty()
    }
    /// `read` of the text, without keeping the copy [`Self::plain`] shares.
    pub fn with_str<R>(&self, read: impl FnOnce(&str) -> R) -> R {
        read(&self.spans.text)
    }

    /// How much room this text wants as a table's cell.
    pub fn measure(&self) -> Measure {
        let mut formulas = self
            .spans
            .inlines
            .iter()
            .flat_map(|inlines| inlines.formulas.iter())
            .peekable();
        Measure::of_spans(
            &self.spans.text,
            self.spans.runs.iter().enumerate().map(|(index, run)| {
                let width = if let Some((_, formula)) = formulas.next_if(|(at, _)| *at == index) {
                    // The table can scroll like a display formula, so give
                    // even inline math the same lower bound on its scale.
                    let advance = formula.advance() * 100.0;
                    TableRun::Inline {
                        advance: advance.ceil() as u32,
                        minimum: (advance * math::DISPLAY_MIN_SCALE).ceil() as u32,
                    }
                } else {
                    let Attributes { code, strong, .. } = run.attributes;
                    TableRun::Text(Face { code, strong })
                };
                (run.end, width)
            }),
        )
    }

    /// Feeds `state` everything this text draws or copies as: its text, how
    /// each run is set and where it links, its pull request labels and its
    /// formulas. Two texts that feed the same draw the same, so a block kept
    /// by this need not be built again when a reparse gives the same text.
    pub fn fingerprint(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        let spans = &*self.spans;
        spans.text.hash(state);
        spans.runs.len().hash(state);
        for run in &spans.runs {
            let Attributes {
                strikethrough,
                strong,
                emphasis,
                code,
            } = run.attributes;
            (run.end, &run.link, strikethrough, strong, emphasis, code).hash(state);
            match run.inline {
                None => 0u8.hash(state),
                Some(Inline::Glyph(glyph)) => (1u8, glyph).hash(state),
                Some(Inline::Label) => 2u8.hash(state),
                Some(Inline::Math { delimiters }) => {
                    (3u8, std::mem::discriminant(&delimiters)).hash(state)
                }
            }
        }
        let Some(inlines) = spans.inlines.as_deref() else {
            return state.write_u8(0);
        };
        let Inlines {
            glyphs,
            copies,
            tips,
            formulas,
        } = inlines;
        state.write_u8(1);
        glyphs.len().hash(state);
        for (span, glyph) in glyphs {
            (span, std::mem::discriminant(glyph)).hash(state);
        }
        copies.hash(state);
        tips.len().hash(state);
        for (spans, tip) in tips {
            (spans, tip.address(), tip.text()).hash(state);
        }
        formulas.len().hash(state);
        for (span, formula) in formulas {
            (span, &formula.source, formula.display).hash(state);
        }
    }

    /// Where this text's pull request links draw their glyphs, and what
    /// their labels copy as; `None` when it shows none.
    pub fn inlines(&self) -> Option<Arc<Inlines>> {
        self.spans.inlines.clone()
    }

    /// The formula this text is when it is display math set apart from the
    /// paragraph it was written in, which is shown as a centered block.
    pub fn display_formula(&self) -> Option<&Arc<math::Formula>> {
        match (&*self.spans.runs, self.spans.inlines.as_deref()) {
            (
                [
                    Run {
                        inline: Some(Inline::Math { .. }),
                        ..
                    },
                ],
                Some(Inlines { formulas, .. }),
            ) => formulas
                .first()
                .map(|(_, formula)| formula)
                .filter(|formula| formula.display),
            _ => None,
        }
    }

    /// Style just a bounded rendered byte range; hidden chunks never populate
    /// the AST's whole-paragraph styled-spans cache.
    #[cfg(any(test, feature = "test-support"))]
    pub fn spans_range(
        &self,
        style: Style,
        range: Range<usize>,
    ) -> Arc<[text::Span<'static, Uri>]> {
        let first = self
            .spans
            .runs
            .partition_point(|run| run.end <= range.start);
        (first..self.spans.len())
            .map(|index| (index, self.spans.span(index)))
            .take_while(|(index, _)| *index == 0 || self.spans.runs[*index - 1].end < range.end)
            .filter_map(|(index, span)| {
                let offset = if index == 0 {
                    0
                } else {
                    self.spans.runs[index - 1].end
                };
                let start = range.start.saturating_sub(offset);
                let end = range.end.saturating_sub(offset).min(span.text.len());
                (start < end).then(|| span.view_part(&style, start..end))
            })
            .collect()
    }

    /// Returns the [`rich_text()`] spans ready to be used for the given style.
    ///
    /// This method performs caching for you. It will only reallocate if the [`Style`]
    /// provided changes.
    pub fn spans(&self, style: Style) -> Arc<[text::Span<'static, Uri>]> {
        let mut cached = self.styled_cache();
        if cached.as_ref().is_none_or(|cached| cached.style != style) {
            #[cfg(any(test, feature = "test-support"))]
            MATERIALIZED_BYTES.with(|bytes| bytes.set(bytes.get() + self.len()));
            *cached = Some(Box::new(StyledCache {
                style,
                spans: self.spans.iter().map(|span| span.view(&style)).collect(),
            }));
        }

        cached
            .as_ref()
            .expect("styled spans installed")
            .spans
            .clone()
    }
}

#[derive(Debug, Clone)]
enum Span {
    Standard {
        text: String,
        strikethrough: bool,
        link: Option<Uri>,
        strong: bool,
        emphasis: bool,
        code: bool,
    },
}

impl Span {
    fn text(&self) -> &str {
        let Self::Standard { text, .. } = self;
        text
    }
}
impl SpanRef<'_> {
    fn prefix_of(&self, new: &Self, last: bool) -> bool {
        self.run.attributes == new.run.attributes
            && self.run.link == new.run.link
            && self.run.inline == new.run.inline
            && if last {
                new.text.starts_with(self.text)
            } else {
                new.text == self.text
            }
    }
    fn view(&self, style: &Style) -> text::Span<'static, Uri> {
        self.view_part(style, 0..self.text.len())
    }
    fn view_part(&self, style: &Style, range: Range<usize>) -> text::Span<'static, Uri> {
        let text = self.text;
        let Attributes {
            strikethrough,
            strong,
            emphasis,
            code,
        } = &self.run.attributes;
        let link = &self.run.link;
        if let Some(formula) = self.formula {
            // The TeX is laid out as a box the formula's width, which the
            // formula is drawn over, and its own glyphs are drawn clear.
            let line = match text::LineHeight::default() {
                text::LineHeight::Relative(line) => line,
                text::LineHeight::Absolute(_) => 1.3,
            };
            let span = span(text[range].to_owned())
                .font(style.font)
                .inline_box(formula.advance())
                .line_height(text::LineHeight::Relative(formula.line_height(line)))
                .color(math::clear(link.as_ref().map(|_| style.link_color)));
            return match link {
                Some(link) => span.link(link.clone()),
                None => span,
            };
        }
        let span = span(text[range].to_owned()).strikethrough(*strikethrough);

        let span = if *code {
            style.inline_code(span)
        } else if *strong || *emphasis {
            span.font(Font {
                weight: if *strong {
                    font::Weight::Bold
                } else {
                    font::Weight::Normal
                },
                style: if *emphasis {
                    font::Style::Italic
                } else {
                    font::Style::Normal
                },
                ..style.font
            })
        } else {
            span.font(style.font)
        };

        if let Some(link) = link.as_ref() {
            span.color(style.link_color).link(link.clone())
        } else {
            span
        }
    }
}

/// The item of a list.
#[derive(Debug, Clone)]
pub enum Bullet {
    /// A simple bullet point.
    Point {
        /// The contents of the bullet point.
        items: Vec<Item>,
    },
    /// A task.
    Task {
        /// The contents of the task.
        items: Vec<Item>,
        /// Whether the task is done or not.
        done: bool,
    },
}

impl Bullet {
    fn items(&self) -> &[Item] {
        match self {
            Bullet::Point { items } | Bullet::Task { items, .. } => items,
        }
    }

    fn push(&mut self, item: Item) {
        let (Bullet::Point { items } | Bullet::Task { items, .. }) = self;

        items.push(item);
    }
}

type ReferenceLabel = UniCase<String>;
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reference {
    origin: usize,
    destination: Uri,
    title: String,
}

/// Definitions from separately rendered rows of one Markdown document.
/// Supply rows in document order so the first definition of a label wins.
#[derive(Debug, Default)]
pub struct ReferenceDefinitions(HashMap<ReferenceLabel, Reference>);

impl ReferenceDefinitions {
    pub fn scan(markdown: &str) -> Self {
        let parser = pulldown_cmark::Parser::new_ext(markdown, markdown_options());
        let mut references = HashMap::new();
        read_definitions(&mut references, parser.reference_definitions(), 0);
        Self(references)
    }

    pub fn extend(&mut self, row: &Self) {
        for (label, reference) in &row.0 {
            self.0
                .entry(label.clone())
                .or_insert_with(|| reference.clone());
        }
    }
}

/// An image already shown.
#[derive(Debug, Clone, Copy)]
struct Pictured {
    /// Where in the source it was first shown.
    at: usize,
    /// Whether a link or a path showed it, rather than an image.
    linked: bool,
}

/// The most pictures an answer shows for its links and paths. The rest stay
/// links, so a list of files doesn't become a wall of pictures.
const MAX_LINKED_PICTURES: usize = 8;

#[derive(Debug, Default, Clone)]
struct State {
    leftover: String,
    leftover_origin: usize,
    references: Arc<HashMap<ReferenceLabel, Reference>>,
    external_references: Option<Arc<ReferenceDefinitions>>,
    images: Arc<HashSet<Uri>>,
    /// The images shown so far, so a later link to one doesn't show it again.
    pictured: HashMap<Uri, Pictured>,
    /// How pull request links read; see [`super::pull_request_links`].
    labels: Arc<pull_request_links::Labels>,
    /// Which repository a reference by number is in.
    scope: Arc<pull_request_links::Scope>,
}

fn markdown_options() -> pulldown_cmark::Options {
    crate::markdown_syntax::TRANSCRIPT_OPTIONS
}

fn read_definitions(
    references: &mut HashMap<ReferenceLabel, Reference>,
    definitions: &pulldown_cmark::RefDefs<'_>,
    origin: usize,
) {
    for (label, definition) in definitions.iter() {
        references
            .entry(UniCase::new(label.to_owned()))
            .or_insert_with(|| Reference {
                origin: origin + definition.span.start,
                destination: Arc::from(definition.dest.as_ref()),
                title: definition.title.as_deref().unwrap_or("").to_owned(),
            });
    }
}

fn reference<'a>(
    external: Option<&'a ReferenceDefinitions>,
    local: &'a HashMap<ReferenceLabel, Reference>,
    label: &ReferenceLabel,
) -> Option<&'a Reference> {
    external
        .and_then(|external| external.0.get(label))
        .or_else(|| local.get(label))
}

/// Whether `item` shows an image, itself or within its quotes, lists or
/// table cells.
pub fn shows_image(item: &Item) -> bool {
    match item {
        Item::Image { .. } => true,
        Item::Quote(items) => items.iter().any(shows_image),
        Item::List { bullets, .. } => bullets
            .iter()
            .any(|bullet| bullet.items().iter().any(shows_image)),
        Item::Table { columns, rows } => {
            columns
                .iter()
                .any(|column| column.header.iter().any(shows_image))
                || rows
                    .iter()
                    .any(|row| row.cells.iter().flatten().any(shows_image))
        }
        _ => false,
    }
}

fn collect_images<'a>(items: impl IntoIterator<Item = &'a Item>, images: &mut HashSet<Uri>) {
    each_image(items, &mut |url, _| {
        images.insert(url.clone());
    });
}

/// Visits the images `items` show, within quotes, lists and tables too, in
/// reading order.
fn each_image<'a>(
    items: impl IntoIterator<Item = &'a Item>,
    visit: &mut dyn FnMut(&'a Uri, Place),
) {
    for item in items {
        match item {
            Item::Image { url, place, .. } => visit(url, *place),
            Item::Quote(items) => each_image(items, visit),
            Item::List { bullets, .. } => {
                for bullet in bullets {
                    each_image(bullet.items(), visit);
                }
            }
            Item::Table { columns, rows } => {
                for column in columns {
                    each_image(&column.header, visit);
                }
                for row in rows {
                    for cell in &row.cells {
                        each_image(cell, visit);
                    }
                }
            }
            _ => {}
        }
    }
}

/// `items`, which start at `at` in the source, with the pictures their
/// paragraphs link shown beneath the text. A paragraph that is nothing but
/// links to pictures gives its place to them, provided each is shown. A
/// picture shown earlier isn't shown again, no more than
/// [`MAX_LINKED_PICTURES`] are, and a table's cells keep to their text.
fn with_linked_pictures(
    state: &mut State,
    items: Vec<Item>,
    at: usize,
    in_table: bool,
) -> Vec<Item> {
    for item in &items {
        if let Item::Image { url, .. } = item {
            state
                .pictured
                .entry(url.clone())
                .or_insert(Pictured { at, linked: false });
        }
    }
    let mut shown = Vec::with_capacity(items.len());
    for item in items {
        let (links, alone) = match &item {
            Item::Paragraph(text) if !in_table => text.linked_pictures(),
            _ => (Vec::new(), false),
        };
        if links.is_empty() {
            shown.push(item);
            continue;
        }
        let count = links.len();
        let already = state.pictured.values().filter(|shown| shown.linked).count();
        let mut left = MAX_LINKED_PICTURES.saturating_sub(already);
        let pictures: Vec<_> = links
            .into_iter()
            .filter(|(url, _)| {
                if left == 0 || state.pictured.contains_key(url) {
                    return false;
                }
                left -= 1;
                state
                    .pictured
                    .insert(url.clone(), Pictured { at, linked: true });
                true
            })
            .collect();
        let place = if alone && pictures.len() == count {
            Place::Instead
        } else {
            shown.push(item);
            Place::Beneath
        };
        for (url, name) in pictures {
            Arc::make_mut(&mut state.images).insert(url.clone());
            let title_text = match place {
                Place::Instead => Text::literal_linked(name.clone(), Some(url.clone())),
                Place::Written | Place::Beneath => Text::literal(String::new()),
            };
            shown.push(Item::Image {
                url,
                title: String::new(),
                title_text: Box::new(title_text),
                alt: Box::new(Text::literal(name)),
                place,
            });
        }
    }
    shown
}

/// Parser-local text and ranges. Text fragments enter their final backing
/// directly; publication never builds and then rejoins owned span Strings.
#[derive(Default)]
struct SpanBuffer {
    text: String,
    runs: Vec<Run>,
    /// The formulas of the math runs, in order.
    formulas: Vec<Arc<math::Formula>>,
    labels: Arc<pull_request_links::Labels>,
    scope: Arc<pull_request_links::Scope>,
}

impl SpanBuffer {
    fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    fn push(
        &mut self,
        text: pulldown_cmark::CowStr<'_>,
        attributes: Attributes,
        link: Option<Uri>,
    ) {
        if self.text.is_empty() {
            self.text = text.into_string();
        } else {
            self.text.push_str(&text);
        }
        self.runs.push(Run {
            end: self.text.len(),
            link,
            attributes,
            inline: None,
        });
    }

    /// `formula`, written in `delimiters`, as a run of its TeX on one line.
    fn push_math(
        &mut self,
        formula: Arc<math::Formula>,
        delimiters: Delimiters,
        attributes: Attributes,
        link: Option<Uri>,
    ) {
        self.text
            .extend(formula.source.trim().chars().map(|character| {
                if character.is_whitespace() {
                    ' '
                } else {
                    character
                }
            }));
        self.runs.push(Run {
            end: self.text.len(),
            link,
            attributes: Attributes {
                strikethrough: false,
                code: false,
                ..attributes
            },
            inline: Some(Inline::Math { delimiters }),
        });
        self.formulas.push(formula);
    }

    fn clear(&mut self) {
        self.text.clear();
        self.runs.clear();
        self.formulas.clear();
    }

    /// Drops the white space ending the text so far, such as the line break
    /// before display math, which ends the paragraph there.
    fn trim_end(&mut self) {
        let kept = self.text.trim_end().len();
        self.text.truncate(kept);
        let mut start = 0;
        self.runs.retain_mut(|run| {
            run.end = run.end.min(kept);
            let empty = run.end == start && run.inline.is_none();
            start = run.end;
            !empty
        });
    }

    /// Whether the text so far is nothing but white space.
    fn is_blank(&self) -> bool {
        self.text.trim().is_empty() && self.runs.iter().all(|run| run.inline.is_none())
    }

    fn finish(&mut self, linkify: bool) -> Text {
        let text = mem::take(&mut self.text);
        let mut runs = mem::take(&mut self.runs);
        let formulas = mem::take(&mut self.formulas);
        if linkify {
            // Match the existing bare-reference rule: only adjacent unlinked,
            // non-code fragments in the same style can form one reference.
            runs.dedup_by(|next, previous| {
                if next.link.is_none()
                    && previous.link.is_none()
                    && next.inline.is_none()
                    && previous.inline.is_none()
                    && !next.attributes.code
                    && next.attributes == previous.attributes
                {
                    previous.end = next.end;
                    true
                } else {
                    false
                }
            });
            let mut start = 0;
            let first_split = runs.iter_mut().enumerate().find_map(|(index, run)| {
                let fragment = &text[start..run.end];
                start = run.end;
                if run.link.is_none() && run.attributes.code {
                    run.link = destination(fragment, true);
                    None
                } else if run.link.is_none()
                    && run.inline.is_none()
                    && references(fragment).next().is_some()
                {
                    Some(index)
                } else {
                    None
                }
            });
            if let Some(first_split) = first_split {
                let mut linked = Vec::with_capacity(runs.len());
                linked.extend(runs.drain(..first_split));
                let mut start = linked.last().map_or(0, |run| run.end);
                for mut run in runs {
                    let end = run.end;
                    let fragment = &text[start..end];
                    if run.link.is_none() && run.attributes.code {
                        run.link = destination(fragment, true);
                        linked.push(run);
                    } else if run.link.is_none() && run.inline.is_none() {
                        let mut copied = 0;
                        for (from, to, destination) in references(fragment) {
                            if copied < from {
                                linked.push(Run {
                                    end: start + from,
                                    link: None,
                                    attributes: run.attributes,
                                    inline: None,
                                });
                            }
                            linked.push(Run {
                                end: start + to,
                                link: Some(destination),
                                attributes: run.attributes,
                                inline: None,
                            });
                            copied = to;
                        }
                        if copied == 0 || copied < fragment.len() {
                            linked.push(Run {
                                end,
                                link: None,
                                attributes: run.attributes,
                                inline: None,
                            });
                        }
                    } else {
                        linked.push(run);
                    }
                    start = end;
                }
                runs = linked;
            }
        }
        let (text, runs, inlines) = if linkify {
            labelled(text, runs, &self.labels, &self.scope)
        } else {
            (text, runs, None)
        };
        let inlines = with_formulas(&runs, formulas, inlines);
        Text::from_spans(Spans {
            text,
            runs: runs.into_boxed_slice(),
            inlines,
            #[cfg(any(test, feature = "test-support"))]
            disposed: None,
        })
    }
}

/// A paragraph's pull request and issue links, and its references to known
/// pull requests and issues, as their labels show them.
///
/// A link whose text is its own address, which is how a bare address, an
/// autolink and `[address](address)` all arrive, is shown by its pull
/// request's or issue's glyph and label instead. A link with words of its own
/// keeps them and gains the glyph before them, which says what it opens and
/// in what state without rewording the author's sentence. An address set in
/// code is the author's literal text and stays as written.
///
/// A reference such as `#20` in plain text, outside code and links, is shown
/// by the same glyph and label, linked to the pull request, once the labels
/// know it, and copies as the reference the author wrote.
///
/// Either one named again straight after, as in `#20 (https://…/pull/20)`,
/// is one label that copies as both.
fn labelled(
    text: String,
    runs: Vec<Run>,
    labels: &pull_request_links::Labels,
    scope: &pull_request_links::Scope,
) -> (String, Vec<Run>, Option<Arc<Inlines>>) {
    let plain = |run: &Run| run.link.is_none() && !run.attributes.code && run.inline.is_none();
    // A reference is only ever to a pull request the labels know, so a
    // paragraph with a `#` but no known number is left as it is.
    let known_reference = |start: usize, run: &Run| {
        pull_request_links::references(&text, start..run.end)
            .any(|(_, reference)| labels.resolve(&reference, scope).is_some())
    };
    let mut start = 0;
    // A link's own words need not name the pull request it opens, so its
    // destination is what is looked at.
    let relabels = runs.iter().any(|run| {
        let from = mem::replace(&mut start, run.end);
        (!run.attributes.code
            && run
                .link
                .as_deref()
                .and_then(|destination| labels.link(destination))
                .is_some())
            || (plain(run) && text[from..run.end].contains('#') && known_reference(from, run))
    });
    if !relabels {
        return (text, runs, None);
    }
    let mut shown = Relabelled {
        text: String::with_capacity(text.len()),
        runs: Vec::with_capacity(runs.len() + 2),
        glyphs: Vec::new(),
        copies: Vec::new(),
        tips: Vec::new(),
    };
    // Where a second naming of `key`, styled as the label ending at `at`,
    // ends when it is in brackets straight after.
    let echoed = |at: usize, key: &crate::github_identity::PullRequestKey, style: Attributes| {
        let run_at = |at: usize| {
            let index = runs.partition_point(|run| run.end <= at);
            let start = index.checked_sub(1).map_or(0, |before| runs[before].end);
            runs.get(index).map(|run| (start, run))
        };
        // The brackets are the sentence's own plain text.
        let apart = |from: usize, to: usize| {
            run_at(from)
                .is_some_and(|(_, run)| plain(run) && run.attributes == style && run.end >= to)
        };
        let target = |target: usize| {
            let target = at + target;
            let (start, run) = run_at(target)?;
            if run.attributes != style {
                return None;
            }
            let (other, length) = if plain(run) {
                // The first reference from here is this one or none is: the
                // rest of a long run is not read again for each reference.
                let (range, reference) =
                    pull_request_links::references(&text, target..run.end).next()?;
                if range.start != target {
                    return None;
                }
                (labels.resolve(&reference, scope)?.0, range.len())
            } else {
                let destination = run.link.as_deref()?;
                let shown = &text[start..run.end];
                if start != target
                    || shown.trim_end_matches('/') != destination.trim_end_matches('/')
                {
                    return None;
                }
                (labels.link(destination)?.0, shown.len())
            };
            pull_request_links::same(key, &other).then_some(length)
        };
        let (target, end) = pull_request_links::echo(&text[at..], &[' '], target)?;
        (apart(at, at + target) && apart(at + end - 1, at + end)).then_some(at + end)
    };
    let mut start = 0;
    let mut index = 0;
    while index < runs.len() {
        let run = &runs[index];
        // Already shown, as part of the label before it.
        if run.end <= start {
            index += 1;
            continue;
        }
        if plain(run) {
            let mut from = start;
            for (range, reference) in pull_request_links::references(&text, start..run.end) {
                if range.start < from {
                    continue;
                }
                let Some((key, address)) = labels.resolve(&reference, scope) else {
                    continue;
                };
                if from < range.start {
                    shown.push(&text[from..range.start], run);
                }
                // An address after a number nothing here knows says more
                // than the number does, so both show.
                let end = labels
                    .knows(&key)
                    .then(|| echoed(range.end, &key, run.attributes))
                    .flatten()
                    .unwrap_or(range.end);
                let copy = Uri::from(&text[range.start..end]);
                let label = labels.reference_label(&key, &text[range]);
                let tip = labels.link_tip(key, &label, &address);
                shown.label(&label, tip, address, run.attributes, copy);
                from = end;
            }
            if from < run.end || from == start {
                shown.push(&text[from..run.end], run);
            }
            start = run.end.max(from);
            index += 1;
            continue;
        }
        // The link's runs: one per style its words change through.
        let last = index
            + runs[index + 1..]
                .iter()
                .take_while(|next| next.link.is_some() && next.link == run.link)
                .count();
        // A link set wholly in code is the author's literal text.
        let key = run
            .link
            .as_deref()
            .filter(|_| runs[index..=last].iter().any(|run| !run.attributes.code))
            .and_then(|destination| labels.link(destination));
        let Some((key, kind)) = key else {
            shown.push(&text[start..run.end], run);
            start = run.end;
            index += 1;
            continue;
        };
        let mut end = runs[last].end;
        let destination = run.link.clone().expect("a pull request or issue link");
        let label = labels.label(&key, kind);
        if text[start..end].trim_end_matches('/') == destination.trim_end_matches('/') {
            let copy = match echoed(end, &key, run.attributes) {
                Some(echo) => {
                    let copy = format!("{destination}{}", &text[end..echo]);
                    end = echo;
                    Uri::from(copy.as_str())
                }
                None => destination.clone(),
            };
            let tip = labels.link_tip(key, &label, &destination);
            shown.label(&label, tip, destination, run.attributes, copy);
        } else {
            let first = shown.runs.len();
            let glyph_start = shown.text.len();
            shown.glyph(&label, &destination, run.attributes);
            shown
                .copies
                .push((glyph_start..shown.text.len(), Uri::from("")));
            for run in &runs[index..=last] {
                shown.push(&text[start..run.end], run);
                start = run.end;
            }
            shown.tips.push((
                first..shown.runs.len(),
                labels.link_tip(key, &label, &destination),
            ));
        }
        start = end;
        index = last + 1;
    }
    let inlines = Inlines {
        glyphs: shown.glyphs.into_boxed_slice(),
        copies: shown.copies.into_boxed_slice(),
        tips: shown.tips.into_boxed_slice(),
        formulas: Box::default(),
    };
    (shown.text, shown.runs, Some(Arc::new(inlines)))
}

/// `inlines` with where `runs` draw `formulas`, one for each math run in
/// order, and their TeX copying as it was written, in its delimiters.
fn with_formulas(
    runs: &[Run],
    formulas: Vec<Arc<math::Formula>>,
    inlines: Option<Arc<Inlines>>,
) -> Option<Arc<Inlines>> {
    if formulas.is_empty() {
        return inlines;
    }
    let mut formulas = formulas.into_iter();
    let mut placed = Vec::with_capacity(formulas.len());
    let mut copies = Vec::with_capacity(formulas.len());
    let mut start = 0;
    for (index, run) in runs.iter().enumerate() {
        let from = mem::replace(&mut start, run.end);
        let Some(Inline::Math { delimiters }) = run.inline else {
            continue;
        };
        let Some(formula) = formulas.next() else {
            break;
        };
        copies.push((from..run.end, Uri::from(delimiters.around(&formula.source))));
        placed.push((index, formula));
    }
    let inlines = inlines.map(Arc::unwrap_or_clone).unwrap_or_default();
    let mut merged = inlines.copies.into_vec();
    merged.extend(copies);
    merged.sort_by_key(|(range, _)| range.start);
    Some(Arc::new(Inlines {
        copies: merged.into_boxed_slice(),
        formulas: placed.into_boxed_slice(),
        ..inlines
    }))
}

/// A paragraph's text and runs as [`labelled`] shows them, with where its
/// glyphs go, what its labels copy as and what hovering them says.
struct Relabelled {
    text: String,
    runs: Vec<Run>,
    glyphs: Vec<(usize, ReferenceState)>,
    copies: Vec<(Range<usize>, Uri)>,
    tips: Vec<(Range<usize>, Arc<pull_request_links::LinkTip>)>,
}

impl Relabelled {
    /// `text` as written, in `run`'s style and link.
    fn push(&mut self, text: &str, run: &Run) {
        self.text.push_str(text);
        self.runs.push(Run {
            end: self.text.len(),
            ..run.clone()
        });
    }

    /// The room for `label`'s state glyph, linked to `destination`. A pull
    /// request whose state is unknown has no glyph: a neutral one would look
    /// like a state of its own.
    fn glyph(
        &mut self,
        label: &pull_request_links::Label,
        destination: &Uri,
        attributes: Attributes,
    ) {
        let Some(state) = label.glyph else {
            return;
        };
        self.text.push_str(pull_request_links::GLYPH_SPACE);
        self.glyphs.push((self.runs.len(), state));
        self.runs.push(Run {
            end: self.text.len(),
            link: Some(destination.clone()),
            // The glyph takes the link's color, not its words' decoration.
            attributes: Attributes {
                strikethrough: false,
                code: false,
                ..attributes
            },
            inline: Some(Inline::Glyph(state)),
        });
    }

    /// `label`'s glyph and text in place of what the source wrote, linked to
    /// `destination`, copying as `copy`, opening `tip` on hover.
    fn label(
        &mut self,
        label: &pull_request_links::Label,
        tip: Arc<pull_request_links::LinkTip>,
        destination: Uri,
        attributes: Attributes,
        copy: Uri,
    ) {
        let first = self.runs.len();
        let start = self.text.len();
        self.glyph(label, &destination, attributes);
        self.text.push_str(&label.text);
        self.runs.push(Run {
            end: self.text.len(),
            link: Some(destination.clone()),
            attributes,
            inline: Some(Inline::Label),
        });
        self.copies.push((start..self.text.len(), copy));
        self.tips.push((first..self.runs.len(), tip));
    }
}

/// How deep lists and quotes nest before what is inside is shown as it was
/// typed. Drawing, measuring and dropping an item recurse into what it holds,
/// and a message can nest as deep as it is long.
const MAX_NESTING: usize = 32;

fn parse_with<'a>(
    mut state: impl BorrowMut<State> + 'a,
    markdown: &'a str,
    origin: Option<usize>,
) -> impl Iterator<Item = (Vec<Item>, &'a str, HashSet<ReferenceLabel>)> + 'a {
    enum Scope {
        List(List),
        Quote(Vec<Item>),
        Table {
            alignment: Vec<pulldown_cmark::Alignment>,
            columns: Vec<Column>,
            rows: Vec<Row>,
            current: Vec<Item>,
        },
    }

    struct List {
        start: Option<u64>,
        bullets: Vec<Bullet>,
    }

    let reference_labels = Rc::new(RefCell::new(HashSet::new()));

    let mut spans = SpanBuffer {
        labels: state.borrow().labels.clone(),
        scope: state.borrow().scope.clone(),
        ..SpanBuffer::default()
    };
    let mut code = String::new();
    let mut code_language = None;
    let mut strong = false;
    let mut emphasis = false;
    let mut strikethrough = false;
    let mut metadata = false;
    let mut code_block = false;
    let mut link = None;
    let mut image = None;
    let mut stack = Vec::new();
    // Display math was just set apart from its paragraph, whose text resumes
    // after it on a line of its own.
    let mut after_display = false;
    // A list item or quote has drawn nothing on its first line yet. A break
    // there, such as a `<br>` opening the item, would leave the bullet or the
    // quote bar beside an empty line, so it is dropped.
    let mut opening_line = false;
    // How many blocks and spans are open within a list or quote past
    // `MAX_NESTING`, which was shown whole when it opened.
    let mut past_nesting = 0usize;

    let inherited: Arc<HashMap<ReferenceLabel, Reference>> = match origin {
        Some(origin) => Arc::new(
            state
                .borrow()
                .references
                .iter()
                .filter(|(_, reference)| reference.origin < origin)
                .map(|(label, reference)| (label.clone(), reference.clone()))
                .collect(),
        ),
        None => state.borrow().references.clone(),
    };
    let external = state.borrow().external_references.clone();
    let parser =
        pulldown_cmark::Parser::new_with_broken_link_callback(markdown, markdown_options(), {
            let references = inherited.clone();
            let reference_labels = reference_labels.clone();
            let external = external.clone();

            Some(move |broken_link: pulldown_cmark::BrokenLink<'_>| {
                let label = UniCase::new(broken_link.reference.into_string());
                RefCell::borrow_mut(&reference_labels).insert(label.clone());
                reference(external.as_deref(), &references, &label).map(|reference| {
                    (
                        pulldown_cmark::CowStr::from(reference.destination.to_string()),
                        pulldown_cmark::CowStr::from(reference.title.clone()),
                    )
                })
            })
        });

    if let Some(origin) = origin {
        let mut references = inherited.as_ref().clone();
        read_definitions(&mut references, parser.reference_definitions(), origin);
        state.borrow_mut().references = Arc::new(references);
    }
    let references = state.borrow().references.clone();

    let produced_references = reference_labels.clone();
    let inline_items = Rc::new(RefCell::new(Vec::new()));
    let produce_batch = Rc::new(
        move |state: &mut State, stack: &mut Vec<Scope>, items: Vec<Item>, source: Range<usize>| {
            if items.is_empty() {
                return None;
            }
            let in_table = matches!(stack.last(), Some(Scope::Table { .. }));
            let items = with_linked_pictures(
                state,
                items,
                origin.unwrap_or_default() + source.start,
                in_table,
            );
            if let Some(scope) = stack.last_mut() {
                for item in items {
                    match &mut *scope {
                        Scope::List(list) => {
                            list.bullets.last_mut().expect("item context").push(item)
                        }
                        Scope::Quote(items) => items.push(item),
                        Scope::Table { current, .. } => current.push(item),
                    }
                }
                None
            } else {
                state.leftover = markdown[source.start..].to_owned();
                if let Some(origin) = origin {
                    state.leftover_origin = origin + source.start;
                }
                Some((
                    items,
                    &markdown[source.start..source.end],
                    produced_references.take(),
                ))
            }
        },
    );
    let produce = {
        let inline_items = inline_items.clone();
        let produce_batch = produce_batch.clone();
        move |state: &mut State, stack: &mut Vec<Scope>, item: Item, source: Range<usize>| {
            let mut items = inline_items.take();
            items.push(item);
            produce_batch(state, stack, items, source)
        }
    };
    let flush_inline = {
        let inline_items = inline_items.clone();
        let produce_batch = produce_batch.clone();
        move |state: &mut State, stack: &mut Vec<Scope>, source: Range<usize>| {
            produce_batch(state, stack, inline_items.take(), source)
        }
    };
    let mut inline_heading = None;

    let parser = parser.into_offset_iter();

    parser.filter_map(move |(event, source)| {
        if past_nesting > 0 {
            match event {
                pulldown_cmark::Event::Start(_) => past_nesting += 1,
                pulldown_cmark::Event::End(_) => past_nesting -= 1,
                _ => {}
            }
            return None;
        }
        if stack.len() >= MAX_NESTING
            && matches!(
                event,
                pulldown_cmark::Event::Start(
                    pulldown_cmark::Tag::List(_) | pulldown_cmark::Tag::BlockQuote(_)
                )
            )
        {
            past_nesting = 1;
            opening_line = false;
            if !spans.is_empty() {
                let _ = produce(
                    state.borrow_mut(),
                    &mut stack,
                    Item::Paragraph(spans.finish(true)),
                    source.clone(),
                );
            }
            let typed = math_source(markdown[source.clone()].trim_end()).into_owned();
            return produce(
                state.borrow_mut(),
                &mut stack,
                Item::Paragraph(Text::literal(typed)),
                source,
            );
        }
        // Anything else drawn or opened on the first line, or the end of the
        // item, quote or paragraph, leaves no empty line to avoid.
        if !matches!(
            event,
            pulldown_cmark::Event::Start(
                pulldown_cmark::Tag::Item
                    | pulldown_cmark::Tag::BlockQuote(_)
                    | pulldown_cmark::Tag::Paragraph
            ) | pulldown_cmark::Event::TaskListMarker(_)
                | pulldown_cmark::Event::Text(_)
                | pulldown_cmark::Event::InlineHtml(_)
                | pulldown_cmark::Event::SoftBreak
                | pulldown_cmark::Event::HardBreak
        ) {
            opening_line = false;
        }
        match event {
            pulldown_cmark::Event::Start(tag) => match tag {
                pulldown_cmark::Tag::Heading { level, .. } if !metadata => {
                    inline_heading = Some(level);
                    None
                }
                pulldown_cmark::Tag::Paragraph if !metadata => {
                    inline_heading = None;
                    after_display = false;
                    None
                }
                pulldown_cmark::Tag::Strong if !metadata => {
                    strong = true;
                    None
                }
                pulldown_cmark::Tag::Emphasis if !metadata => {
                    emphasis = true;
                    None
                }
                pulldown_cmark::Tag::Strikethrough if !metadata => {
                    strikethrough = true;
                    None
                }
                pulldown_cmark::Tag::Link { dest_url, id, .. } if !metadata => {
                    let definition = if id.is_empty() {
                        None
                    } else {
                        let label = UniCase::new(id.into_string());
                        RefCell::borrow_mut(&reference_labels).insert(label.clone());
                        reference(external.as_deref(), &references, &label)
                    };
                    link = Some(definition.map_or_else(
                        || Arc::from(dest_url.as_ref()),
                        |reference| reference.destination.clone(),
                    ));
                    None
                }
                pulldown_cmark::Tag::Image {
                    dest_url,
                    title,
                    id,
                    ..
                } if !metadata => {
                    // Only the space between two images isn't text to draw,
                    // so images written on one line go together.
                    if spans.is_blank()
                        && matches!(
                            RefCell::borrow(&inline_items).last(),
                            Some(Item::Image { .. })
                        )
                    {
                        spans.clear();
                    }
                    if !spans.is_empty() {
                        let text = spans.finish(true);
                        RefCell::borrow_mut(&inline_items).push(match inline_heading {
                            Some(level) => Item::Heading(level, text),
                            None => Item::Paragraph(text),
                        });
                    }
                    let definition = if id.is_empty() {
                        None
                    } else {
                        let label = UniCase::new(id.into_string());
                        RefCell::borrow_mut(&reference_labels).insert(label.clone());
                        reference(external.as_deref(), &references, &label)
                    };
                    image = Some(definition.map_or_else(
                        || (Arc::from(dest_url.as_ref()), title.into_string()),
                        |reference| (reference.destination.clone(), reference.title.clone()),
                    ));
                    None
                }
                pulldown_cmark::Tag::List(first_item) if !metadata => {
                    // Blocks already set apart from a paragraph, such as display
                    // math, belong before the new scope, not in it.
                    let prev = if spans.is_empty() {
                        flush_inline(state.borrow_mut(), &mut stack, source)
                    } else {
                        produce(
                            state.borrow_mut(),
                            &mut stack,
                            Item::Paragraph(spans.finish(true)),
                            source,
                        )
                    };

                    stack.push(Scope::List(List {
                        start: first_item,
                        bullets: Vec::new(),
                    }));

                    prev
                }
                pulldown_cmark::Tag::Item => {
                    after_display = false;
                    opening_line = true;
                    if let Some(Scope::List(list)) = stack.last_mut() {
                        list.bullets.push(Bullet::Point { items: Vec::new() });
                    }

                    None
                }
                pulldown_cmark::Tag::BlockQuote(_kind) if !metadata => {
                    // Blocks already set apart from a paragraph, such as display
                    // math, belong before the new scope, not in it.
                    let prev = if spans.is_empty() {
                        flush_inline(state.borrow_mut(), &mut stack, source)
                    } else {
                        produce(
                            state.borrow_mut(),
                            &mut stack,
                            Item::Paragraph(spans.finish(true)),
                            source,
                        )
                    };

                    stack.push(Scope::Quote(Vec::new()));
                    opening_line = true;

                    prev
                }
                pulldown_cmark::Tag::CodeBlock(pulldown_cmark::CodeBlockKind::Fenced(language))
                    if !metadata =>
                {
                    code_block = true;
                    code_language = (!language.is_empty()).then(|| language.into_string());

                    if spans.is_empty() {
                        None
                    } else {
                        produce(
                            state.borrow_mut(),
                            &mut stack,
                            Item::Paragraph(spans.finish(true)),
                            source,
                        )
                    }
                }
                pulldown_cmark::Tag::MetadataBlock(_) => {
                    metadata = true;
                    None
                }
                pulldown_cmark::Tag::Table(alignment) => {
                    stack.push(Scope::Table {
                        columns: Vec::with_capacity(alignment.len()),
                        alignment,
                        current: Vec::new(),
                        rows: Vec::new(),
                    });

                    None
                }
                pulldown_cmark::Tag::TableHead => {
                    strong = true;
                    None
                }
                pulldown_cmark::Tag::TableRow => {
                    let Scope::Table { rows, .. } = stack.last_mut()? else {
                        return None;
                    };

                    rows.push(Row { cells: Vec::new() });
                    None
                }
                _ => None,
            },
            pulldown_cmark::Event::End(tag) => match tag {
                pulldown_cmark::TagEnd::Heading(level) if !metadata => {
                    inline_heading = None;
                    if spans.is_empty() {
                        flush_inline(state.borrow_mut(), &mut stack, source)
                    } else {
                        produce(
                            state.borrow_mut(),
                            &mut stack,
                            Item::Heading(level, spans.finish(true)),
                            source,
                        )
                    }
                }
                pulldown_cmark::TagEnd::Strong if !metadata => {
                    strong = false;
                    None
                }
                pulldown_cmark::TagEnd::Emphasis if !metadata => {
                    emphasis = false;
                    None
                }
                pulldown_cmark::TagEnd::Strikethrough if !metadata => {
                    strikethrough = false;
                    None
                }
                pulldown_cmark::TagEnd::Link if !metadata => {
                    link = None;
                    None
                }
                pulldown_cmark::TagEnd::Paragraph if !metadata => {
                    if spans.is_empty() {
                        flush_inline(state.borrow_mut(), &mut stack, source)
                    } else {
                        produce(
                            state.borrow_mut(),
                            &mut stack,
                            Item::Paragraph(spans.finish(true)),
                            source,
                        )
                    }
                }
                pulldown_cmark::TagEnd::Item if !metadata => {
                    if spans.is_empty() {
                        flush_inline(state.borrow_mut(), &mut stack, source)
                    } else {
                        produce(
                            state.borrow_mut(),
                            &mut stack,
                            Item::Paragraph(spans.finish(true)),
                            source,
                        )
                    }
                }
                pulldown_cmark::TagEnd::List(_) if !metadata => {
                    let scope = stack.pop()?;

                    let Scope::List(list) = scope else {
                        return None;
                    };

                    produce(
                        state.borrow_mut(),
                        &mut stack,
                        Item::List {
                            start: list.start,
                            bullets: list.bullets,
                        },
                        source,
                    )
                }
                pulldown_cmark::TagEnd::BlockQuote(_kind) if !metadata => {
                    let scope = stack.pop()?;

                    let Scope::Quote(quote) = scope else {
                        return None;
                    };

                    produce(state.borrow_mut(), &mut stack, Item::Quote(quote), source)
                }
                pulldown_cmark::TagEnd::Image if !metadata => {
                    let (url, title) = image.take()?;
                    let alt = spans.finish(false);

                    let state = state.borrow_mut();
                    Arc::make_mut(&mut state.images).insert(url.clone());

                    let title_text = Text::new(vec![Span::Standard {
                        text: title.clone(),
                        strikethrough: false,
                        link: None,
                        strong: false,
                        emphasis: false,
                        code: false,
                    }]);
                    RefCell::borrow_mut(&inline_items).push(Item::Image {
                        url,
                        title,
                        title_text: Box::new(title_text),
                        alt: Box::new(alt),
                        place: Place::Written,
                    });
                    None
                }
                pulldown_cmark::TagEnd::CodeBlock if !metadata => {
                    code_block = false;

                    let display: Arc<str> = Arc::from(mem::take(&mut code));
                    produce(
                        state.borrow_mut(),
                        &mut stack,
                        Item::CodeBlock {
                            language: code_language.take(),
                            source: display.clone(),
                            reader_source: Box::new(super::reader_source::Source::new(&display)),
                            code: display,
                        },
                        source,
                    )
                }
                pulldown_cmark::TagEnd::MetadataBlock(_) => {
                    metadata = false;
                    None
                }
                pulldown_cmark::TagEnd::Table => {
                    let scope = stack.pop()?;

                    let Scope::Table { columns, rows, .. } = scope else {
                        return None;
                    };

                    produce(
                        state.borrow_mut(),
                        &mut stack,
                        Item::Table { columns, rows },
                        source,
                    )
                }
                pulldown_cmark::TagEnd::TableHead => {
                    strong = false;
                    None
                }
                pulldown_cmark::TagEnd::TableCell => {
                    if !spans.is_empty() {
                        let _ = produce(
                            state.borrow_mut(),
                            &mut stack,
                            Item::Paragraph(spans.finish(true)),
                            source.clone(),
                        );
                    }

                    let _ = flush_inline(state.borrow_mut(), &mut stack, source.clone());

                    let Scope::Table {
                        alignment,
                        columns,
                        rows,
                        current,
                    } = stack.last_mut()?
                    else {
                        return None;
                    };

                    if columns.len() < alignment.len() {
                        columns.push(Column {
                            header: std::mem::take(current),
                            alignment: alignment[columns.len()],
                        });
                    } else {
                        rows.last_mut()
                            .expect("table row")
                            .cells
                            .push(std::mem::take(current));
                    }

                    None
                }
                _ => None,
            },
            pulldown_cmark::Event::Text(text) if !metadata => {
                if code_block {
                    code.push_str(&text);
                    return None;
                }
                let text = if after_display && spans.is_empty() {
                    let rest = text.trim_start();
                    if rest.is_empty() {
                        return None;
                    }
                    pulldown_cmark::CowStr::from(rest.to_owned())
                } else if opening_line && spans.is_empty() {
                    // A `<br>` opening the line reaches here as its newline entity.
                    let rest = text.trim_start_matches('\n');
                    if rest.is_empty() {
                        return None;
                    }
                    pulldown_cmark::CowStr::from(rest.to_owned())
                } else {
                    text
                };
                after_display = false;
                opening_line = false;
                spans.push(
                    text,
                    Attributes {
                        strong,
                        emphasis,
                        strikethrough,
                        code: false,
                    },
                    link.clone(),
                );
                None
            }
            pulldown_cmark::Event::Code(code) if !metadata => {
                after_display = false;
                spans.push(
                    code,
                    Attributes {
                        strong,
                        emphasis,
                        strikethrough,
                        code: true,
                    },
                    link.clone(),
                );
                None
            }
            // An HTML break (including its newline entity spelling) already
            // advanced the line. The source newline adds no visible space.
            pulldown_cmark::Event::SoftBreak | pulldown_cmark::Event::HardBreak
                if (after_display || opening_line) && spans.is_empty() =>
            {
                None
            }
            pulldown_cmark::Event::InlineMath(tex) if !metadata => {
                after_display = false;
                let attributes = Attributes {
                    strong,
                    emphasis,
                    strikethrough,
                    code: false,
                };
                let (delimiters, tex) = Delimiters::of(&tex, false);
                // A closing dollar sign straight before a digit is a price, as
                // in "from $5 to $10" written "$5-$10" (Pandoc's rule), and one
                // straight before a name is a shell variable, as in
                // "$PATH:$HOME". Prefer a shell expansion before a brace
                // or parenthesis, except for a single-letter function
                // followed by its argument, as in "$f$(x)".
                let not_math = delimiters == Delimiters::Dollar
                    && markdown[source.end..]
                        .chars()
                        .next()
                        .is_some_and(|next| match next {
                            '{' | '_' => true,
                            '(' => {
                                !(tex.starts_with(char::is_alphabetic)
                                    && tex.chars().nth(1).is_none())
                            }
                            _ => next.is_alphanumeric(),
                        });
                // Alt text is plain text.
                if not_math || image.is_some() {
                    spans.push(delimiters.around(&tex).into(), attributes, link.clone());
                } else {
                    push_formula(
                        &mut spans,
                        &tex,
                        false,
                        delimiters,
                        attributes,
                        link.clone(),
                    );
                }
                None
            }
            pulldown_cmark::Event::DisplayMath(tex) if !metadata => {
                after_display = false;
                let attributes = Attributes {
                    strong,
                    emphasis,
                    strikethrough,
                    code: false,
                };
                let (delimiters, tex) = Delimiters::of(&tex, true);
                if image.is_some() {
                    spans.push(delimiters.around(&tex).into(), attributes, link.clone());
                    return None;
                }
                // A heading, a table cell or a link has no room for a block of its
                // own, so the formula stays in its line there, in text style.
                let in_line = inline_heading.is_some()
                    || link.is_some()
                    || matches!(stack.last(), Some(Scope::Table { .. }));
                if in_line {
                    push_formula(
                        &mut spans,
                        &tex,
                        false,
                        delimiters,
                        attributes,
                        link.clone(),
                    );
                    return None;
                }
                let Some(formula) = math::typeset(&tex, true) else {
                    push_formula(&mut spans, &tex, true, delimiters, attributes, None);
                    return None;
                };
                // Display math is a block of its own, wherever in a paragraph
                // it was written: the text before it ends there, and the text
                // after it follows below.
                if spans.is_blank() {
                    spans.clear();
                } else {
                    spans.trim_end();
                    let text = spans.finish(true);
                    RefCell::borrow_mut(&inline_items).push(Item::Paragraph(text));
                }
                spans.push_math(formula, delimiters, attributes, None);
                let text = spans.finish(true);
                RefCell::borrow_mut(&inline_items).push(Item::Paragraph(text));
                after_display = true;
                None
            }
            pulldown_cmark::Event::SoftBreak if !metadata && !spans.text.ends_with('\n') => {
                spans.push(
                    " ".into(),
                    Attributes {
                        strong,
                        emphasis,
                        strikethrough,
                        code: false,
                    },
                    link.clone(),
                );
                None
            }
            pulldown_cmark::Event::HardBreak if !metadata => {
                spans.push(
                    "\n".into(),
                    Attributes {
                        strong,
                        emphasis,
                        strikethrough,
                        code: false,
                    },
                    link.clone(),
                );
                None
            }
            pulldown_cmark::Event::InlineHtml(h) if !metadata && h.eq_ignore_ascii_case("<br>") => {
                if opening_line && spans.is_empty() {
                    return None;
                }
                spans.push(
                    "\n".into(),
                    Attributes {
                        strong,
                        emphasis,
                        strikethrough,
                        code: false,
                    },
                    link.clone(),
                );
                None
            }
            pulldown_cmark::Event::Rule => {
                produce(state.borrow_mut(), &mut stack, Item::Rule, source)
            }
            pulldown_cmark::Event::TaskListMarker(done) => {
                if let Some(Scope::List(list)) = stack.last_mut()
                    && let Some(item) = list.bullets.last_mut()
                    && let Bullet::Point { items } = item
                {
                    *item = Bullet::Task {
                        items: std::mem::take(items),
                        done,
                    };
                }

                None
            }
            _ => None,
        }
    })
}

/// `tex`, written in `delimiters`, typeset in display or text style, or its
/// source in its delimiters set as code when it cannot be typeset.
fn push_formula(
    spans: &mut SpanBuffer,
    tex: &str,
    display: bool,
    delimiters: Delimiters,
    attributes: Attributes,
    link: Option<Uri>,
) {
    match math::typeset(tex, display) {
        Some(formula) => spans.push_math(formula, delimiters, attributes, link),
        None => {
            spans.push(
                delimiters.around(tex).into(),
                Attributes {
                    code: true,
                    ..attributes
                },
                link,
            );
        }
    }
}

/// `tex` as it was written, from source as [`super::markdown_source`] hands
/// it over: with the line ends of display math it put on one line back,
/// and without the backslash it escapes each `<` outside code with, which
/// math, read verbatim, would otherwise keep.
fn math_source(tex: &str) -> Cow<'_, str> {
    use super::markdown_source::{CRLF, LINE};
    let tex = unescaped(tex);
    if !tex.contains([LINE, CRLF]) {
        return tex;
    }
    let mut lines = String::with_capacity(tex.len() + 4);
    for character in tex.chars() {
        match character {
            LINE => lines.push('\n'),
            CRLF => lines.push_str("\r\n"),
            _ => lines.push(character),
        }
    }
    Cow::Owned(lines)
}

/// `tex` without the backslash the rewrite escapes each `<` with.
///
/// The rewrite leaves a `<` after an odd run of backslashes: one it escaped
/// had an even run, and one already escaped an odd run. TeX has no `\<`, so
/// the odd run is taken to be the rewrite's.
fn unescaped(tex: &str) -> Cow<'_, str> {
    if !tex.contains("\\<") {
        return Cow::Borrowed(tex);
    }
    let mut out = String::with_capacity(tex.len());
    let mut backslashes = 0;
    for character in tex.chars() {
        if character == '<' && backslashes % 2 == 1 {
            out.pop();
        }
        backslashes = if character == '\\' {
            backslashes + 1
        } else {
            0
        };
        out.push(character);
    }
    Cow::Owned(out)
}

/// A paragraph's spans with its bare web addresses and file positions made
/// into links.
///
/// Agents write `https://example.com/docs` and `src/app.rs:42` in prose far
/// more often than they write Markdown links, and a reader expects both to
/// open, as a terminal would. Only plain text is read: code spans and text
/// already inside a link keep what the author wrote. The text itself is never
/// changed, so selection, Find and Copy see exactly the answer.
///
/// The parser can hand over one run of text as several pieces, so neighbours
/// set in the same style are joined first: an address cut in two would
/// otherwise link neither half.
#[cfg(test)]
fn linked(spans: impl Iterator<Item = Span>) -> Vec<Span> {
    let mut joined: Vec<Span> = Vec::new();
    for span in spans {
        if let (
            Some(Span::Standard {
                text: previous,
                strikethrough: a,
                link: None,
                strong: b,
                emphasis: c,
                code: false,
            }),
            Span::Standard {
                text,
                strikethrough: d,
                link: None,
                strong: e,
                emphasis: f,
                code: false,
            },
        ) = (joined.last_mut(), &span)
            && (*a, *b, *c) == (*d, *e, *f)
        {
            previous.push_str(text);
            continue;
        }
        joined.push(span);
    }
    let mut out = Vec::with_capacity(joined.len());
    for mut span in joined {
        // Agents set positions in code (`src/lib.rs:12`) as often as in
        // prose; a code span that is exactly one keeps its face and opens.
        if let Span::Standard {
            text,
            link: link @ None,
            code: true,
            ..
        } = &mut span
        {
            *link = destination(text, true);
            out.push(span);
            continue;
        }
        let Span::Standard {
            text,
            strikethrough,
            link: None,
            strong,
            emphasis,
            code: false,
        } = span
        else {
            out.push(span);
            continue;
        };
        let piece = |text: &str, link: Option<Uri>| Span::Standard {
            text: text.to_owned(),
            strikethrough,
            link,
            strong,
            emphasis,
            code: false,
        };
        let mut copied = 0;
        for (start, end, destination) in references(&text) {
            if copied < start {
                out.push(piece(&text[copied..start], None));
            }
            out.push(piece(&text[start..end], Some(destination)));
            copied = end;
        }
        match copied {
            0 => out.push(piece(&text, None)),
            copied if copied < text.len() => out.push(piece(&text[copied..], None)),
            _ => {}
        }
    }
    out
}

/// Where in `text` a bare reference sits, and what it opens.
fn references(text: &str) -> impl Iterator<Item = (usize, usize, Uri)> + '_ {
    text.split_inclusive(char::is_whitespace)
        .scan(0, |offset, word| {
            let start = *offset;
            *offset += word.len();
            Some((start, word.trim_end()))
        })
        .filter_map(|(start, word)| {
            // Brackets and quotes around a reference are the sentence's, as
            // is the punctuation after it, except a closing bracket that
            // the reference itself opened, as in a wiki address.
            let inner = word.trim_start_matches(['(', '[', '{', '<', '"', '\'', '`', '*', '_']);
            let start = start + word.len() - inner.len();
            let mut end = inner.len();
            while let Some(last) = inner[..end].chars().next_back() {
                let unbalanced = |open: char, close: char| {
                    last == close
                        && inner[..end].matches(close).count() > inner[..end].matches(open).count()
                };
                if matches!(
                    last,
                    '.' | ',' | ';' | ':' | '!' | '?' | '"' | '\'' | '>' | '`' | '*' | '_'
                ) || unbalanced('(', ')')
                    || unbalanced('[', ']')
                    || unbalanced('{', '}')
                {
                    end -= last.len_utf8();
                } else {
                    break;
                }
            }
            let reference = &inner[..end];
            destination(reference, false).map(|destination| (start, start + end, destination))
        })
}

/// Dotfiles common enough to link by name in a code span, where `.items` and
/// `.env` as often read a field.
const KNOWN_DOTFILES: [&str; 17] = [
    ".dockerignore",
    ".editorconfig",
    ".env.example",
    ".env.local",
    ".eslintignore",
    ".eslintrc.json",
    ".gitattributes",
    ".gitignore",
    ".gitmodules",
    ".mailmap",
    ".npmrc",
    ".nvmrc",
    ".prettierignore",
    ".prettierrc",
    ".prettierrc.json",
    ".python-version",
    ".travis.yml",
];

/// Extensions a file name in a code span, with no directory or line, is
/// taken to have. Without a directory, `config.toml` names a file while
/// `self.state` and `runtime.session` read a field, so only extensions that
/// name a kind of file count; a file at a line, or in a directory, needs no
/// list.
const FILE_EXTENSIONS: [&str; 64] = [
    "html", "htm", "xhtml", "pdf", "svg", "png", "jpg", "jpeg", "gif", "webp", "avif", "ico",
    "bmp", "mp4", "webm", "mov", "mp3", "wav", "ogg", "csv", "tsv", "txt", "log", "md", "mdx",
    "rst", "json", "jsonl", "toml", "yaml", "yml", "xml", "ini", "lock", "rs", "ts", "tsx", "js",
    "jsx", "mjs", "cjs", "py", "ipynb", "go", "java", "kt", "swift", "rb", "php", "c", "h", "cpp",
    "hpp", "cs", "css", "scss", "sh", "bash", "fish", "sql", "zip", "gz", "tar", "patch",
];

/// [`FILE_EXTENSIONS`] of documents, which nothing but a file is named with: a
/// bare name with one of these is a file in prose too, as in "Wrote
/// report.html".
const DOCUMENT_EXTENSIONS: [&str; 15] = [
    "html", "htm", "pdf", "svg", "png", "jpg", "jpeg", "gif", "webp", "csv", "tsv", "txt", "md",
    "mdx", "ipynb",
];

/// Packages whose modules are named like files, as in `ruamel.yaml`,
/// `django.utils.html` and `java.util.zip`.
const PACKAGES: [&str; 6] = ["django", "java", "javax", "kotlin", "lxml", "ruamel"];

/// Projects named like a script, where they are written in lowercase.
const SCRIPT_PROJECTS: [&str; 22] = [
    "alpine", "backbone", "chart", "d3", "day", "discord", "ember", "express", "knockout",
    "moment", "next", "node", "nuxt", "p5", "pdf", "react", "require", "socket", "solid", "three",
    "video", "vue",
];

/// [`FILE_EXTENSIONS`] that also end a member access or a project's name, as
/// in `console.log`, `response.json`, `mutex.lock`, `mock.patch` and
/// `Next.js`. A bare name with one of these reads as a file only with a
/// hyphen in its stem, which no identifier has, as a [`KNOWN_FILE_NAMES`]
/// entry, or, for a script, with a lowercase stem that names none of
/// [`SCRIPT_PROJECTS`].
const MEMBER_EXTENSIONS: [&str; 8] = ["log", "json", "lock", "patch", "js", "ts", "c", "h"];

/// Bare file names common enough to link despite a [`MEMBER_EXTENSIONS`]
/// extension.
const KNOWN_FILE_NAMES: [&str; 31] = [
    "package.json",
    "package-lock.json",
    "tsconfig.json",
    "jsconfig.json",
    "composer.json",
    "deno.json",
    "manifest.json",
    "Cargo.lock",
    "Gemfile.lock",
    "composer.lock",
    "flake.lock",
    "poetry.lock",
    "yarn.lock",
    "uv.lock",
    "bun.lock",
    "angular.json",
    "app.json",
    "config.json",
    "output.json",
    "settings.json",
    "build.log",
    "debug.log",
    "error.log",
    "output.log",
    "common.h",
    "config.h",
    "main.c",
    "main.h",
    "types.h",
    "utils.c",
    "utils.h",
];

/// What a bare reference opens: a web address, or a file.
///
/// A file needs a name that reads as one: an alphanumeric extension that
/// starts with a letter, a dotfile, or a conventional extensionless name in a
/// directory, such as `docker/Dockerfile`. It also needs one of:
/// - a line or a range of them, as in `src/lib.rs:12-18` or
///   `src/lib.rs#L12`, so a time such as `12:30`, `issue:42`, and an image tag
///   such as `bitnami/redis:7` stay text;
/// - a directory, as in `docs/report.html` or `/tmp/out.pdf`, so `and/or`
///   and `I/O` stay text. A first directory that reads as a host, such as
///   `localhost` or `docs.rs`, a web route, as in `/api/users.json`, and in
///   prose two projects, as in `React/Next.js`, stay text;
/// - in a code span, a [`FILE_EXTENSIONS`] extension, as in `index.html`, but
///   see [`MEMBER_EXTENSIONS`]; or a conventional name, as in `Makefile` or
///   `.gitignore`;
/// - in prose, a [`DOCUMENT_EXTENSIONS`] extension. Other bare names stay
///   text there, since `Node.js` names a project as often as a file.
///
/// An import alias, as in `@/components/Button.vue` or `$lib/foo.ts`, is no
/// path at all.
fn destination(reference: &str, code: bool) -> Option<Uri> {
    // A code span holding a command (`cargo test src/a.rs:3`) is not a link.
    if reference.is_empty() || reference.contains(char::is_whitespace) {
        return None;
    }
    let lower = reference.get(..8).unwrap_or(reference).to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let url = url::Url::parse(reference).ok()?;
        return url
            .host_str()
            .is_some_and(|host| !host.is_empty())
            .then(|| Arc::from(reference));
    }
    if lower.starts_with("file:///") {
        return url::Url::parse(reference)
            .is_ok_and(|url| url.path() != "/")
            .then(|| Arc::from(reference));
    }
    if reference.contains("://") {
        return None;
    }
    let (path, position) = written_position(reference);
    // `api.example.com:5432` and `ghcr.io/org/app:2` name a host's port or an
    // image's tag, not a line of a file.
    if path.starts_with(['@', '$']) || names_host(path) {
        return None;
    }
    if path.contains(':')
        || path.contains([
            '?', '#', '(', ')', '[', ']', '{', '}', '<', '>', '"', '\'', '`', ',', '=', '|', '*',
        ])
    {
        return None;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let extension = file_extension(name);
    let file = EXTENSIONLESS_FILES.contains(&name) || extension.is_some();
    let directory = !name.is_empty()
        && path.split_once('/').is_some_and(|(first, rest)| {
            // `localhost/index.html` and `docs.rs/serde/struct.X.html` name a
            // page on a host; no project directory is named like one.
            let host = first.eq_ignore_ascii_case("localhost")
                || (first.contains('.') && !first.starts_with('.'));
            // Prose joins two names with a slash, as in `React/Next.js`,
            // `TypeScript/Node.js` or `Java/ASP.NET`; `Models/User.cs` is a
            // folder's file.
            let capitalized = |name: &str| name.starts_with(|ch: char| ch.is_ascii_uppercase());
            let project = match extension {
                Some((stem, extension)) => {
                    !FILE_EXTENSIONS.contains(&extension)
                        || (matches!(extension, "js" | "py") && capitalized(stem))
                }
                None => !EXTENSIONLESS_FILES.contains(&name),
            };
            let pairing = !code
                && position.is_none()
                && !rest.contains('/')
                && capitalized(first)
                && first.chars().all(|ch| ch.is_ascii_alphabetic())
                && project;
            let route = first.is_empty() && rest.starts_with("api/");
            !host && !pairing && !route
        });
    // A capitalized extension is an exported name, as in Go's `template.HTML`.
    let named = !path.contains('/')
        && extension.is_some_and(|(stem, extension)| {
            let root = stem.split('.').next().unwrap_or(stem);
            let member = MEMBER_EXTENSIONS.contains(&extension)
                && !stem.contains('-')
                && !KNOWN_FILE_NAMES.contains(&name)
                && !(matches!(extension, "js" | "ts")
                    && stem.starts_with(|ch: char| ch.is_ascii_lowercase())
                    && !SCRIPT_PROJECTS.contains(&stem));
            let known = if code {
                FILE_EXTENSIONS.contains(&extension) && !member
            } else {
                DOCUMENT_EXTENSIONS.contains(&extension) && !stem.contains('@')
            };
            stem.starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_')
                && stem.contains(|ch: char| ch.is_ascii_alphanumeric())
                && known
                && !PACKAGES.contains(&root)
        });
    let conventional =
        code && (EXTENSIONLESS_FILES.contains(&path) || KNOWN_DOTFILES.contains(&path));
    (conventional || file && (position.is_some() || directory || named))
        .then(|| Arc::from(reference))
}

#[cfg(test)]
mod tests;

#[test]
fn completed_source_discards_parser_scratch_without_discarding_rendered_content() {
    let mut content = Content::parse(&format!(
        "![alt](https://example.test/image.png)\n\n{}",
        "word ".repeat(16000)
    ));
    let before = format!("{:?}", content.items());
    let images = content.images().clone();
    assert!(content.state.leftover.capacity() > 64000);
    content.discard_continuation();
    assert_eq!(content.state.leftover.capacity(), 0);
    assert!(content.incomplete.is_empty());
    assert_eq!(format!("{:?}", content.items()), before);
    assert_eq!(content.images(), &images);
}

/// What the application's heap census of parsed prose counts, which the
/// private representation here would otherwise hide from it.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod census {
    use super::{Content, Run, Text};

    /// How many items `content`'s storage has room for.
    pub fn item_capacity(content: &Content) -> usize {
        content.items.len()
    }

    /// How many spans `text` holds, and how many runs store them.
    pub fn spans(text: &Text) -> (usize, usize) {
        (text.spans.len(), text.spans.runs.len())
    }

    /// The size of one stored run.
    pub const RUN_SIZE: usize = std::mem::size_of::<Run>();

    /// Whether `copy` shares `original`'s parsed spans rather than holding
    /// its own, and has not been styled.
    pub fn shares_cold_spans(original: &Text, copy: &Text) -> bool {
        std::sync::Arc::ptr_eq(&original.spans, &copy.spans) && copy.styled_cache().is_none()
    }
}

#[cfg(test)]
mod storage_cost;
