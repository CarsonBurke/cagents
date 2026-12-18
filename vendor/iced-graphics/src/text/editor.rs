//! Draw and edit text.
use crate::core::text::editor::{
    self, Action, Cursor, Direction, Edit, Motion, Position, Selection,
};
use crate::core::text::highlighter::{self, Highlighter};
use crate::core::text::{LineHeight, Wrapping};
use crate::core::{Font, Pixels, Point, Rectangle, Size};
use crate::text;

use cosmic_text::Edit as _;

use std::borrow::Cow;
use std::fmt;
use std::sync::{self, Arc, RwLock};

/// A multi-line text editor.
#[derive(Debug, PartialEq)]
pub struct Editor(Option<Arc<Internal>>);

struct Internal {
    editor: cosmic_text::Editor<'static>,
    selection: RwLock<Option<Selection>>,
    font: Font,
    bounds: Size,
    topmost_line_changed: Option<usize>,
    version: text::Version,
    /// cagents: the texts laid out as atomic boxes; see
    /// `Editor::set_inline_boxes`.
    inline_tokens: editor::InlineTokens,
    /// Whether every line must take the tokens again, because they changed
    /// or the lines' attributes were replaced.
    inline_stale: bool,
    /// Whether any line may hold a box, which tokens that no longer apply
    /// must clear.
    inline_applied: bool,
    /// cagents: per-line text last attributed for `inline_tokens`, indexed by
    /// buffer line index. `None` means the line has not been attributed yet
    /// for the current token set or was edited/shifted since.
    inline_line_cache: Vec<Option<String>>,
    /// cagents: how many lines `apply_inline_boxes` searched for tokens.
    #[cfg(test)]
    inline_searches: u64,
}

impl Internal {
    /// cagents: gives the lines about to be shaped their boxes: every line
    /// once the tokens change, else only changed or newly visible lines in
    /// and around the viewport. Unchanged lines keep their cached attributes
    /// without searching their text again; a line out of view keeps what it
    /// had until it is scrolled to. Returns whether any line took new
    /// attributes.
    fn apply_inline_boxes(&mut self) -> bool {
        if self.inline_tokens.is_empty() && !self.inline_applied {
            self.inline_stale = false;
            self.inline_line_cache.clear();
            return false;
        }
        let all = std::mem::take(&mut self.inline_stale);
        let defaults = text::to_attributes(self.font);
        let tokens = self.inline_tokens.clone();
        let boxed = defaults.clone().color(cosmic_text::Color::rgba(0, 0, 0, 0));
        // Each occurrence carries its own metadata, because the list merges
        // equal neighbours: two tokens with nothing between them would
        // otherwise be one span and one box.
        let list_for = |line: &str| {
            let mut list = cosmic_text::AttrsList::new(&defaults);
            let mut occurrences: Vec<(usize, &str, f32)> = tokens
                .iter()
                .filter(|(token, _)| !token.is_empty())
                .flat_map(|(token, width)| {
                    line.match_indices(token.as_str())
                        .map(move |(start, found)| (start, found, *width))
                })
                .collect();
            occurrences.sort_unstable_by_key(|(start, ..)| *start);
            for (occurrence, (start, found, width)) in occurrences.into_iter().enumerate() {
                list.add_span(
                    start..start + found.len(),
                    &boxed.clone().metadata(occurrence + 1).inline_box(width),
                );
            }
            list
        };
        let buffer = buffer_mut_from_editor(&mut self.editor);
        let line_count = buffer.lines.len();
        let mut changed = false;
        if all {
            self.inline_line_cache.clear();
            self.inline_line_cache.resize(line_count, None);
            for (index, line) in buffer.lines.iter_mut().enumerate() {
                #[cfg(test)]
                {
                    self.inline_searches += 1;
                }
                let list = list_for(line.text());
                changed |= line.set_attrs_list(list);
                if !self.inline_tokens.is_empty() {
                    self.inline_line_cache[index] = Some(line.text().to_owned());
                }
            }
        } else {
            self.inline_line_cache.resize(line_count, None);
            let metrics = buffer.metrics();
            let line_height = metrics.line_height;
            let (above, below) = buffer.overscan();
            let height = buffer.size().1.unwrap_or(f32::INFINITY);
            let scroll = buffer.scroll();
            // The lines the overscan above draws, then the viewport and the
            // overscan below, counting a line not laid out as one line.
            let first = scroll
                .line
                .saturating_sub((above / line_height).ceil() as usize + 1);
            let mut reach = -scroll.vertical - (scroll.line - first) as f32 * line_height;
            for (index, line) in buffer.lines.iter_mut().enumerate().skip(first) {
                if reach > height + below + line_height {
                    break;
                }
                if self.inline_line_cache[index].as_deref() != Some(line.text()) {
                    #[cfg(test)]
                    {
                        self.inline_searches += 1;
                    }
                    let list = list_for(line.text());
                    changed |= line.set_attrs_list(list);
                    self.inline_line_cache[index] = Some(line.text().to_owned());
                }
                reach += line.layout_opt().map_or(line_height, |layout| {
                    layout
                        .iter()
                        .map(|layout| layout.line_height_opt.unwrap_or(line_height))
                        .sum()
                });
            }
        }
        self.inline_applied = !self.inline_tokens.is_empty();
        if !self.inline_applied {
            self.inline_line_cache.clear();
        }
        changed
    }

