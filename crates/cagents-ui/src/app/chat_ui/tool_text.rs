//! Retained, selectable read-only tool content. Copy always uses the snapshot.
use super::*;
pub(super) use cagents_ui_transcript::chat_ui::tool_text_source::{
    Language, PreparedSources, PreparedText, tool_input, tool_output,
};

pub(super) fn retained_sources(cached: &CachedItem) -> PreparedSources {
    PreparedSources {
        input: cached.tool_input.as_ref().map(ToolText::prepared),
        output: cached.tool_output.as_ref().map(ToolText::prepared),
        patches: cached.patches.iter().map(ToolText::prepared).collect(),
    }
}

pub(super) struct ToolText {
    key: u64,
    // Reader identity survives body appends; source provenance decides when
    // a rewrite must reset the native tree and its selection.
    reader_identity: u64,
    pub(super) reader_source: reader_source::Source,
    pub(super) flow_cache: flow_layout::Cache,
    language: Language,
    pub(super) text: Arc<str>,
    /// Precomputed or lazily cached line ranges for texts longer than
    /// [`prose::CodeBlock::PARAGRAPH`], avoiding per-frame line scans.
    lines: std::cell::OnceCell<virtualized::LineRanges>,
    /// Whether every line can wrap within the pane: a line past
    /// [`prose::CodeBlock::PARAGRAPH`] is shaped whole and only scrolls.
    wraps: bool,
    syntax: std::cell::RefCell<Option<(crate::settings::SyntaxTheme, Arc<prose::CodeBlock>)>>,
    /// Drawn plain while a worker reads its colours, rather than loading the
    /// grammars to draw it. See [`ToolText::await_colours`].
    awaits_colours: bool,
}

/// A text a worker colours, because the grammars are not loaded.
pub(super) struct Uncoloured {
    text: Arc<str>,
    language: &'static str,
    theme: crate::settings::SyntaxTheme,
}

impl Uncoloured {
    pub(super) fn colour(self) -> Coloured {
        Coloured {
            block: Arc::new(prose::CodeBlock::new(
                Some(self.language),
                &self.text,
                self.theme,
            )),
            text: self.text,
            theme: self.theme,
        }
    }
}

/// A text's colours as a worker read them.
#[derive(Clone)]
pub struct Coloured {
    text: Arc<str>,
    theme: crate::settings::SyntaxTheme,
    block: Arc<prose::CodeBlock>,
}

/// Whether every line of `text` is short enough to wrap.
fn wraps(text: &str) -> bool {
    text.split('\n')
        .all(|line| line.len() <= prose::CodeBlock::PARAGRAPH)
}

impl ToolText {
    fn prepared(&self) -> PreparedText {
        PreparedText {
            key: self.key,
            language: self.language,
            text: self.text.clone(),
            source: self.reader_source.clone(),
            lines: self.lines.get().cloned(),
        }
    }
    pub(super) fn from_prepared(previous: Option<Self>, prepared: &PreparedText) -> Self {
        // Each preparation copies every text of its step, so a command is the
        // same words in a new allocation whenever it prints more. The text
        // kept has its colours, or waits for a worker to read them.
        if previous.as_ref().is_some_and(|previous| {
            previous.language == prepared.language
                && (Arc::ptr_eq(&previous.text, &prepared.text)
                    || (previous.key == prepared.key && previous.text == prepared.text))
        }) {
            return previous.unwrap();
        }
        let lines = std::cell::OnceCell::new();
        if let Some(prepared_lines) = &prepared.lines {
            let _ = lines.set(prepared_lines.clone());
        }
        Self {
            key: prepared.key,
            reader_identity: previous
                .as_ref()
                .map_or(prepared.key, |previous| previous.reader_identity),
            reader_source: prepared.source.clone(),
            flow_cache: previous
                .as_ref()
                .map(|previous| previous.flow_cache.clone())
                .unwrap_or_default(),
            language: prepared.language,
            text: prepared.text.clone(),
            lines,
            wraps: wraps(&prepared.text),
            syntax: std::cell::RefCell::new(None),
            awaits_colours: previous.is_some_and(|previous| previous.awaits_colours),
        }
    }
    pub(super) fn retained_bytes(&self) -> usize {
        self.text.len()
            + self
                .syntax
                .borrow()
                .as_ref()
                .map_or(0, |(_, block)| block.retained_bytes())
    }

    pub(super) fn update(previous: Option<Self>, text: &str, language: Language) -> Self {
        let language = if text.len() > CachedItem::HIGHLIGHT_LIMIT {
            Language::Plain
        } else {
            language
        };
        // The key reads a bounded tail of the text, as an item's change token
        // does. It is only a cheap rejection filter: exact text equality is
        // still required before retaining the previous presentation.
        let key = tail_digest(language as u64, text);
        if previous.as_ref().is_some_and(|previous| {
            previous.key == key && previous.language == language && previous.text.as_ref() == text
        }) {
            return previous.unwrap();
        }
        let reader_source = previous
            .as_ref()
            .filter(|previous| previous.language == language)
            .map_or_else(
                || reader_source::Source::new(text),
                |previous| {
                    reader_source::Source::updated(&previous.reader_source, &previous.text, text)
                },
            );
        let flow_cache = previous
            .as_ref()
            .map(|previous| previous.flow_cache.clone())
            .unwrap_or_default();
        let reader_identity = previous
            .as_ref()
            .map_or(key, |previous| previous.reader_identity);
        Self {
            key,
            reader_identity,
            reader_source,
            flow_cache,
            language,
            text: Arc::from(text),
            lines: std::cell::OnceCell::new(),
            wraps: wraps(text),
            syntax: std::cell::RefCell::new(None),
            awaits_colours: previous.is_some_and(|previous| previous.awaits_colours),
        }
    }

