//! Contextual right-inspector presentation.
//!
//! The module consumes durable card state and repository snapshots that are
//! already in memory. It deliberately performs no repository, terminal, or
//! browser I/O while constructing the view.

use crate::ui_controls::CommonAction;
use std::{borrow::Cow, path::PathBuf};

use cosmic::{
    Element, Renderer, Theme,
    iced::{
        Event, Length, Rectangle, Size,
        advanced::{
            Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer, widget::Tree,
        },
    },
    widget,
};

use crate::{
    design::{self, InspectorLayout, list, space},
    editor_assistance::AttachmentState,
    lsp::{
        LocationKind, LspCoordinates, LspDiagnostic, LspLocation, LspPosition, LspSeverity,
        LspStatus, LspTarget,
    },
    model::CardId,
    ui_controls::Icon,
};

pub const RESIZE_HANDLE_NAME: &str = "Resize context inspector";

pub fn close_focus_id() -> widget::Id {
    widget::Id::new("context-inspector.close")
}

/// A modal layer that keeps its background painted while exposing and
/// operating only the foreground subtree. Unlike an ordinary stack or
/// popover, this makes the overlay—not the obscured workbench—the root of the
/// accessibility and focus-operation tree.
pub struct ModalOverlay<'a, Message> {
    background: Element<'a, Message>,
    foreground: Element<'a, Message>,
}

impl<'a, Message> ModalOverlay<'a, Message> {
    pub fn new(
        background: impl Into<Element<'a, Message>>,
        foreground: impl Into<Element<'a, Message>>,
    ) -> Self {
        Self {
            background: background.into(),
            foreground: foreground.into(),
        }
    }
}

impl<Message> Widget<Message, Theme, Renderer> for ModalOverlay<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.background), Tree::new(&self.foreground)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(&mut [&mut self.background, &mut self.foreground]);
    }

    fn size(&self) -> Size<Length> {
        self.background.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let background =
            self.background
                .as_widget_mut()
                .layout(&mut tree.children[0], renderer, limits);
        let size = limits.resolve(self.size().width, self.size().height, background.size());
        let foreground = self.foreground.as_widget_mut().layout(
            &mut tree.children[1],
            renderer,
            &layout::Limits::new(Size::ZERO, size),
        );
        layout::Node::with_children(size, vec![background, foreground])
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        if let Some(foreground) = layout.children().nth(1) {
            self.foreground.as_widget().drag_destinations(
                &tree.children[1],
                foreground.with_virtual_offset(layout.virtual_offset()),
                renderer,
                destinations,
            );
        }
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn cosmic::iced::advanced::widget::Operation,
    ) {
        if let Some(foreground) = layout.children().nth(1) {
            self.foreground.as_widget_mut().operate(
                &mut tree.children[1],
                foreground.with_virtual_offset(layout.virtual_offset()),
                renderer,
                operation,
            );
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Some(foreground) = layout.children().nth(1) {
            self.foreground.as_widget_mut().update(
                &mut tree.children[1],
                event,
                foreground.with_virtual_offset(layout.virtual_offset()),
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        layout
            .children()
            .nth(1)
            .map_or_else(mouse::Interaction::default, |foreground| {
                self.foreground.as_widget().mouse_interaction(
                    &tree.children[1],
                    foreground.with_virtual_offset(layout.virtual_offset()),
                    cursor,
                    viewport,
                    renderer,
                )
            })
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let mut children = layout.children();
        let Some(background) = children.next() else {
            return;
        };
        self.background.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            background.with_virtual_offset(layout.virtual_offset()),
            mouse::Cursor::Unavailable,
            viewport,
        );
        if let Some(foreground) = children.next() {
            self.foreground.as_widget().draw(
                &tree.children[1],
                renderer,
                theme,
                style,
                foreground.with_virtual_offset(layout.virtual_offset()),
                cursor,
                viewport,
            );
        }
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: cosmic::iced::Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        let mut children = layout.children();
        let (background_layout, foreground_layout) = (children.next()?, children.next()?);
        let (background_tree, foreground_tree) = tree.children.split_at_mut(1);
        // The background is painted, so whatever it raises has to be painted
        // too: dropping its overlay drew a card's dropdown as a closed button
        // with no menu. It stays inert, because this layer withholds events and
        // operations from the background and an overlay that took them would
        // hand a frozen subtree the clicks aimed at the modal. The foreground's
        // overlay is grouped last so it composites above it.
        let background = self
            .background
            .as_widget_mut()
            .overlay(
                &mut background_tree[0],
                background_layout.with_virtual_offset(layout.virtual_offset()),
                renderer,
                viewport,
                translation,
            )
            .map(|overlay| overlay::Element::new(Box::new(Inert { overlay })));
        let foreground = self.foreground.as_widget_mut().overlay(
            &mut foreground_tree[0],
            foreground_layout.with_virtual_offset(layout.virtual_offset()),
            renderer,
            viewport,
            translation,
        );
        match (background, foreground) {
            (Some(background), Some(foreground)) => {
                Some(overlay::Group::with_children(vec![background, foreground]).overlay())
            }
            (background, foreground) => background.or(foreground),
        }
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        state: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        layout
            .children()
            .nth(1)
            .map_or_else(iced_accessibility::A11yTree::default, |foreground| {
                self.foreground.as_widget().a11y_nodes(
                    foreground.with_virtual_offset(layout.virtual_offset()),
                    &state.children[1],
                    cursor,
                )
            })
    }
}

impl<'a, Message: 'a> From<ModalOverlay<'a, Message>> for Element<'a, Message> {
    fn from(overlay: ModalOverlay<'a, Message>) -> Self {
        Self::new(overlay)
    }
}

/// An overlay that is drawn but never operated.
///
/// [`ModalOverlay`] paints its background while withholding every event and
/// operation from it. This wrapper extends that same split to the overlays the
/// background raises, so a control that was already open keeps its painted
/// shape without stealing input from the modal in front of it.
struct Inert<'a, Message> {
    overlay: overlay::Element<'a, Message, Theme, Renderer>,
}