    fn edit(
        &mut self,
        font_system: &mut cosmic_text::FontSystem,
        edit: Edit,
        record: bool,
    ) -> Vec<editor::EditChange> {
        let editor = &mut self.editor;
        let lines_before = buffer_from_editor(editor).lines.len();
        let selection_before = editor.selection_bounds();
        let single_line_before = selection_before
            .is_none_or(|(start, end)| start.line == end.line);
        let topmost_line_before_edit = selection_before
            .map(|(start, _)| start)
            .unwrap_or_else(|| editor.cursor())
            .line;

        if record {
            editor.start_change();
        }
        let action = match edit {
            Edit::Insert(character) => {
                Some(cosmic_text::Action::Insert(character))
            }
            Edit::Paste(text) => {
                editor.insert_string(&text, None);
                None
            }
            Edit::Indent => Some(cosmic_text::Action::Indent),
            Edit::Unindent => Some(cosmic_text::Action::Unindent),
            Edit::Enter => Some(cosmic_text::Action::Enter),
            Edit::Backspace => Some(cosmic_text::Action::Backspace),
            Edit::Delete => Some(cosmic_text::Action::Delete),
        };
        if let Some(action) = action {
            editor.action(font_system, action);
        }

        let cursor = editor.cursor();
        let selection_start = editor
            .selection_bounds()
            .map(|(start, _)| start)
            .unwrap_or(cursor);

        let changed_line = selection_start.line.min(topmost_line_before_edit);
        // Layout consumes the marker. More edits can arrive before it does.
        self.topmost_line_changed = Some(
            changed_line.min(self.topmost_line_changed.unwrap_or(changed_line)),
        );
        let lines_after = buffer_from_editor(editor).lines.len();
        if single_line_before
            && lines_before == lines_after
            && changed_line == cursor.line
        {
            if let Some(slot) = self.inline_line_cache.get_mut(changed_line) {
                *slot = None;
            }
        } else {
            self.inline_line_cache.truncate(changed_line);
        }

        if !record {
            return Vec::new();
        }
        editor
            .finish_change()
            .expect("a native edit started recording")
            .items
            .into_iter()
            .map(|item| editor::EditChange {
                start: Position {
                    line: item.start.line,
                    column: item.start.index,
                },
                text: item.text,
                breaks: item.breaks,
                insert: item.insert,
            })
            .collect()
    }
}

impl Editor {
    /// Creates a new empty [`Editor`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the buffer of the [`Editor`].
    pub fn buffer(&self) -> &cosmic_text::Buffer {
        buffer_from_editor(&self.internal().editor)
    }

    /// Creates a [`Weak`] reference to the [`Editor`].
    ///
    /// This is useful to avoid cloning the [`Editor`] when
    /// referential guarantees are unnecessary. For instance,
    /// when creating a rendering tree.
    pub fn downgrade(&self) -> Weak {
        let editor = self.internal();

        Weak {
            raw: Arc::downgrade(editor),
            bounds: editor.bounds,
        }
    }

    fn internal(&self) -> &Arc<Internal> {
        self.0
            .as_ref()
            .expect("Editor should always be initialized")
    }

    fn with_internal_mut<T>(
        &mut self,
        f: impl FnOnce(&mut Internal) -> T,
    ) -> T {
        let editor =
            self.0.take().expect("Editor should always be initialized");

        // TODO: Handle multiple strong references somehow
        let mut internal = Arc::try_unwrap(editor)
            .expect("Editor cannot have multiple strong references");

        // Clear cursor cache
        let _ = internal
            .selection
            .write()
            .expect("Write to cursor cache")
            .take();

        let result = f(&mut internal);

        self.0 = Some(Arc::new(internal));

        result
    }
}

impl editor::Editor for Editor {
    type Font = Font;