    /// Bounded output follows its last line; matching uses original text bytes.
    #[cfg(test)]
    pub(super) fn view(
        &self,
        theme: crate::settings::SyntaxTheme,
        limit: Option<f32>,
        target: Target,
        find: Option<&str>,
    ) -> Element<'static, Message> {
        self.surface(
            theme,
            limit.map(|height| (height, true)),
            target,
            find,
            None,
            None,
            false,
            design::sunken,
            design::RADIUS_S - design::BORDER_WIDTH,
        )
    }

    /// Patches and read results open at their first line, rendered directly on
    /// the Changes drawer's `component_base` surface without a `code_frame`.
    pub(super) fn view_from_start(
        &self,
        theme: crate::settings::SyntaxTheme,
        height: f32,
        target: Target,
        find: Option<&str>,
    ) -> Element<'static, Message> {
        self.surface(
            theme,
            Some((height, false)),
            target,
            find,
            None,
            None,
            false,
            design::component_base,
            0.0,
        )
    }

    /// `limit` is the height the text scrolls within and whether it follows
    /// its end.
    pub(super) fn view_logical_with_reader(
        &self,
        theme: crate::settings::SyntaxTheme,
        limit: Option<(f32, bool)>,
        target: Target,
        find: Option<&str>,
        logical: selectable_prose::Logical,
        memory: scroll::Memory,
        context: Option<String>,
    ) -> Element<'static, Message> {
        let identity = logical.identity;
        self.surface(
            theme,
            limit,
            target,
            find,
            Some(logical),
            Some((memory, context, identity)),
            false,
            design::sunken,
            design::RADIUS_S - design::BORDER_WIDTH,
        )
    }

    /// [`Self::view_logical_with_reader`] for what a call was given, whose
    /// lines wrap within the pane rather than scroll sideways: a reader
    /// scans arguments, where an output's columns are worth keeping.
    pub(super) fn view_wrapped_with_reader(
        &self,
        theme: crate::settings::SyntaxTheme,
        limit: Option<(f32, bool)>,
        target: Target,
        find: Option<&str>,
        logical: selectable_prose::Logical,
        memory: scroll::Memory,
        context: Option<String>,
    ) -> Element<'static, Message> {
        let identity = logical.identity;
        self.surface(
            theme,
            limit,
            target,
            find,
            Some(logical),
            Some((memory, context, identity)),
            true,
            design::sunken,
            design::RADIUS_S - design::BORDER_WIDTH,
        )
    }

    /// Draws this plain until [`Self::take_colours`], and returns what a
    /// worker is to colour. `None` for a text with nothing to colour, or one
    /// that already has its colours.
    pub(super) fn await_colours(
        &mut self,
        theme: crate::settings::SyntaxTheme,
    ) -> Option<Uncoloured> {
        let language = self.language.token()?;
        if self.text.len() > CachedItem::HIGHLIGHT_LIMIT
            || self
                .syntax
                .get_mut()
                .as_ref()
                .is_some_and(|(coloured, _)| *coloured == theme)
        {
            return None;
        }
        self.awaits_colours = true;
        Some(Uncoloured {
            text: self.text.clone(),
            language,
            theme,
        })
    }

    /// Whether this text is large enough to highlight off the UI thread and
    /// does not yet hold highlights for `theme`.
    pub(super) fn needs_async_colours(&self, theme: crate::settings::SyntaxTheme) -> bool {
        self.language.token().is_some()
            && !self.awaits_colours
            && self.text.len() > prose::CodeBlock::PARAGRAPH
            && self.text.len() <= CachedItem::HIGHLIGHT_LIMIT
            && self
                .syntax
                .borrow()
                .as_ref()
                .is_none_or(|(coloured, _)| *coloured != theme)
    }

    pub(super) fn awaits_colours(&self) -> bool {
        self.awaits_colours
    }

    /// Ends the wait, with this text's colours if `coloured` has them. A text
    /// that changed meanwhile is coloured as it is next drawn, by grammars
    /// the worker has just loaded. Returns whether it was waiting.
    pub(super) fn take_colours(&mut self, coloured: &[Coloured]) -> bool {
        if !std::mem::take(&mut self.awaits_colours) {
            return false;
        }
        if let Some(coloured) = coloured
            .iter()
            .find(|coloured| Arc::ptr_eq(&coloured.text, &self.text))
        {
            *self.syntax.get_mut() = Some((coloured.theme, coloured.block.clone()));
        }
        true
    }

    /// The colours this draws in, if it has them.
    #[cfg(test)]
    pub(super) fn colours(&self) -> Option<Arc<prose::CodeBlock>> {
        self.syntax
            .borrow()
            .as_ref()
            .map(|(_, block)| block.clone())
    }

    pub(super) fn find_identity(&self) -> u64 {
        self.reader_identity
    }

    fn surface(
        &self,
        theme: crate::settings::SyntaxTheme,
        limit: Option<(f32, bool)>,
        target: Target,
        find: Option<&str>,
        logical: Option<selectable_prose::Logical>,
        reader: Option<(scroll::Memory, Option<String>, u64)>,
        wrap: bool,
        surface: fn(&cosmic::Theme) -> iced::Color,
        frame_corner_radius: f32,
    ) -> Element<'static, Message> {
        let wrap = wrap && self.wraps;
        let reader =
            Some(reader.unwrap_or_else(|| (scroll::Memory::default(), None, self.reader_identity)));
        let mut syntax = self.syntax.borrow_mut();
        if self.awaits_colours || self.text.len() > CachedItem::HIGHLIGHT_LIMIT {
            *syntax = None;
        } else if syntax
            .as_ref()
            .is_none_or(|(previous, _)| *previous != theme)
        {
            *syntax = Some((
                theme,
                Arc::new(prose::CodeBlock::new(
                    self.language.token(),
                    &self.text,
                    theme,
                )),
            ));
        }
        let highlight = syntax
            .as_ref()
            .map(|(_, block)| block.highlight(cosmic::theme::is_dark()).clone());
        let logical_id = logical.as_ref().map(|logical| logical.identity);
        let previous_width = reader.as_ref().map_or(0.0, |(memory, context, identity)| {
            memory.reader_width_for(
                context.as_deref(),
                scroll::reader_key(*identity, scroll::ReaderAxis::Horizontal),
                &self.reader_source,
            )
        });
        let base_padding =
            design::with_vertical_rail(iced::Padding::from([step::GAP_S, step::GAP_M]));
        let lines = (self.text.len() > prose::CodeBlock::PARAGRAPH).then(|| {
            self.lines
                .get_or_init(|| virtualized::LineRanges::new(&self.text))
                .clone()
        });
        let body = widget::container(prose::code_text_with_lines(
            self.text.clone(),
            lines,
            highlight,
            design::text_body().into(),
            iced::Font::MONOSPACE,
            target,
            find,
            logical,
            Some(self.flow_cache.clone()),
            Some(self.reader_source.clone()),
        ))
        .padding(if wrap {
            base_padding
        } else {
            design::with_horizontal_rail(base_padding)
        });
        // Find reveals the matching source in the outer transcript. A nested
        // viewport would otherwise keep a deep match hidden at its old offset.
        let limit = limit.filter(|_| {
            find.is_none()
                || !find_navigation::tool_uncapped(target, self.reader_identity, &self.text)
        });
        let horizontal_radius = if limit.is_some() {
            frame_corner_radius
        } else {
            0.0
        };
        let body: Element<'static, Message> = if wrap {
            body.width(Length::Fill).into()
        } else {
            self.sideways(
                body.width(Length::Shrink).into(),
                previous_width,
                target,
                logical_id,
                reader.as_ref(),
                surface,
                horizontal_radius,
            )
        };
        let Some((height, follows)) = limit else {
            return body;
        };
        self.bounded(
            body,
            height,
            follows,
            target,
            logical_id,
            reader,
            surface,
            frame_corner_radius,
        )
    }

    /// `body` scrolling sideways, its offset kept in the reader's memory.
    fn sideways(
        &self,
        body: Element<'static, Message>,
        previous_width: f32,
        target: Target,
        logical_id: Option<u64>,
        reader: Option<&(scroll::Memory, Option<String>, u64)>,
        surface: fn(&cosmic::Theme) -> iced::Color,
        bottom_corner_radius: f32,
    ) -> Element<'static, Message> {
        let body = scroll::minimum_width(body, previous_width);
        let mut horizontal = widget::scrollable(body)
            .direction(iced::widget::scrollable::Direction::Horizontal(
                design::scrollbar(),
            ))
            .width(Length::Fill);
        if let Some(identity) = logical_id {
            let context = reader
                .as_ref()
                .and_then(|(_, context, _)| context.as_deref());
            horizontal = horizontal.id(scroll::block_id(
                target,
                context,
                scroll::reader_key(identity, scroll::ReaderAxis::Horizontal),
            ));
        }
        let radius = iced::border::Radius {
            bottom_left: bottom_corner_radius,
            bottom_right: bottom_corner_radius,
            ..iced::border::Radius::from(0.0)
        };
        let horizontal = crate::interaction::overflow_fade_x_with_rail_rounded(
            horizontal,
            surface,
            design::SCROLLBAR_GUTTER,
            radius,
        );
        match reader {
            Some((memory, context, identity)) => scroll::block_source(
                horizontal,
                memory.clone(),
                context.clone(),
                scroll::reader_key(*identity, scroll::ReaderAxis::Horizontal),
                false,
                Some(self.reader_source.clone()),
            ),
            None => horizontal,
        }
    }

    /// `body` within `height`, scrolling down and following its end when
    /// `follows`.
    fn bounded(
        &self,
        body: Element<'static, Message>,
        height: f32,
        follows: bool,
        target: Target,
        logical_id: Option<u64>,
        reader: Option<(scroll::Memory, Option<String>, u64)>,
        surface: fn(&cosmic::Theme) -> iced::Color,
        bottom_left_radius: f32,
    ) -> Element<'static, Message> {
        let mut scrolled = widget::scrollable(body)
            .direction(iced::widget::scrollable::Direction::Vertical(
                design::scrollbar(),
            ))
            .height(Length::Shrink);
        if let Some(identity) = logical_id {
            let context = reader
                .as_ref()
                .and_then(|(_, context, _)| context.as_deref());
            scrolled = scrolled.id(scroll::block_id(
                target,
                context,
                scroll::reader_key(identity, scroll::ReaderAxis::Vertical),
            ));
        }
        let radius = iced::border::Radius {
            bottom_left: bottom_left_radius,
            ..iced::border::Radius::from(0.0)
        };
        let scrolled: Element<'static, Message> = if follows {
            scroll::tool_output(crate::interaction::overflow_fade_y_rounded(
                scrolled.anchor_bottom(),
                surface,
                radius,
            ))
        } else {
            scroll::viewport(crate::interaction::overflow_fade_y_rounded(
                scrolled, surface, radius,
            ))
        };
        let scrolled = match reader {
            Some((memory, context, identity)) => scroll::block_source(
                scrolled,
                memory,
                context,
                scroll::reader_key(identity, scroll::ReaderAxis::Vertical),
                follows,
                Some(self.reader_source.clone()),
            ),
            None => scrolled,
        };
        widget::container(scrolled).max_height(height).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Geometry fixtures explicitly finish the same preparation stage before
    // inspecting glyphs. Timed frame/native workloads never use this helper.
    fn laid_out(
        block: &ToolText,
        make: &impl Fn() -> Element<'static, Message>,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        limits: &iced::advanced::layout::Limits,
    ) -> (Element<'static, Message>, iced::advanced::layout::Node) {
        let mut element = make();
        element.as_widget_mut().diff(tree);
        let mut node = element.as_widget_mut().layout(tree, renderer, limits);
        for _ in 0..3 {
            if !block.flow_cache.complete_fixture() {
                break;
            }
            element = make();
            element.as_widget_mut().diff(tree);
            node = element.as_widget_mut().layout(tree, renderer, limits);
        }
        (element, node)
    }
    #[test]
    fn only_lines_short_enough_to_shape_as_paragraphs_wrap() {
        let long = "x".repeat(prose::CodeBlock::PARAGRAPH);
        assert!(wraps(&format!("prompt:\n  {}", &long[2..])));
        assert!(!wraps(&format!("prompt:\n  {long}\nnext")));
        let block = ToolText::update(None, &long, Language::Plain);
        assert!(block.wraps);
        let block = ToolText::update(Some(block), &format!("{long}x"), Language::Plain);
        assert!(!block.wraps, "an updated block rereads its lines");
    }

    #[test]
    fn view_shares_cached_syntax_spans_and_keeps_complete_tool_text() {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree},
        };
        struct ReadText(Vec<Arc<str>>);
        impl Operation for ReadText {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn custom(
                &mut self,
                _: Option<&widget::Id>,
                _: iced::Rectangle,
                state: &mut dyn std::any::Any,
            ) {
                if let Some(prose) = state.downcast_ref::<selectable_prose::State>() {
                    self.0.push(prose.plain.clone());
                }
            }
        }
        let renderer = crate::app::tests::headless_renderer();
        let theme = crate::settings::SyntaxTheme::default();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let source = "printf 'λ'\nsecond line\n";
        let mut block = ToolText::update(None, source, Language::Shell);
        let read = |block: &ToolText| {
            let mut element = block.view(theme, None, target, None);
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(400.0, 400.0)),
            );
            let mut read = ReadText(Vec::new());
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut read);
            assert_eq!(read.0.len(), 1);
            read.0.pop().unwrap()
        };
        assert_eq!(read(&block).as_ref(), source);
        let first = block
            .syntax
            .borrow()
            .as_ref()
            .unwrap()
            .1
            .highlight(cosmic::theme::is_dark())
            .clone();
        read(&block);
        assert!(
            first.ptr_eq(
                block
                    .syntax
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .1
                    .highlight(cosmic::theme::is_dark())
            )
        );
        let appended = format!("{source}next\n");
        block = ToolText::update(Some(block), &appended, Language::Shell);
        assert_eq!(read(&block).as_ref(), appended);
        assert!(
            !first.ptr_eq(
                block
                    .syntax
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .1
                    .highlight(cosmic::theme::is_dark())
            )
        );
    }

    #[test]
    fn long_tool_lines_have_distinct_horizontal_viewports_and_accessible_tail_glyphs() {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree, operation},
        };
        struct Move {
            horizontal: widget::Id,
            vertical: widget::Id,
            bottom: bool,
        }
        impl Operation for Move {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn scrollable(
                &mut self,
                id: Option<&widget::Id>,
                _: iced::Rectangle,
                _: iced::Rectangle,
                _: iced::Vector,
                state: &mut dyn operation::Scrollable,
            ) {
                if id == Some(&self.horizontal) {
                    state.scroll_to(iced::widget::scrollable::AbsoluteOffset {
                        x: Some(f32::MAX),
                        y: None,
                    });
                } else if id == Some(&self.vertical) {
                    state.scroll_to(iced::widget::scrollable::AbsoluteOffset {
                        x: None,
                        y: Some(if self.bottom { 0.0 } else { f32::MAX }),
                    });
                }
            }
        }
        #[derive(Default)]
        struct Tail {
            translation: iced::Vector,
            pending: Option<iced::Vector>,
            glyphs: Vec<iced::Rectangle>,
            ids: HashSet<widget::Id>,
            duplicate: bool,
            horizontal_travel: f32,
        }
        impl Operation for Tail {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                let before = self.translation;
                if let Some(translation) = self.pending.take() {
                    self.translation += translation;
                }
                visit(self);
                self.translation = before;
            }
            fn scrollable(
                &mut self,
                id: Option<&widget::Id>,
                viewport: iced::Rectangle,
                content: iced::Rectangle,
                translation: iced::Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                if let Some(id) = id {
                    self.duplicate |= !self.ids.insert(id.clone());
                }
                self.horizontal_travel = self.horizontal_travel.max(content.width - viewport.width);
                self.pending = Some(translation);
            }
            fn custom(
                &mut self,
                _: Option<&widget::Id>,
                bounds: iced::Rectangle,
                state: &mut dyn std::any::Any,
            ) {
                let Some(state) = state.downcast_ref::<selectable_prose::State>() else {
                    return;
                };
                let byte = 300 * "ordinary line\n".len() + 5999;
                if let Some(mut glyph) = state.logical_byte_bounds(42, byte) {
                    glyph.x += bounds.x - self.translation.x;
                    glyph.y += bounds.y - self.translation.y;
                    self.glyphs.push(glyph);
                }
            }
        }
        let renderer = crate::app::tests::headless_renderer();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let source = format!("{}{}", "ordinary line\n".repeat(300), "x".repeat(6000));
        let block = ToolText::update(None, &source, Language::Plain);
        for limit in [None, Some((120.0, false)), Some((120.0, true))] {
            let memory = scroll::Memory::default();
            let make = || {
                scroll::viewport(block.view_logical_with_reader(
                    crate::settings::SyntaxTheme::Auto,
                    limit,
                    target,
                    None,
                    selectable_prose::Logical::new(42, 0),
                    memory.clone(),
                    None,
                ))
            };
            let mut tree = Tree::new(make());
            let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(400.0, 20000.0));
            let (mut element, mut node) = laid_out(&block, &make, &mut tree, &renderer, &limits);
            for _ in 0..3 {
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut Move {
                        horizontal: scroll::block_id(
                            target,
                            None,
                            scroll::reader_key(42, scroll::ReaderAxis::Horizontal),
                        ),
                        vertical: scroll::block_id(
                            target,
                            None,
                            scroll::reader_key(42, scroll::ReaderAxis::Vertical),
                        ),
                        bottom: limit.is_some_and(|(_, bottom)| bottom),
                    },
                );
                (element, node) = laid_out(&block, &make, &mut tree, &renderer, &limits);
            }
            let mut tail = Tail::default();
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut tail);
            assert!(!tail.duplicate, "nested axes must have distinct IDs");
            assert!(
                tail.horizontal_travel > 10000.0,
                "long line needs real native horizontal travel"
            );
            assert!(
                tail.glyphs.iter().any(|glyph| glyph.x >= -1.0
                    && glyph.x + glyph.width <= 401.0
                    && glyph.y >= -1.0
                    && glyph.y + glyph.height <= node.size().height + 1.0),
                "tail glyph must be accessible on both axes inside {:?}: {:?}",
                node.size(),
                tail.glyphs
            );
        }
    }

    #[test]
    fn horizontal_bookmark_survives_wide_line_eviction_and_tree_remount() {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree, operation},
        };
        struct Probe {
            horizontal: widget::Id,
            vertical: widget::Id,
            x: Option<f32>,
            y: Option<f32>,
            observed: Option<(f32, f32)>,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn scrollable(
                &mut self,
                id: Option<&widget::Id>,
                _: iced::Rectangle,
                content: iced::Rectangle,
                translation: iced::Vector,
                state: &mut dyn operation::Scrollable,
            ) {
                if id == Some(&self.horizontal) {
                    self.observed = Some((translation.x, content.width));
                    if let Some(x) = self.x {
                        state.scroll_to(iced::widget::scrollable::AbsoluteOffset {
                            x: Some(x),
                            y: None,
                        });
                    }
                } else if id == Some(&self.vertical)
                    && let Some(y) = self.y
                {
                    state.scroll_to(iced::widget::scrollable::AbsoluteOffset {
                        x: None,
                        y: Some(y),
                    });
                }
            }
        }
        let renderer = crate::app::tests::headless_renderer();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let memory = scroll::Memory::default();
        let block = ToolText::update(
            None,
            &format!("{}\n{}", "x".repeat(6000), "short line\n".repeat(1000)),
            Language::Plain,
        );
        let make = || {
            block.view_logical_with_reader(
                crate::settings::SyntaxTheme::Auto,
                Some((120.0, false)),
                target,
                None,
                selectable_prose::Logical::new(42, 0),
                memory.clone(),
                None,
            )
        };
        let probe = |x, y| Probe {
            horizontal: scroll::block_id(
                target,
                None,
                scroll::reader_key(42, scroll::ReaderAxis::Horizontal),
            ),
            vertical: scroll::block_id(
                target,
                None,
                scroll::reader_key(42, scroll::ReaderAxis::Vertical),
            ),
            x,
            y,
            observed: None,
        };
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(400.0, 2000.0));
        let element = make();
        let mut tree = Tree::new(&element);
        let (mut element, mut node) = laid_out(&block, &make, &mut tree, &renderer, &limits);
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut probe(Some(10000.0), None),
        );
        (element, node) = laid_out(&block, &make, &mut tree, &renderer, &limits);
        let mut read = probe(None, None);
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut read);
        let (x, width) = read.observed.unwrap();
        assert!((x - 10000.0).abs() < 1.0 && width > 30000.0);
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut probe(None, Some(f32::MAX)),
        );
        (element, node) = laid_out(&block, &make, &mut tree, &renderer, &limits);
        let mut read = probe(None, None);
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut read);
        assert_eq!(
            read.observed.unwrap(),
            (x, width),
            "short visible lines must not collapse measured horizontal travel"
        );
        drop(tree);
        drop(element);
        let element = make();
        let mut tree = Tree::new(&element);
        let (mut element, mut node) = laid_out(&block, &make, &mut tree, &renderer, &limits);
        let mut read = probe(None, None);
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut read);
        assert_eq!(
            read.observed.unwrap(),
            (x, width),
            "cheap geometry restores x while the wide line is still evicted"
        );
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut probe(None, Some(0.0)),
        );
        (element, node) = laid_out(&block, &make, &mut tree, &renderer, &limits);
        let mut read = probe(None, None);
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut read);
        assert!(
            (read.observed.unwrap().0 - x).abs() < 1.0,
            "returning to the wide line keeps the horizontal bookmark"
        );
    }

    /// Output is opened at its last line and a patch at its first.
    #[test]
    fn output_opens_at_its_end_and_a_patch_at_its_start() {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree, operation},
        };
        struct Scrolled(Vec<f32>);
        impl Operation for Scrolled {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn scrollable(
                &mut self,
                _: Option<&widget::Id>,
                viewport: iced::Rectangle,
                content: iced::Rectangle,
                translation: iced::Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                if content.height > viewport.height + 0.5 {
                    self.0.push(translation.y);
                }
            }
        }
        let renderer = crate::app::tests::headless_renderer();
        let theme = crate::settings::SyntaxTheme::default();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let text = (0..200)
            .map(|line| format!("+line {line}\n"))
            .collect::<String>();
        let block = ToolText::update(None, &text, Language::Diff);
        let offset = |mut element: Element<'static, Message>| {
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(400.0, 2000.0)),
            );
            assert!(node.size().height <= 121.0, "{:?}", node.size());
            let mut scrolled = Scrolled(Vec::new());
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut scrolled,
            );
            assert_eq!(scrolled.0.len(), 1);
            scrolled.0[0]
        };
        assert_eq!(
            offset(block.view_from_start(theme, 120.0, target, None)),
            0.0
        );
        assert!(offset(block.view(theme, Some(120.0), target, None)) > 0.0);
    }

    #[test]
    fn finding_a_deep_source_match_reveals_it_without_an_inner_scroll_barrier() {
        use iced::advanced::{layout, widget::Tree};
        let renderer = crate::app::tests::headless_renderer();
        let source = format!("{}needle at the end", "ordinary line\n".repeat(200));
        let item = chat::Item {
            id: "deep-tool".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Tool {
                name: "FixtureInspect".into(),
                input: "{}".into(),
                output: source,
                status: chat::ToolStatus::Succeeded,
            },
            at: None,
            started_at: None,
        };
        let (runtime, _handle) = view::prepared_runtime_for_test(&[item]);
        let target = runtime.target;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.cards
            .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
        drop(app.handle_chat_ui(Action::Toggle(target, "deep-tool".into())));
        let mut height = |query: Option<&str>| {
            if let Some(query) = query {
                drop(find_navigation::find_for_test(
                    &mut app,
                    target,
                    query.into(),
                ));
            } else {
                drop(app.handle_chat_ui(Action::CloseFind(target)));
            }
            let block = app.chat_runtime_mut(target).unwrap().cache["deep-tool"]
                .tool_output
                .as_ref()
                .expect("actual expanded tool output");
            let mut element =
                block.view_from_start(crate::settings::SyntaxTheme::Auto, 320.0, target, query);
            let mut tree = Tree::new(&element);
            element
                .as_widget_mut()
                .layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(iced::Size::ZERO, iced::Size::new(640.0, 10000.0)),
                )
                .size()
                .height
        };
        assert!(height(None) <= 320.0);
        assert!(height(Some("absent")) <= 320.0);
        assert!(height(Some("needle")) > 320.0);
        assert!(
            height(None) <= 320.0,
            "closing Find restores bounded details"
        );
    }

    #[test]
    fn expanded_patches_retain_lines_beyond_the_old_inline_limit() {
        let diff = (0..600)
            .map(|line| format!("+let value_{line} = {line};\n"))
            .collect::<String>();
        let item = ItemContent::Changes {
            changes: vec![chat::FileChange {
                lines: crate::chat::LineOrigin::File,
                path: "src/example.rs".into(),
                kind: chat::ChangeKind::Updated,
                diff: diff.clone(),
                patch_too_large: false,
            }],
            status: chat::ToolStatus::Succeeded,
        };
        let theme = crate::settings::SyntaxTheme::default();
        let collapsed = CachedItem::updated(&item, theme, None, false, false, None);
        assert!(collapsed.patches.is_empty());
        let expanded = CachedItem::updated(&item, theme, Some(collapsed), true, false, None);
        assert_eq!(expanded.patches[0].text.as_ref(), diff);
        assert_eq!(
            copy_text(CopyPart::Change(0), &item).as_deref(),
            Some(diff.as_str())
        );
        assert!(expanded.patches[0].text.as_ref().contains("value_599"));
    }

    fn tool(input: &str) -> ItemContent {
        ItemContent::Tool {
            name: "fixture".into(),
            input: input.into(),
            output: String::new(),
            status: chat::ToolStatus::Succeeded,
        }
    }

    #[test]
    fn generic_tool_payloads_stay_in_disclosure_across_streaming_and_completion() {
        let theme = crate::settings::SyntaxTheme::Auto;
        let input = serde_json::json!({
            "path": "src/app.rs",
            "prompt": "Internal framing\n".repeat(600),
        })
        .to_string();
        // The detail reads the prompt as its lines rather than one escaped
        // JSON string.
        let shown = format!(
            "path: src/app.rs\nprompt:\n{}",
            ["  Internal framing"; 600].join("\n")
        );
        let output = "Complete document\nInternal protocol framing";
        let mut content = tool(&input);
        for status in [chat::ToolStatus::Running, chat::ToolStatus::Succeeded] {
            if let ItemContent::Tool {
                status: current,
                output: body,
                ..
            } = &mut content
            {
                *current = status;
                *body = output.into();
            }
            let closed = CachedItem::updated(&content, theme, None, false, false, None);
            assert!(closed.tool_input.is_none());
            let open = CachedItem::updated(&content, theme, Some(closed), true, false, None);
            assert_eq!(open.tool_input.as_ref().unwrap().text.as_ref(), shown);
            assert_eq!(open.tool_output.as_ref().unwrap().text.as_ref(), output);
            assert_eq!(
                copy_text(CopyPart::Input, &content).as_deref(),
                Some(shown.as_str())
            );
            assert_eq!(
                copy_text(CopyPart::Output, &content).as_deref(),
                Some(output)
            );
        }
    }

    /// A row's trailing word is for a step that did not do what it was asked;
    /// a step that worked says nothing there, since its group's mark already
    /// says so, and one still running says so in its verb. A command that
    /// ended without an exit code to show it failed still says how it ended
    /// beside its duration.
    #[test]
    fn only_an_unsettled_step_names_its_status() {
        let theme = crate::settings::SyntaxTheme::Auto;
        let detail = |content: &ItemContent| {
            CachedItem::updated(content, theme, None, false, false, None)
                .detail
                .clone()
        };
        let mut done = tool("{}");
        assert_eq!(detail(&done), None);
        if let ItemContent::Tool { status, .. } = &mut done {
            *status = chat::ToolStatus::Running;
        }
        assert_eq!(detail(&done), None);
        let ran = |status, exit_code, duration_ms| {
            detail(&ItemContent::Command {
                label: String::new(),
                command: "cargo test".into(),
                working_directory: String::new(),
                action: chat::CommandAction::Run,
                status,
                exit_code,
                duration_ms,
                output: String::new(),
            })
        };
        use chat::ToolStatus::{Denied, Failed, Running, Stopped, Succeeded};
        // A running command shows how long it has run, beside "Running".
        assert_eq!(ran(Running, None, Some(3_000)).as_deref(), Some("3.0s"));
        assert_eq!(ran(Succeeded, Some(0), None), None);
        assert_eq!(
            ran(Succeeded, Some(0), Some(1_200)).as_deref(),
            Some("1.2s")
        );
        assert_eq!(
            ran(Failed, Some(2), Some(1_200)).as_deref(),
            Some("exit 2 · 1.2s")
        );
        assert_eq!(
            ran(Stopped, None, Some(1_200)).as_deref(),
            Some("Stopped · 1.2s")
        );
        assert_eq!(ran(Denied, None, None).as_deref(), Some("Denied"));
    }

    #[test]
    fn appended_output_preserves_complete_text() {
        let initial = "first λ line\nselected text\nlast";
        let mut block = ToolText::update(None, initial, Language::Plain);
        for suffix in [" + continuation", "\nnew λ line\n"] {
            let complete = format!("{}{suffix}", block.text);
            block = ToolText::update(Some(block), &complete, Language::Plain);
            assert_eq!(block.text.as_ref(), complete);
        }
    }

    #[test]
    fn rewritten_output_replaces_text_instead_of_appending() {
        let block = ToolText::update(None, "original λ", Language::Plain);
        let block = ToolText::update(Some(block), "replacement λ", Language::Plain);
        assert_eq!(block.text.as_ref(), "replacement λ");
    }

    #[test]
    fn collapsed_cache_is_lazy_and_metadata_updates_reuse_expanded_source() {
        let source = format!("{{\"text\":\"{}\"}}", "λ".repeat(700));
        let shown = format!("text: {}", "λ".repeat(700));
        let mut item = tool(&source);
        let theme = crate::settings::SyntaxTheme::Auto;
        let cached = CachedItem::updated(&item, theme, None, false, false, None);
        assert!(cached.tool_input.is_none());
        assert!(cached.tool_output.is_none());
        assert_eq!(
            copy_text(CopyPart::Input, &item).as_deref(),
            Some(shown.as_str())
        );
        let cached = CachedItem::updated(&item, theme, Some(cached), true, false, None);
        let source_cache = cached.tool_input.as_ref().unwrap().text.clone();
        if let ItemContent::Tool { status, .. } = &mut item {
            *status = chat::ToolStatus::Failed;
        }
        let cached = CachedItem::updated(&item, theme, Some(cached), true, false, None);
        assert!(Arc::ptr_eq(
            &source_cache,
            &cached.tool_input.as_ref().unwrap().text
        ));
        let cached = CachedItem::updated(&item, theme, Some(cached), false, false, None);
        assert!(cached.tool_input.is_none());
        assert!(cached.tool_output.is_none());
        assert_eq!(
            copy_text(CopyPart::Input, &item).as_deref(),
            Some(shown.as_str())
        );
    }

    #[test]
    fn a_shell_commands_copy_and_detail_keep_its_whole_payload() {
        let source = "cat > tests.rs <<'EOF'\nprivate payload\nEOF";
        let content = ItemContent::Command {
            label: source.into(),
            command: source.into(),
            working_directory: String::new(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Running,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
        };
        assert_eq!(
            copy_text(CopyPart::Input, &content).as_deref(),
            Some(source)
        );
        let cached = CachedItem::updated(
            &content,
            crate::settings::SyntaxTheme::Auto,
            None,
            true,
            false,
            None,
        );
        assert_eq!(cached.tool_input.as_ref().unwrap().text.as_ref(), source);
    }

    #[test]
    fn a_text_that_changed_while_its_colours_were_read_still_gets_colours() {
        let (runtime, _handle) = view::prepared_runtime_for_test(&[]);
        let target = runtime.target;
        let theme = crate::settings::SyntaxTheme::Auto;
        let mut text = ToolText::update(None, "echo one", Language::Shell);
        let read = text.await_colours(theme).unwrap().colour();
        let mut text = ToolText::update(Some(text), "echo one && echo two", Language::Shell);
        drop(text.view(theme, None, target, None));
        assert!(text.syntax.get_mut().is_none(), "it still waits");
        assert!(text.take_colours(&[read]));
        assert!(
            text.syntax.get_mut().is_none(),
            "another text's colours are not its own"
        );
        drop(text.view(theme, None, target, None));
        assert!(text.syntax.get_mut().is_some());
        assert!(!text.take_colours(&[]), "it no longer waits");
        let mut plain = ToolText::update(None, "nothing to colour", Language::Plain);
        assert!(plain.await_colours(theme).is_none());
    }

    #[test]
    fn a_command_keeps_its_colours_while_its_output_arrives() {
        let (runtime, _handle) = view::prepared_runtime_for_test(&[]);
        let theme = crate::settings::SyntaxTheme::Auto;
        let command = "echo one && echo two\n".repeat(200);
        let prepare = || PreparedText::new(&command, Language::Shell);
        let mut text = ToolText::from_prepared(None, &prepare());
        let read = text.await_colours(theme).unwrap().colour();
        // More output prepares the step again before the colours are read.
        let mut text = ToolText::from_prepared(Some(text), &prepare());
        assert!(text.take_colours(&[read]));
        let colours = text.colours().expect("they are this text's");
        // And again after.
        let text = ToolText::from_prepared(Some(text), &prepare());
        assert!(!text.needs_async_colours(theme));
        drop(text.view(theme, None, runtime.target, None));
        assert!(Arc::ptr_eq(&colours, &text.colours().unwrap()));

        let longer = PreparedText::new(&format!("{command}echo three"), Language::Shell);
        let text = ToolText::from_prepared(Some(text), &longer);
        assert!(text.colours().is_none(), "another text has its own");
    }

    #[test]
    fn structured_highlighting_is_bounded_without_truncating_full_content() {
        assert_eq!(
            Language::structured(" {\"value\": [1, true]}"),
            Language::Json
        );
        assert_eq!(Language::structured("{partial"), Language::Plain);
        assert_eq!(Language::structured("ordinary log output"), Language::Plain);
        let large = format!(
            "{{\"text\":\"{}\"}}",
            "λ".repeat(CachedItem::HIGHLIGHT_LIMIT)
        );
        assert_eq!(Language::structured(&large), Language::Plain);
        let block = ToolText::update(None, &large, Language::Json);
        assert_eq!(block.language, Language::Plain);
        assert_eq!(block.text.as_ref(), large);
    }

    #[test]
    fn large_tool_text_needs_async_colours_and_precomputes_line_ranges() {
        let theme = crate::settings::SyntaxTheme::Auto;
        let large_diff = (0..160)
            .map(|i| format!("+let value_{i} = {i};\n"))
            .collect::<String>();
        assert!(large_diff.len() > prose::CodeBlock::PARAGRAPH);
        let prepared = PreparedText::new(&large_diff, Language::Diff);
        assert!(
            prepared.lines.is_some(),
            "large PreparedText precomputes LineRanges off the UI thread"
        );
        let mut text = ToolText::from_prepared(None, &prepared);
        assert!(text.lines.get().is_some());
        assert!(text.needs_async_colours(theme));

        let uncoloured = text
            .await_colours(theme)
            .expect("large diff awaits colours");
        assert!(!text.needs_async_colours(theme), "already awaiting colours");
        let coloured = uncoloured.colour();
        assert!(text.take_colours(&[coloured]));
        assert!(
            !text.needs_async_colours(theme),
            "coloured for active theme"
        );
        assert!(
            text.needs_async_colours(crate::settings::SyntaxTheme::Mocha),
            "theme change requires re-colouring"
        );

        let small = ToolText::update(None, "echo ok\n", Language::Shell);
        assert!(!small.needs_async_colours(theme));
        let plain = ToolText::update(None, &large_diff, Language::Plain);
        assert!(!plain.needs_async_colours(theme));
    }
}