impl<Message> overlay::Overlay<Message, Theme, Renderer> for Inert<'_, Message> {
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> layout::Node {
        self.overlay.as_overlay_mut().layout(renderer, bounds)
    }

    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
    ) {
        // The obscured tree is drawn with no cursor, exactly as `Widget::draw`
        // does for the background itself.
        self.overlay
            .as_overlay()
            .draw(renderer, theme, style, layout, mouse::Cursor::Unavailable);
    }

    /// Sorts below any overlay the foreground raises. `overlay::Group` orders
    /// its children by this index with an unstable sort, so equal indices would
    /// leave the compositing order of the two layers to chance.
    fn index(&self) -> f32 {
        self.overlay.as_overlay().index() - 1.0
    }
}

/// The inspector's concrete projection for the current shell state.
pub fn mount_for_width(
    window_width: f32,
    open: bool,
    has_context: bool,
) -> Option<InspectorLayout> {
    (open && has_context).then(|| design::ShellLayout::for_width(window_width).inspector)
}

#[derive(Debug, Clone, PartialEq)]
pub enum InspectorAction {
    /// Dragged the edge of `card`'s inspector, making it `width` wide.
    Resize {
        card: CardId,
        width: f32,
    },
    ResizeFinished,
    /// Dragged the edge of `card`'s inspector far enough in to close it, or
    /// back out again.
    SetOpen {
        card: CardId,
        open: bool,
    },
    /// Copy the complete original protocol diagnostic on explicit request.
    CopyLspDiagnostic(LspDiagnostic),
    /// Move the caret of `card`'s open document. Self-contained: a language
    /// server replaces a document's diagnostics without being asked, so a row
    /// that carried a position in a list the application holds could resolve
    /// against a list that had already been replaced.
    JumpToLspDiagnostic {
        card: CardId,
        at: LspPosition,
    },
    /// Open a file of `card`'s own worktree and move its caret. `coordinates`
    /// says whether `at` is already in editor-native scalars, or is still in
    /// protocol code units and must be converted once the file is loaded.
    JumpToLspLocation {
        card: CardId,
        path: PathBuf,
        at: LspPosition,
        coordinates: LspCoordinates,
    },
    /// Start `card`'s language server again: Restart for one that stopped,
    /// Retry for one that could not start, such as after installing it.
    RestartLanguageServer(CardId),
    /// Fold or unfold the Problems section's status details.
    ToggleLanguageServerDetails(CardId),
    DismissLspResults(CardId),
}

/// One labelled line of a language-server section.
///
/// A fact is inert unless it carries an `action`, which makes its row
/// pressable: a diagnostic jumps to its position, a location opens its file.
#[derive(Debug, Clone, PartialEq)]
pub struct Fact {
    pub label: Cow<'static, str>,
    pub value: String,
    /// Pressing the fact's row emits this message.
    pub action: Option<InspectorAction>,
    /// Shared full payload; serialization happens only on explicit copy.
    pub copy_diagnostic: Option<LspDiagnostic>,
}