    fn with_text(text: &str) -> Self {
        let mut buffer = cosmic_text::Buffer::new_empty(cosmic_text::Metrics {
            font_size: 1.0,
            line_height: 1.0,
        });

        buffer.set_text(
            text,
            &cosmic_text::Attrs::new(),
            cosmic_text::Shaping::Advanced,
            None,
        );

        // cagents: leave the lines unshaped. The buffer has no height yet, so
        // shaping here would cover every line, under the process-wide font
        // lock, usually with attributes the first `update` replaces anyway.
        // That `update` sizes the buffer and shapes only what its viewport
        // shows.
        let version = text::font_system()
            .read()
            .expect("Read font system")
            .version();

        Editor(Some(Arc::new(Internal {
            editor: cosmic_text::Editor::new(buffer),
            version,
            ..Default::default()
        })))
    }

    fn is_empty(&self) -> bool {
        let buffer = self.buffer();

        buffer.lines.is_empty()
            || (buffer.lines.len() == 1 && buffer.lines[0].text().is_empty())
    }

    fn line(&self, index: usize) -> Option<editor::Line<'_>> {
        self.buffer().lines.get(index).map(|line| editor::Line {
            text: Cow::Borrowed(line.text()),
            ending: match line.ending() {
                cosmic_text::LineEnding::Lf => editor::LineEnding::Lf,
                cosmic_text::LineEnding::CrLf => editor::LineEnding::CrLf,
                cosmic_text::LineEnding::Cr => editor::LineEnding::Cr,
                cosmic_text::LineEnding::LfCr => editor::LineEnding::LfCr,
                cosmic_text::LineEnding::None => editor::LineEnding::None,
            },
        })
    }

    fn line_count(&self) -> usize {
        self.buffer().lines.len()
    }

    fn copy(&self) -> Option<String> {
        self.internal().editor.copy_selection()
    }

    fn selection(&self) -> editor::Selection {
        let internal = self.internal();

        if let Ok(Some(cursor)) = internal.selection.read().as_deref() {
            return cursor.clone();
        }

        let cursor = internal.editor.cursor();
        let buffer = buffer_from_editor(&internal.editor);

        let cursor = match internal.editor.selection_bounds() {
            Some((start, end)) => {
                let line_height = buffer.metrics().line_height;

                // cagents: include the overscan, so a selection carries on
                // into the text drawn there.
                let regions = buffer
                    .draw_runs()
                    .filter(|run| {
                        run.line_i >= start.line && run.line_i <= end.line
                    })
                    .flat_map(|run| {
                        let line_top = run.line_top;
                        run.highlight(start, end)
                            .filter(|(_, width)| *width > 0.0)
                            .map(move |(x, width)| Rectangle {
                                x,
                                width,
                                y: line_top,
                                height: line_height,
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect();

                Selection::Range(regions)
            }
            _ => {
                let point = buffer
                    .draw_runs()
                    .filter(|run| run.line_i == cursor.line)
                    .find_map(|run| {
                        run.cursor_position(&cursor).map(|x| {
                            let buffer_w = buffer.size().0.unwrap_or(x + 1.0);
                            let x = x.min((buffer_w - 1.0).max(0.0));
                            Point::new(x, run.line_top)
                        })
                    })
                    .unwrap_or_else(|| {
                        // Fallback: cursor not found in any run (e.g. empty buffer).
                        let line_height = buffer.metrics().line_height;
                        let scroll_y = buffer.scroll().vertical;
                        let visual_lines_offset =
                            visual_lines_offset(cursor.line, buffer);
                        Point::new(
                            0.0,
                            visual_lines_offset as f32 * line_height - scroll_y,
                        )
                    });

                Selection::Caret(point)
            }
        };

        *internal.selection.write().expect("Write to cursor cache") =
            Some(cursor.clone());

        cursor
    }

    fn cursor(&self) -> Cursor {
        let editor = &self.internal().editor;

        let position = {
            let cursor = editor.cursor();

            Position {
                line: cursor.line,
                column: cursor.index,
            }
        };

        let selection = match editor.selection() {
            cosmic_text::Selection::None => None,
            cosmic_text::Selection::Normal(cursor)
            | cosmic_text::Selection::Line(cursor)
            | cosmic_text::Selection::Word(cursor) => Some(Position {
                line: cursor.line,
                column: cursor.index,
            }),
        };

        Cursor {
            position,
            selection,
        }
    }

    fn selection_span(&self) -> Cursor {
        let editor = &self.internal().editor;
        let caret = editor.cursor();
        let position = |cursor: cosmic_text::Cursor| Position {
            line: cursor.line,
            column: cursor.index,
        };

        // cagents: a word or line selection's bounds are the words or lines
        // around its anchor and caret, which `cursor` does not report.
        let anchor = match editor.selection() {
            cosmic_text::Selection::None => None,
            cosmic_text::Selection::Normal(anchor)
            | cosmic_text::Selection::Line(anchor)
            | cosmic_text::Selection::Word(anchor) => Some(anchor),
        };
        match (anchor, editor.selection_bounds()) {
            (Some(anchor), Some((start, end))) if start != end => {
                let forward =
                    (anchor.line, anchor.index) <= (caret.line, caret.index);
                let (moving, fixed) =
                    if forward { (end, start) } else { (start, end) };
                Cursor {
                    position: position(moving),
                    selection: Some(position(fixed)),
                }
            }
            _ => Cursor {
                position: position(caret),
                selection: None,
            },
        }
    }

    fn perform(&mut self, action: Action) {
        let mut font_system =
            text::font_system().write().expect("Write font system");

        self.with_internal_mut(|internal| {
            let editor = &mut internal.editor;

            match action {
                // Motion events
                Action::Move(motion) => {
                    if let Some((start, end)) = editor.selection_bounds() {
                        editor.set_selection(cosmic_text::Selection::None);

                        match motion {
                            // These motions are performed as-is even when a selection
                            // is present
                            Motion::Home
                            | Motion::End
                            | Motion::DocumentStart
                            | Motion::DocumentEnd => {
                                editor.action(
                                    font_system.raw(),
                                    cosmic_text::Action::Motion(to_motion(
                                        motion,
                                    )),
                                );
                            }
                            // Other motions simply move the cursor to one end of the selection
                            _ => editor.set_cursor(match motion.direction() {
                                Direction::Left => start,
                                Direction::Right => end,
                            }),
                        }
                    } else {
                        editor.action(
                            font_system.raw(),
                            cosmic_text::Action::Motion(to_motion(motion)),
                        );
                    }
                }

                // Selection events
                Action::Select(motion) => {
                    let cursor = editor.cursor();

                    if editor.selection_bounds().is_none() {
                        editor.set_selection(cosmic_text::Selection::Normal(
                            cursor,
                        ));
                    }

                    editor.action(
                        font_system.raw(),
                        cosmic_text::Action::Motion(to_motion(motion)),
                    );

                    // Deselect if selection matches cursor position
                    if let Some((start, end)) = editor.selection_bounds()
                        && start.line == end.line
                        && start.index == end.index
                    {
                        editor.set_selection(cosmic_text::Selection::None);
                    }
                }
                Action::SelectWord => {
                    let cursor = editor.cursor();

                    editor.set_selection(cosmic_text::Selection::Word(cursor));
                }
                Action::SelectLine => {
                    let cursor = editor.cursor();

                    editor.set_selection(cosmic_text::Selection::Line(cursor));
                }
                Action::SelectAll => {
                    let buffer = buffer_from_editor(editor);

                    if buffer.lines.len() > 1
                        || buffer
                            .lines
                            .first()
                            .is_some_and(|line| !line.text().is_empty())
                    {
                        let cursor = editor.cursor();

                        editor.set_selection(cosmic_text::Selection::Normal(
                            cosmic_text::Cursor {
                                line: 0,
                                index: 0,
                                ..cursor
                            },
                        ));

                        editor.action(
                            font_system.raw(),
                            cosmic_text::Action::Motion(
                                cosmic_text::Motion::BufferEnd,
                            ),
                        );
                    }
                }

                Action::ClearSelection => {
                    editor.set_selection(cosmic_text::Selection::None);
                }

                // Editing events
                Action::Edit(edit) => {
                    internal.edit(font_system.raw(), edit, false);
                }

                // Mouse events
                Action::Click(position) => {
                    editor.action(
                        font_system.raw(),
                        cosmic_text::Action::Click {
                            x: position.x as i32,
                            y: position.y as i32,
                        },
                    );
                }
                Action::Drag(position) => {
                    editor.action(
                        font_system.raw(),
                        cosmic_text::Action::Drag {
                            x: position.x as i32,
                            y: position.y as i32,
                        },
                    );

                    // Deselect if selection matches cursor position
                    if let Some((start, end)) = editor.selection_bounds()
                        && start.line == end.line
                        && start.index == end.index
                    {
                        editor.set_selection(cosmic_text::Selection::None);
                    }
                }
                Action::Scroll { lines } => {
                    editor.action(
                        font_system.raw(),
                        cosmic_text::Action::Scroll {
                            pixels: lines as f32
                                * buffer_from_editor(editor)
                                    .metrics()
                                    .line_height,
                        },
                    );
                }
            }
        });
    }

    fn perform_edit(&mut self, edit: Edit) -> Option<Vec<editor::EditChange>> {
        let mut font_system =
            text::font_system().write().expect("Write font system");
        Some(self.with_internal_mut(|internal| {
            internal.edit(font_system.raw(), edit, true)
        }))
    }

    fn move_to(&mut self, cursor: Cursor) {
        self.with_internal_mut(|internal| {
            // TODO: Expose `Affinity`
            internal.editor.set_cursor(cosmic_text::Cursor {
                line: cursor.position.line,
                index: cursor.position.column,
                affinity: cosmic_text::Affinity::Before,
            });

            if let Some(selection) = cursor.selection {
                internal
                    .editor
                    .set_selection(cosmic_text::Selection::Normal(
                        cosmic_text::Cursor {
                            line: selection.line,
                            index: selection.column,
                            affinity: cosmic_text::Affinity::Before,
                        },
                    ));
            }
        });
    }

    fn bounds(&self) -> Size {
        self.internal().bounds
    }

    fn set_overscan(&mut self, above: f32, below: f32) {
        if self.buffer().overscan() == (above.max(0.0), below.max(0.0)) {
            return;
        }

        self.with_internal_mut(|internal| {
            buffer_mut_from_editor(&mut internal.editor)
                .set_overscan(above, below);
        });
    }

    fn overflow(&self) -> (f32, f32) {
        let buffer = self.buffer();
        let Some(height) = buffer.size().1 else {
            return (0.0, 0.0);
        };
        let limit = buffer.metrics().line_height;
        let scroll = buffer.scroll();
        // A line that is not laid out, such as one the overscan does not
        // reach, counts as a single line.
        let line_height = |line: &cosmic_text::BufferLine| {
            line.layout_opt().map_or(limit, |layout| {
                layout
                    .iter()
                    .map(|layout_line| {
                        layout_line.line_height_opt.unwrap_or(limit)
                    })
                    .sum()
            })
        };

        let mut above = scroll.vertical.max(0.0);
        let mut line_i = scroll.line.min(buffer.lines.len());
        while above < limit && line_i > 0 {
            line_i -= 1;
            above += line_height(&buffer.lines[line_i]);
        }

        let mut bottom = -scroll.vertical;
        for line in buffer.lines.iter().skip(scroll.line) {
            if bottom >= height + limit {
                break;
            }
            bottom += line_height(line);
        }

        (above.min(limit), (bottom - height).clamp(0.0, limit))
    }

    fn caret(&self) -> Option<Rectangle> {
        let internal = self.internal();

        if internal.editor.selection_bounds().is_some() {
            return None;
        }

        // Only a caret on a drawn line, unlike `selection`, which estimates
        // where a caret off every drawn line would be and can count lines
        // that are not laid out as nothing: a caret that is not drawn is
        // not in view.
        let cursor = internal.editor.cursor();
        let buffer = buffer_from_editor(&internal.editor);
        let line_height = buffer.metrics().line_height;

        buffer
            .draw_runs()
            .filter(|run| run.line_i == cursor.line)
            .find_map(|run| {
                run.cursor_position(&cursor).map(|x| {
                    Rectangle::new(
                        Point::new(x, run.line_top),
                        Size::new(1.0, line_height),
                    )
                })
            })
    }

    fn min_bounds(&self) -> Size {
        let internal = self.internal();

        let (bounds, _has_rtl) =
            text::measure(buffer_from_editor(&internal.editor));

        bounds
    }

    fn update(
        &mut self,
        new_bounds: Size,
        new_font: Font,
        new_size: Pixels,
        new_line_height: LineHeight,
        new_wrapping: Wrapping,
        new_highlighter: &mut impl Highlighter,
    ) {
        self.with_internal_mut(|internal| {
            let mut font_system =
                text::font_system().write().expect("Write font system");

            let buffer = buffer_mut_from_editor(&mut internal.editor);

            if font_system.version() != internal.version {
                log::trace!("Updating `FontSystem` of `Editor`...");

                for line in buffer.lines.iter_mut() {
                    line.reset();
                }

                internal.version = font_system.version();
                internal.topmost_line_changed = Some(0);
            }

            if new_font != internal.font {
                log::trace!("Updating font of `Editor`...");

                for line in buffer.lines.iter_mut() {
                    let _ = line.set_attrs_list(cosmic_text::AttrsList::new(
                        &text::to_attributes(new_font),
                    ));
                }

                internal.font = new_font;
                internal.topmost_line_changed = Some(0);
                internal.inline_stale = true;
            }

            let metrics = buffer.metrics();
            let new_line_height = new_line_height.to_absolute(new_size);

            if new_size.0 != metrics.font_size
                || new_line_height.0 != metrics.line_height
            {
                log::trace!("Updating `Metrics` of `Editor`...");

                buffer.set_metrics(cosmic_text::Metrics::new(
                    new_size.0,
                    new_line_height.0,
                ));
            }

            let new_wrap = text::to_wrap(new_wrapping);

            if new_wrap != buffer.wrap() {
                log::trace!("Updating `Wrap` strategy of `Editor`...");

                buffer.set_wrap(new_wrap);
            }

            if new_bounds != internal.bounds {
                log::trace!("Updating size of `Editor`...");

                buffer
                    .set_size(Some(new_bounds.width), Some(new_bounds.height));

                internal.bounds = new_bounds;
            }

            if let Some(topmost_line_changed) =
                internal.topmost_line_changed.take()
            {
                log::trace!(
                    "Notifying highlighter of line \
                    change: {topmost_line_changed}"
                );

                new_highlighter.change_line(topmost_line_changed);
            }

            internal.apply_inline_boxes();
            let scroll = buffer_from_editor(&internal.editor).scroll();

            internal.editor.shape_as_needed(font_system.raw(), false);

            // Shaping can scroll to the caret, as after a paste that carries
            // it past the window: the lines that came into view take their
            // boxes too.
            if buffer_from_editor(&internal.editor).scroll() != scroll
                && internal.apply_inline_boxes()
            {
                internal.editor.shape_as_needed(font_system.raw(), false);
            }
        });
    }

    fn set_inline_boxes(&mut self, tokens: &editor::InlineTokens) {
        let internal = self.internal();
        if Arc::ptr_eq(&internal.inline_tokens, tokens)
            || internal.inline_tokens == *tokens
        {
            return;
        }
        self.with_internal_mut(|internal| {
            internal.inline_tokens = tokens.clone();
            internal.inline_stale = true;
        });
    }

    fn inline_boxes(&self) -> Vec<editor::InlineBox> {
        let internal = self.internal();
        if !internal.inline_applied {
            return Vec::new();
        }
        let buffer = buffer_from_editor(&internal.editor);
        let mut boxes = Vec::new();
        for run in buffer.draw_runs() {
            let Some(line) = buffer.lines.get(run.line_i) else {
                continue;
            };
            for (range, attrs) in line.attrs_list().spans_iter() {
                if attrs.inline_box_opt.is_none() {
                    continue;
                }
                // The box's whole width is its first glyph's.
                if let Some(glyph) =
                    run.glyphs.iter().find(|glyph| glyph.start == range.start)
                {
                    boxes.push(editor::InlineBox {
                        line: run.line_i,
                        range: range.clone(),
                        bounds: Rectangle::new(
                            Point::new(glyph.x, run.line_top),
                            Size::new(glyph.w, run.line_height),
                        ),
                    });
                }
            }
        }
        boxes
    }

    fn highlight<H: Highlighter>(
        &mut self,
        font: Self::Font,
        highlighter: &mut H,
        format_highlight: impl Fn(&H::Highlight) -> highlighter::Format<Self::Font>,
    ) {
        let internal = self.internal();
        let buffer = buffer_from_editor(&internal.editor);

        let scroll = buffer.scroll();
        // cagents: the lines drawn in the overscan below are highlighted
        // too, so they are drawn in their final font and colors.
        let mut window = ((internal.bounds.height + buffer.overscan().1)
            / buffer.metrics().line_height)
            .ceil() as i32;

        let last_visible_line = buffer.lines[scroll.line..]
            .iter()
            .enumerate()
            .find_map(|(i, line)| {
                let visible_lines = line
                    .layout_opt()
                    .as_ref()
                    .expect("Line layout should be cached")
                    .len() as i32;

                if window > visible_lines {
                    window -= visible_lines;
                    None
                } else {
                    Some(scroll.line + i)
                }
            })
            .unwrap_or(buffer.lines.len().saturating_sub(1));

        let current_line = highlighter.current_line();

        if current_line > last_visible_line {
            return;
        }

        let editor =
            self.0.take().expect("Editor should always be initialized");

        let mut internal = Arc::try_unwrap(editor)
            .expect("Editor cannot have multiple strong references");

        let mut font_system =
            text::font_system().write().expect("Write font system");

        let attributes = text::to_attributes(font);

        for (offset, line) in buffer_mut_from_editor(&mut internal.editor).lines
            [current_line..=last_visible_line]
            .iter_mut()
            .enumerate()
        {
            if let Some(slot) = internal.inline_line_cache.get_mut(current_line + offset) {
                *slot = None;
            }
            let mut list = cosmic_text::AttrsList::new(&attributes);

            for (range, highlight) in highlighter.highlight_line(line.text()) {
                let format = format_highlight(&highlight);

                if format.color.is_some() || format.font.is_some() {
                    list.add_span(
                        range,
                        &cosmic_text::Attrs {
                            color_opt: format.color.map(text::to_color),
                            ..if let Some(font) = format.font {
                                text::to_attributes(font)
                            } else {
                                attributes.clone()
                            }
                        },
                    );
                }
            }

            let _ = line.set_attrs_list(list);
        }

        internal.editor.shape_as_needed(font_system.raw(), false);

        self.0 = Some(Arc::new(internal));
    }
}

impl Default for Editor {
    fn default() -> Self {
        Self(Some(Arc::new(Internal::default())))
    }
}

impl PartialEq for Internal {
    fn eq(&self, other: &Self) -> bool {
        self.font == other.font
            && self.bounds == other.bounds
            && buffer_from_editor(&self.editor).metrics()
                == buffer_from_editor(&other.editor).metrics()
    }
}

impl Default for Internal {
    fn default() -> Self {
        Self {
            editor: cosmic_text::Editor::new(cosmic_text::Buffer::new_empty(
                cosmic_text::Metrics {
                    font_size: 1.0,
                    line_height: 1.0,
                },
            )),
            selection: RwLock::new(None),
            font: Font::default(),
            bounds: Size::ZERO,
            topmost_line_changed: None,
            version: text::Version::default(),
            inline_tokens: Arc::from([]),
            inline_stale: false,
            inline_applied: false,
            inline_line_cache: Vec::new(),
            #[cfg(test)]
            inline_searches: 0,
        }
    }
}

impl fmt::Debug for Internal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Internal")
            .field("font", &self.font)
            .field("bounds", &self.bounds)
            .finish()
    }
}

/// A weak reference to an [`Editor`].
#[derive(Debug, Clone)]
pub struct Weak {
    raw: sync::Weak<Internal>,
    /// The bounds of the [`Editor`].
    pub bounds: Size,
}

impl Weak {
    /// Tries to update the reference into an [`Editor`].
    pub fn upgrade(&self) -> Option<Editor> {
        self.raw.upgrade().map(Some).map(Editor)
    }

    /// Whether both refer to the same [`Editor`], and it is still alive.
    ///
    /// An [`Editor`] is never changed in place while a [`Weak`] refers to
    /// it, so this one has the same contents as when `other` was taken.
    pub fn is_same_live(&self, other: &Self) -> bool {
        self.raw.strong_count() > 0 && sync::Weak::ptr_eq(&self.raw, &other.raw)
    }
}

impl PartialEq for Weak {
    fn eq(&self, other: &Self) -> bool {
        match (self.raw.upgrade(), other.raw.upgrade()) {
            (Some(p1), Some(p2)) => p1 == p2,
            _ => false,
        }
    }
}

fn visual_lines_offset(line: usize, buffer: &cosmic_text::Buffer) -> i32 {
    let scroll = buffer.scroll();

    let start = scroll.line.min(line);
    let end = scroll.line.max(line);

    let visual_lines_offset: usize = buffer.lines[start..]
        .iter()
        .take(end - start)
        .map(|line| line.layout_opt().map(Vec::len).unwrap_or_default())
        .sum();

    visual_lines_offset as i32 * if scroll.line < line { 1 } else { -1 }
}

fn to_motion(motion: Motion) -> cosmic_text::Motion {
    match motion {
        Motion::Left => cosmic_text::Motion::Left,
        Motion::Right => cosmic_text::Motion::Right,
        Motion::Up => cosmic_text::Motion::Up,
        Motion::Down => cosmic_text::Motion::Down,
        Motion::WordLeft => cosmic_text::Motion::LeftWord,
        Motion::WordRight => cosmic_text::Motion::RightWord,
        Motion::Home => cosmic_text::Motion::Home,
        Motion::End => cosmic_text::Motion::End,
        Motion::PageUp => cosmic_text::Motion::PageUp,
        Motion::PageDown => cosmic_text::Motion::PageDown,
        Motion::DocumentStart => cosmic_text::Motion::BufferStart,
        Motion::DocumentEnd => cosmic_text::Motion::BufferEnd,
    }
}

fn buffer_from_editor<'a, 'b>(
    editor: &'a impl cosmic_text::Edit<'b>,
) -> &'a cosmic_text::Buffer
where
    'b: 'a,
{
    match editor.buffer_ref() {
        cosmic_text::BufferRef::Owned(buffer) => buffer,
        cosmic_text::BufferRef::Borrowed(buffer) => buffer,
        cosmic_text::BufferRef::Arc(buffer) => buffer,
    }
}

fn buffer_mut_from_editor<'a, 'b>(
    editor: &'a mut impl cosmic_text::Edit<'b>,
) -> &'a mut cosmic_text::Buffer
where
    'b: 'a,
{
    match editor.buffer_ref_mut() {
        cosmic_text::BufferRef::Owned(buffer) => buffer,
        cosmic_text::BufferRef::Borrowed(buffer) => buffer,
        cosmic_text::BufferRef::Arc(_buffer) => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::text::Editor as _;
    use crate::core::text::highlighter::PlainText;

    #[test]
    fn unchanged_visible_lines_are_not_searched_again_for_inline_boxes() {
        let mut editor = Editor::with_text("alpha [Image 1]\nbeta [Image 2]\ngamma [Image 1]");
        let tokens: editor::InlineTokens = Arc::from([
            ("[Image 1]".to_owned(), 4.0),
            ("[Image 2]".to_owned(), 4.0),
        ]);
        editor.set_inline_boxes(&tokens);
        let mut highlighter = PlainText::new(&());
        let update = |editor: &mut Editor, highlighter: &mut PlainText| {
            editor.update(
                Size::new(400.0, 200.0),
                Font::DEFAULT,
                Pixels(14.0),
                LineHeight::Relative(1.3),
                Wrapping::Word,
                highlighter,
            );
        };

        // First update attributes every line once.
        update(&mut editor, &mut highlighter);
        assert_eq!(editor.internal().inline_searches, 3);
        assert_eq!(editor.inline_boxes().len(), 3);

        // A second update with no edits performs zero token searches.
        update(&mut editor, &mut highlighter);
        assert_eq!(editor.internal().inline_searches, 3);

        // Editing only line 1 re-searches only line 1; unchanged lines 0 and 2
        // are skipped.
        editor.perform(Action::Move(Motion::Down));
        editor.perform(Action::Move(Motion::End));
        editor.perform(Action::Edit(Edit::Insert('!')));
        update(&mut editor, &mut highlighter);
        assert_eq!(editor.internal().inline_searches, 4);
        assert_eq!(editor.inline_boxes().len(), 3);

        // Changing the token set re-attributes every line once.
        let updated_tokens: editor::InlineTokens = Arc::from([
            ("[Image 1]".to_owned(), 5.0),
            ("[Image 2]".to_owned(), 4.0),
        ]);
        editor.set_inline_boxes(&updated_tokens);
        update(&mut editor, &mut highlighter);
        assert_eq!(editor.internal().inline_searches, 7);
        assert_eq!(editor.inline_boxes().len(), 3);
    }

    #[test]
    fn newly_scrolled_lines_after_multiline_paste_receive_inline_boxes() {
        let mut editor = Editor::with_text("top [Image 1]");
        let tokens: editor::InlineTokens = Arc::from([("[Image 1]".to_owned(), 4.0)]);
        editor.set_inline_boxes(&tokens);
        let mut highlighter = PlainText::new(&());
        let update = |editor: &mut Editor, highlighter: &mut PlainText| {
            editor.update(
                Size::new(400.0, 60.0),
                Font::DEFAULT,
                Pixels(14.0),
                LineHeight::Relative(1.3),
                Wrapping::Word,
                highlighter,
            );
        };
        update(&mut editor, &mut highlighter);
        assert_eq!(editor.inline_boxes().len(), 1);

        // Paste 25 lines ending in a token so shaping scrolls down to the caret;
        // the newly visible lines must receive boxes without repeating searches
        // on a subsequent idle update.
        editor.perform(Action::Move(Motion::End));
        let mut paste = String::new();
        for i in 0..25 {
            paste.push_str(&format!("\nline {i} [Image 1]"));
        }
        editor.perform(Action::Edit(Edit::Paste(Arc::new(paste))));
        update(&mut editor, &mut highlighter);
        assert!(
            !editor.inline_boxes().is_empty(),
            "visible lines after paste-scroll must have inline boxes"
        );
        let after_paste = editor.internal().inline_searches;
        update(&mut editor, &mut highlighter);
        assert_eq!(
            editor.internal().inline_searches,
            after_paste,
            "idle update after paste-scroll must not re-search already-attributed lines"
        );
    }
}