impl Fact {
    fn new(label: impl Into<Cow<'static, str>>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            action: None,
            copy_diagnostic: None,
        }
    }

    fn activated(mut self, action: InspectorAction) -> Self {
        self.action = Some(action);
        self
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Section {
    pub title: Cow<'static, str>,
    pub facts: Vec<Fact>,
}

impl Section {
    fn new(title: impl Into<Cow<'static, str>>, facts: Vec<Fact>) -> Self {
        Self {
            title: title.into(),
            facts,
        }
    }
}

/// The LSP half of a repository card's inspector, owned by the application
/// because results arrive on the manager's event channel rather than from
/// widget state.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LspInspectorContext {
    pub status: Option<LspStatus>,
    pub attachment: AttachmentState,
    pub notice: Option<LspNotice>,
    /// Whether the user unfolded the Problems section's status lines to read
    /// their whole reason and the server's last output.
    pub details_open: bool,
    /// Whether the user restarted or retried the server and it has not yet
    /// settled, so its Starting is worth a line.
    pub restarting: bool,
    /// The user's tries at what is wrong now, while they change nothing.
    pub retries: Option<Retries>,
}

/// How often the user retried or restarted a server in one kind of state and
/// it came back to that state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retries {
    state: std::mem::Discriminant<LspStatus>,
    failed: usize,
}

impl LspInspectorContext {
    pub fn clear_server_status(&mut self) {
        self.status = None;
        self.notice = None;
        self.details_open = false;
        self.restarting = false;
        self.retries = None;
    }

    /// The user retried or restarted the server from the state it is in.
    pub fn begin_retry(&mut self) {
        self.details_open = false;
        self.restarting = true;
        if let Some(state) = self.status.as_ref().map(std::mem::discriminant)
            && self.retries.is_none_or(|retries| retries.state != state)
        {
            self.retries = Some(Retries { state, failed: 0 });
        }
    }

    /// Goes on with a retry that reopened the document, which cleared this
    /// context. The document's new state may be known already.
    pub fn continue_retry(&mut self, retries: Option<Retries>) {
        self.retries = retries;
        self.restarting = true;
        if let Some(status) = self.status.take() {
            self.set_status(status);
        }
    }

    /// Records the server's state; a settled one ends a restart, and a
    /// different kind of state folds the details read about the last one.
    pub fn set_status(&mut self, status: LspStatus) {
        if !matches!(status, LspStatus::Starting) {
            let retried = std::mem::take(&mut self.restarting);
            self.retries = self
                .retries
                .filter(|retries| retries.state == std::mem::discriminant(&status))
                .map(|retries| Retries {
                    failed: retries.failed + usize::from(retried),
                    ..retries
                });
        }
        if self
            .status
            .as_ref()
            .is_none_or(|old| std::mem::discriminant(old) != std::mem::discriminant(&status))
        {
            self.details_open = false;
        }
        self.status = Some(status);
    }
}

/// The one transient message the Problems section carries besides the
/// server's own state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspNotice {
    /// A request failed or the document had to be resent. It stays until the
    /// user dismisses it.
    Failure(String),
    /// The server's current progress report, gone when the work is done.
    Progress(String),
}

impl LspNotice {
    #[must_use]
    pub fn text(&self) -> &str {
        match self {
            Self::Failure(text) | Self::Progress(text) => text,
        }
    }

    #[must_use]
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Failure(_))
    }
}

/// A language server may report thousands of diagnostics or references for one
/// file. The inspector is a narrow column, so each list renders a bounded
/// prefix and states the remainder instead of growing the widget tree with the
/// server's answer.
pub const LSP_ROW_LIMIT: usize = 24;

/// One diagnostic, ready to render.
///
/// Deliberately carries no widget type: diagnostics presentation - file
/// ordering, the severity and origin label, the bounded row count - is a
/// product behaviour shared by every shell that embeds an editor, while the
/// widget a shell builds from it is that shell's own affair.
pub struct DiagnosticRow<'a> {
    /// `Error · line 42 · rustc E0308`, already assembled.
    pub label: String,
    pub message: Cow<'a, str>,
    pub diagnostic: &'a LspDiagnostic,
    /// Where activating the row should place the caret.
    pub at: LspPosition,
    pub severity: LspSeverity,
}

/// [`DiagnosticRow`]s in file order, capped, plus the count not shown.
pub struct DiagnosticRows<'a> {
    pub rows: Vec<DiagnosticRow<'a>>,
    pub withheld: usize,
}

/// Orders `diagnostics` by position, labels each one, and keeps at most
/// `limit`. Pass [`LSP_ROW_LIMIT`] unless the surface is genuinely unbounded.
pub fn diagnostic_rows(diagnostics: &[LspDiagnostic], limit: usize) -> DiagnosticRows<'_> {
    let mut ordered: Vec<&LspDiagnostic> = diagnostics.iter().collect();
    // Servers publish in their own order; a reader wants file order.
    ordered.sort_by_key(|diagnostic| diagnostic.range.start);
    let withheld = ordered.len().saturating_sub(limit);
    let rows = ordered
        .into_iter()
        .take(limit)
        .map(|diagnostic| DiagnosticRow {
            label: diagnostic_label(diagnostic),
            message: diagnostic.message_preview(),
            diagnostic,
            at: diagnostic.range.start,
            severity: diagnostic.severity,
        })
        .collect();
    DiagnosticRows { rows, withheld }
}

/// The sentence a shell shows in place of the rows it withheld.
pub fn withheld_diagnostics_label(withheld: usize) -> String {
    withheld_label(withheld, "diagnostic", "diagnostics")
}

/// Whether the focused editor has anything for the Problems section: a
/// diagnostic, a notice, or a language server that is missing, could not
/// start or died. A healthy server with nothing to report, like a file type
/// with none configured, draws no section saying so.
pub fn has_problems(lsp: &LspInspectorContext) -> bool {
    !lsp.attachment.results.diagnostics.is_empty()
        || lsp.notice.is_some()
        || lsp.status.as_ref().is_some_and(|status| match status {
            LspStatus::Missing { .. }
            | LspStatus::Unavailable { .. }
            | LspStatus::Failed { .. } => true,
            // A retry the user asked for shows as a spinner where its
            // failure was, rather than the section vanishing until the
            // outcome is known.
            LspStatus::Starting => lsp.restarting,
            LspStatus::Ready | LspStatus::Disabled => false,
        })
}

/// The Problems section's tone: the worst severity reported.
pub fn worst_severity(lsp: &LspInspectorContext) -> Option<LspSeverity> {
    lsp.attachment
        .results
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.severity)
        .min_by_key(|severity| match severity {
            LspSeverity::Error => 0,
            LspSeverity::Warning => 1,
            LspSeverity::Information => 2,
            LspSeverity::Hint => 3,
        })
}

/// What a status line's glyph says about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    /// Work under way, drawn as a spinner.
    Busy,
    /// Something to know or to fix, such as a server that isn't installed.
    Warning,
    /// The server stopped.
    Error,
}

/// A stretch of inline text: words, or code set in monospace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub code: bool,
}

/// The inline action a status line offers: only one that can fix what it
/// reports.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusAction {
    pub label: &'static str,
    /// The accessible name, which says what the action acts on.
    pub name: String,
    pub message: InspectorAction,
}

/// One compact line of the Problems section about the language server or a
/// request, rather than a column of label and value pairs.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusLine {
    pub tone: StatusTone,
    /// What happened, in plain words. It fades rather than wraps where the
    /// inspector is narrow.
    pub summary: String,
    /// The whole account as plain text: the line's tooltip and accessible
    /// description.
    pub reason: String,
    /// The same account with its program names marked as code, shown once
    /// the user unfolds the line. Empty for a line with nothing more to say.
    pub detail: Vec<Run>,
    /// The server's last standard-error lines, shown unfolded beneath the
    /// detail, for a server that stopped.
    pub output: Option<Vec<String>>,
    pub action: Option<StatusAction>,
}

/// What the Problems section says before its diagnostics: the language
/// server's state when that is worth a line, then the notice.
pub fn status_lines(card: CardId, lsp: &LspInspectorContext) -> Vec<StatusLine> {
    let mut lines = Vec::with_capacity(2);
    let progress = match &lsp.notice {
        Some(LspNotice::Progress(text)) => Some(text.as_str()),
        _ => None,
    };
    match &lsp.status {
        Some(LspStatus::Missing { server, program }) => {
            let name = crate::settings::language_server_name(server);
            // Not "isn't installed": a server installed where only a login
            // shell's PATH reaches is not found either, and a full path in
            // its command, which the launcher takes as written, fixes that.
            let detail = vec![
                Run::code(program),
                Run::words(" wasn't found on PATH. Install it, or set its full path in "),
                Run::code("settings.toml"),
                Run::words(", then choose Try again."),
            ];
            lines.push(StatusLine {
                tone: StatusTone::Warning,
                summary: format!("{name} not found"),
                reason: plain(&detail),
                detail,
                output: None,
                action: restart_action(card, lsp).map(|message| StatusAction {
                    label: CommonAction::TryAgain.label(),
                    name: format!("Try again to start {name}"),
                    message,
                }),
            });
        }
        Some(LspStatus::Unavailable { reason }) => {
            let detail = code_runs(reason);
            let reason = sentence(&plain(&detail));
            lines.push(StatusLine {
                tone: StatusTone::Warning,
                // What to do about it follows in the detail, rather than
                // fading out of a narrow line.
                summary: first_sentence(&reason).to_owned(),
                reason,
                detail,
                output: None,
                action: restart_action(card, lsp).map(|message| StatusAction {
                    label: CommonAction::TryAgain.label(),
                    name: "Try again to start the language server".into(),
                    message,
                }),
            });
        }
        Some(LspStatus::Failed {
            server,
            reason,
            stderr_tail,
        }) => {
            let name = crate::settings::language_server_name(server);
            let detail = code_runs(reason);
            lines.push(StatusLine {
                tone: StatusTone::Error,
                // Which server stopped fits a narrow line; why is the
                // tooltip and the detail, rather than a fading tail.
                summary: format!("{name} stopped"),
                reason: sentence(&plain(&detail)),
                detail,
                // The tail is the only evidence of why the session died, so
                // it stays a click away rather than being swallowed.
                output: Some(stderr_tail.clone()),
                action: restart_action(card, lsp).map(|message| StatusAction {
                    label: "Restart",
                    name: format!("Restart {name}"),
                    message,
                }),
            });
        }
        // Progress, when the server reports any, says more than "starting".
        Some(LspStatus::Starting) if progress.is_none() => lines.push(StatusLine {
            tone: StatusTone::Busy,
            summary: "Starting language server".into(),
            reason: "Starting language server".into(),
            detail: Vec::new(),
            output: None,
            action: None,
        }),
        Some(LspStatus::Starting | LspStatus::Ready | LspStatus::Disabled) | None => {}
    }
    // A server that isn't there fails again within a frame or two, too soon
    // for the spinner to be seen, so the line says that it was tried.
    if let Some(line) = lines.first_mut()
        && let Some(action) = &line.action
        && let Some(failed) = lsp.retries.map(|retries| retries.failed)
        && failed > 0
    {
        let tried = match action.label {
            "Restart" => "Restarted",
            _ => "Retried",
        };
        line.summary = match failed {
            1 => format!("{tried}: {}", line.summary),
            _ => format!("{tried} {failed} times: {}", line.summary),
        };
    }
    match &lsp.notice {
        Some(LspNotice::Progress(text)) => lines.push(StatusLine {
            tone: StatusTone::Busy,
            summary: text.clone(),
            reason: text.clone(),
            detail: Vec::new(),
            output: None,
            action: None,
        }),
        Some(LspNotice::Failure(text)) => {
            let detail = code_runs(text);
            let reason = sentence(&plain(&detail));
            lines.push(StatusLine {
                tone: StatusTone::Warning,
                // A server's own message can run to several lines.
                summary: reason.lines().next().unwrap_or_default().to_owned(),
                reason,
                detail,
                output: None,
                // Dismissing it is the section header's control.
                action: None,
            });
        }
        None => {}
    }
    lines
}

/// Whether the Problems section ends with its empty state: a running server
/// that reports nothing for this file, is not busy and hasn't just failed,
/// which would leave open whether there are any.
fn says_no_problems(lsp: &LspInspectorContext) -> bool {
    lsp.attachment.results.diagnostics.is_empty()
        && matches!(lsp.status, Some(LspStatus::Ready))
        && lsp.notice.is_none()
}

/// The focused editor's diagnostics in file order, after a line for each
/// thing standing between the user and them: a server that is missing,
/// stopped or starting, and a failed request.
pub fn problems_view(card: CardId, lsp: &LspInspectorContext) -> Element<'static, InspectorAction> {
    // The status lines sit flush, one row each.
    let mut status: Vec<Element<'static, InspectorAction>> = status_lines(card, lsp)
        .into_iter()
        .map(|line| status_line_view(card, line, lsp.details_open))
        .collect();
    if says_no_problems(lsp) {
        status.push(
            widget::container(
                design::caption("No problems reported in this file.")
                    .class(cosmic::theme::Text::Custom(design::muted_text)),
            )
            // In line with the status lines' text, past their glyphs.
            .padding(
                cosmic::iced::Padding::ZERO
                    .left(list::label_offset())
                    .right(list::INSET),
            )
            .center_y(design::DENSE_ROW_HEIGHT)
            .into(),
        );
    }
    let mut rows = Vec::with_capacity(
        1 + lsp
            .attachment
            .results
            .diagnostics
            .len()
            .min(LSP_ROW_LIMIT + 1),
    );
    if !status.is_empty() {
        rows.push(
            widget::column::with_children(status)
                .width(Length::Fill)
                .into(),
        );
    }
    if let Some(section) = diagnostics_section(card, &lsp.attachment.results.diagnostics) {
        rows.extend(section.facts.into_iter().map(fact_element));
    }
    section_rows(rows)
}

impl Run {
    fn words(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            code: false,
        }
    }

    fn code(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            code: true,
        }
    }
}

impl StatusLine {
    /// Whether pressing the line unfolds anything: a detail or the server's
    /// output.
    pub fn unfolds(&self) -> bool {
        !self.detail.is_empty() || self.output.is_some()
    }
}

/// `text` split at its backticks, which language-server reasons use to quote
/// a program or path. An unpaired backtick is kept as written.
fn code_runs(text: &str) -> Vec<Run> {
    let mut runs = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('`') {
        let Some(close) = rest[open + 1..].find('`') else {
            break;
        };
        if open > 0 {
            runs.push(Run::words(&rest[..open]));
        }
        runs.push(Run::code(&rest[open + 1..open + 1 + close]));
        rest = &rest[open + 1 + close + 1..];
    }
    if !rest.is_empty() {
        runs.push(Run::words(rest));
    }
    runs
}

/// The runs' text without their marking.
fn plain(runs: &[Run]) -> String {
    runs.iter().map(|run| run.text.as_str()).collect()
}

/// `text` up to the end of its first sentence, without the full stop.
fn first_sentence(text: &str) -> &str {
    // A full stop inside a sentence, as in "e.g. foo", is followed by a
    // lowercase word.
    text.match_indices(". ")
        .find(|(at, _)| {
            !text[at + 2..]
                .trim_start()
                .starts_with(|next: char| next.is_lowercase())
        })
        .map_or(text, |(at, _)| &text[..at])
}

/// A reason fragment, such as "the server exited", as a line of its own.
fn sentence(fragment: &str) -> String {
    let mut chars = fragment.chars();
    match chars.next() {
        Some(first) if first.is_lowercase() => first.to_uppercase().chain(chars).collect(),
        _ => fragment.to_owned(),
    }
}

fn status_line_view(
    card: CardId,
    line: StatusLine,
    open: bool,
) -> Element<'static, InspectorAction> {
    let glyph: Element<'static, InspectorAction> = match line.tone {
        StatusTone::Busy => crate::ui_controls::activity_spinner(
            f32::from(design::COMPACT_ICON_SIZE),
            design::muted_icon_color,
        ),
        StatusTone::Warning => toned_glyph(Icon::Warning, design::warning_color),
        StatusTone::Error => toned_glyph(Icon::Error, design::destructive_color),
    };
    let unfolds = line.unfolds();
    let mut summary = vec![
        crate::ui_controls::FadeText::caption(line.summary.clone())
            .width(Length::Fill)
            .into(),
    ];
    if unfolds {
        // Says the line opens, rather than leaving it to a hover.
        summary.push(toned_glyph(
            if open {
                Icon::ChevronDown
            } else {
                Icon::ChevronRight
            },
            design::muted_icon_color,
        ));
    }
    // The glyph on the section header's disclosure column and the summary on
    // its title column; see `design::list`.
    let lead = crate::ui_controls::leading(
        Some(glyph),
        widget::row::with_children(summary)
            .spacing(space::XS)
            .align_y(cosmic::iced::Alignment::Center)
            .width(Length::Fill),
    )
    .width(Length::Fill);
    let lead: Element<'static, InspectorAction> = if unfolds {
        let mut button = widget::button::custom(widget::container(lead).center_y(Length::Fill))
            .name(format!(
                "{}, {}",
                line.summary,
                if open { "hide details" } else { "show details" }
            ))
            .class(crate::ui_controls::button::quiet_class())
            .padding([0.0, list::INSET])
            .width(Length::Fill)
            .height(design::DENSE_ROW_HEIGHT)
            .on_press(InspectorAction::ToggleLanguageServerDetails(card));
        if line.reason != line.summary {
            button = button.description(line.reason.clone());
        }
        button.into()
    } else {
        widget::container(lead)
            .padding([0.0, list::INSET])
            .center_y(design::DENSE_ROW_HEIGHT)
            .width(Length::Fill)
            .into()
    };
    let mut row = vec![crate::interaction::tooltip(lead, line.reason.clone())];
    if let Some(action) = line.action {
        row.push(
            crate::ui_controls::button::quiet(action.label)
                .name(action.name)
                .on_press(action.message)
                .into(),
        );
    }
    let row: Element<'static, InspectorAction> = widget::row::with_children(row)
        .spacing(space::XXS)
        .align_y(cosmic::iced::Alignment::Center)
        .width(Length::Fill)
        .into();
    if !(open && unfolds) {
        return row;
    }
    let mut details = Vec::with_capacity(2);
    if !line.detail.is_empty() {
        details.push(runs_view(&line.detail));
    }
    if let Some(output) = line.output {
        details.push(if output.is_empty() {
            design::caption("The server wrote nothing to standard error.")
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into()
        } else {
            widget::selectable_text(output.join("\n"))
                .focus_stop(true)
                .size(design::text_caption())
                .font(cosmic::iced::Font::MONOSPACE)
                .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
                .width(Length::Fill)
                .into()
        });
    }
    widget::column::with_children(vec![
        row,
        widget::container(
            widget::column::with_children(details)
                .spacing(space::XS)
                .width(Length::Fill),
        )
        // Under the summary, past its glyph.
        .padding(
            cosmic::iced::Padding::ZERO
                .left(list::label_offset())
                .right(list::INSET)
                .bottom(space::XS),
        )
        .width(Length::Fill)
        .into(),
    ])
    .width(Length::Fill)
    .into()
}

fn toned_glyph(
    icon: Icon,
    tone: fn(&Theme) -> cosmic::iced::Color,
) -> Element<'static, InspectorAction> {
    widget::icon(icon.handle())
        .size(design::COMPACT_ICON_SIZE)
        .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(move |theme| {
            cosmic::iced::widget::svg::Style {
                color: Some(tone(theme)),
            }
        })))
        .into()
}

/// `runs` as one wrapping paragraph, its code in monospace.
fn runs_view(runs: &[Run]) -> Element<'static, InspectorAction> {
    let size = design::text_caption();
    let spans: Vec<cosmic::iced::widget::text::Span<'static, ()>> = runs
        .iter()
        .map(|run| {
            let span = cosmic::iced::widget::text::Span::new(run.text.clone());
            if run.code {
                span.font(cosmic::iced::Font::MONOSPACE)
                    .size(size * design::INLINE_CODE_RELATIVE_SIZE)
            } else {
                span
            }
        })
        .collect();
    cosmic::iced::widget::rich_text(spans)
        .font(design::interface_font())
        .size(size)
        .line_height(cosmic::iced::widget::text::LineHeight::Absolute(
            design::line_caption().into(),
        ))
        .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
        .width(Length::Fill)
        .into()
}

/// The recovery the Problems section offers when the focused editor's
/// language server has stopped serving it.
pub fn restart_action(card: CardId, lsp: &LspInspectorContext) -> Option<InspectorAction> {
    lsp.status
        .as_ref()
        .is_some_and(LspStatus::can_restart)
        .then_some(InspectorAction::RestartLanguageServer(card))
}

/// The References or Definition section's title for `kind`.
pub fn locations_title(kind: LocationKind) -> &'static str {
    match kind {
        LocationKind::Definition => "Definition",
        LocationKind::References => "References",
    }
}

/// The locations a definition or references request found, each opening its
/// place in the file.
pub fn locations_view(
    card: CardId,
    kind: LocationKind,
    locations: &[LspLocation],
) -> Element<'static, InspectorAction> {
    section_rows(
        locations_section(card, kind, locations)
            .facts
            .into_iter()
            .map(fact_element)
            .collect(),
    )
}

/// A section's rows at their own height: the inspector card scrolls them
/// with every other section, and keeps the gutter around them all.
fn section_rows(rows: Vec<Element<'static, InspectorAction>>) -> Element<'static, InspectorAction> {
    widget::column::with_children(rows)
        .spacing(space::S)
        .width(Length::Fill)
        .into()
}

fn diagnostics_section(card: CardId, diagnostics: &[LspDiagnostic]) -> Option<Section> {
    if diagnostics.is_empty() {
        return None;
    }
    let presented = diagnostic_rows(diagnostics, LSP_ROW_LIMIT);
    let mut facts: Vec<Fact> = presented
        .rows
        .into_iter()
        .map(|row| {
            let mut fact = Fact::new(row.label, row.message.into_owned())
                .activated(InspectorAction::JumpToLspDiagnostic { card, at: row.at });
            fact.copy_diagnostic = Some(row.diagnostic.clone());
            fact
        })
        .collect();
    if presented.withheld > 0 {
        facts.push(withheld_fact(
            presented.withheld,
            "diagnostic",
            "diagnostics",
        ));
    }
    Some(Section::new("Diagnostics", facts))
}

fn locations_section(card: CardId, kind: LocationKind, locations: &[LspLocation]) -> Section {
    let mut facts = Vec::new();
    if locations.is_empty() {
        facts.push(Fact::new("Result", "The server reported no locations."));
    }
    let withheld = locations.len().saturating_sub(LSP_ROW_LIMIT);
    facts.extend(
        locations
            .iter()
            .take(LSP_ROW_LIMIT)
            .map(|location| location_fact(card, location)),
    );
    if withheld > 0 {
        facts.push(withheld_fact(withheld, "location", "locations"));
    }
    Section::new(locations_title(kind), facts)
}

fn severity_label(severity: LspSeverity) -> &'static str {
    match severity {
        LspSeverity::Error => "Error",
        LspSeverity::Warning => "Warning",
        LspSeverity::Information => "Information",
        LspSeverity::Hint => "Hint",
    }
}

fn withheld_fact(withheld: usize, singular: &str, plural: &str) -> Fact {
    Fact::new("Withheld", withheld_label(withheld, singular, plural))
}

fn withheld_label(withheld: usize, singular: &str, plural: &str) -> String {
    if withheld == 1 {
        format!("1 further {singular} is not shown.")
    } else {
        format!("{withheld} further {plural} are not shown.")
    }
}

fn diagnostic_label(diagnostic: &LspDiagnostic) -> String {
    let origin = diagnostic.origin_preview();
    let origin = if origin.is_empty() {
        String::new()
    } else {
        format!(" · {origin}")
    };
    crate::lsp::diagnostic_preview(&format!(
        "{} · line {}{origin}",
        severity_label(diagnostic.severity),
        diagnostic.range.start.line.saturating_add(1)
    ))
    .into_owned()
}

fn location_fact(card: CardId, location: &LspLocation) -> Fact {
    let line = location.range.start.line.saturating_add(1);
    match (&location.target, location.coordinates) {
        (LspTarget::Workspace { path }, LspCoordinates::Scalar) => Fact::new(
            format!(
                "Open · line {line}, column {}",
                location.range.start.character.saturating_add(1)
            ),
            path.display().to_string(),
        )
        .activated(InspectorAction::JumpToLspLocation {
            card,
            path: path.clone(),
            at: location.range.start,
            coordinates: LspCoordinates::Scalar,
        }),
        // Only `character` is still in protocol code units; a line counts the
        // same either way. The row therefore offers the line it does know and
        // says that the column is settled when the file is loaded, rather than
        // claiming a caret this editor cannot yet place.
        (LspTarget::Workspace { path }, LspCoordinates::Utf16) => Fact::new(
            format!("Open · line {line} · column resolved on open"),
            path.display().to_string(),
        )
        .activated(InspectorAction::JumpToLspLocation {
            card,
            path: path.clone(),
            at: location.range.start,
            coordinates: LspCoordinates::Utf16,
        }),
        (LspTarget::External { path }, _) => Fact::new(
            "Outside this worktree",
            format!(
                "{}: this card opens files from its own worktree only.",
                path.display()
            ),
        ),
        (LspTarget::Uri { uri }, _) => Fact::new(
            "Not a file",
            format!("{uri}: this card cannot open a location that is not a file."),
        ),
    }
}

/// One fact's row.
///
/// An actionless fact keeps the caption-over-selectable-text shape the
/// inspector has always drawn. A fact that carries a message becomes a
/// pressable text row, the same control the sidebar uses for its own rows,
/// because the editor offers no gutter or overlay to host a language server's
/// results.
fn fact_element(fact: Fact) -> Element<'static, InspectorAction> {
    let copy = fact.copy_diagnostic;
    let body = match fact.action {
        Some(action) => {
            let name = format!("{}: {}", fact.label, fact.value);
            let name = if copy.is_some() {
                crate::lsp::diagnostic_preview(&name).into_owned()
            } else {
                name
            };
            widget::button::custom(
                crate::ui_controls::on_label_column(
                    widget::column::with_children(vec![
                        design::caption(fact.label).into(),
                        pressable_fact(fact.value),
                    ])
                    .width(Length::Fill),
                )
                .width(Length::Fill),
            )
            .class(crate::sidebar::sidebar_button_style(false))
            .name(name)
            .padding([0.0, list::INSET])
            .width(Length::Fill)
            .on_press(action)
            .into()
        }
        None => widget::container(
            widget::column::with_children(vec![
                design::caption(fact.label).into(),
                selectable_fact(fact.value, copy.is_none()),
            ])
            .width(Length::Fill),
        )
        .padding(
            cosmic::iced::Padding::ZERO
                .left(list::label_offset())
                .right(list::INSET),
        )
        .width(Length::Fill)
        .into(),
    };
    if let Some(diagnostic) = copy {
        widget::column::with_children(vec![
            body,
            // Its glyph under the diagnostic's text.
            widget::container(
                crate::ui_controls::icon_button(
                    crate::ui_controls::Icon::Copy,
                    "Copy full diagnostic",
                )
                .compact()
                .on_press(InspectorAction::CopyLspDiagnostic(diagnostic)),
            )
            .padding(cosmic::iced::Padding::ZERO.left(
                list::label_offset()
                    - list::glyph_inset(design::COMPACT_CONTROL_SIZE, design::COMPACT_ICON_SIZE),
            ))
            .into(),
        ])
        .width(Length::Fill)
        .into()
    } else {
        body
    }
}

/// A fact's value inside the button its row is. Selectable text there would
/// consume the press that activates the row.
fn pressable_fact(value: String) -> Element<'static, InspectorAction> {
    design::body(value)
        .wrapping(cosmic::iced::widget::text::Wrapping::Word)
        .width(Length::Fill)
        .into()
}

/// A fact's value for the reader to copy from. Tab stops on it where the row
/// has no Copy of its own.
fn selectable_fact(value: String, focus_stop: bool) -> Element<'static, InspectorAction> {
    widget::selectable_text(value)
        .focus_stop(focus_stop)
        .size(design::text_body())
        .line_height(cosmic::iced::widget::text::LineHeight::Absolute(
            18.0.into(),
        ))
        .wrapping(cosmic::iced::widget::text::Wrapping::Word)
        .width(Length::Fill)
        .into()
}

#[cfg(test)]
mod tests;
