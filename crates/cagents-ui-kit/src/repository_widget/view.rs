use super::*;
use crate::text_selection::document::Document as _;

pub fn view(card: CardId, runtime: &RepositoryRuntime) -> Element<'_, RepositoryAction> {
    view_with_review(card, runtime, None, TabFocus::default())
}

pub fn view_with_review<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    review: Option<&'a crate::pull_request_review::State>,
    tab: TabFocus<'_>,
) -> Element<'a, RepositoryAction> {
    // File browsing lives in the sidebar tree, and the flat list exists only
    // for diff/change review. With nothing selected the card reports its
    // file-listing state instead of duplicating the tree as a second flat
    // browser: a loading or failed list must stay visible with its retry.
    let body = if runtime.selected.is_some() {
        selected_file_view(card, runtime, review, tab)
    } else if review.is_some_and(crate::pull_request_review::State::waits_to_open) {
        information_state(
            "The pull request changed",
            "Reading what’s new in this file since you viewed it…",
        )
    } else {
        match &runtime.files {
            FileListState::Loading => loading(),
            FileListState::Failed(error) => widget::container(
                widget::column::with_children(vec![
                    information_state("Could not list files", error.clone()),
                    crate::ui_controls::button::secondary("Retry loading files")
                        .on_press_maybe(
                            (!runtime.file_list_loading)
                                .then_some(RepositoryAction::RefreshFiles { card }),
                        )
                        .into(),
                ])
                .align_x(Alignment::Center)
                .spacing(space::L),
            )
            .center(Length::Fill)
            .into(),
            FileListState::Ready(_) => {
                information_state("No file selected", empty_file_hint(runtime))
            }
        }
    };
    // Ordinary columns reconcile children through Tree::diff, including tag
    // changes. The pinned keyed column directly diffs equal-length children
    // even when keys change, which reuses incompatible placeholder state.
    widget::column::with_children([body])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

/// The focus target of the card's editable buffer.
///
/// Derived from the card rather than minted, so it is the same id on every
/// rebuild of the view — a focus operation is delivered on the frame *after*
/// the one that asked for it, and an id that changed in between would address
/// nothing — and so two repository cards never contend for one focus target.
pub fn editor_focus_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.{card}.editor"))
}

/// Focus target of the rendered preview, which pages from the keyboard.
pub fn preview_focus_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.{card}.preview"))
}

/// The focus target of the comparison's text.
pub fn diff_focus_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.diff-text.{card}"))
}

/// Focus target of the find strip's query input, derived from the card for
/// the same reason [`editor_focus_id`] is: the focus operation the open
/// action returns is performed on a later frame than the one that asked for
/// it.
pub fn find_focus_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.{card}.find"))
}

pub fn replace_focus_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.{card}.replace"))
}

/// The field for a symbol's new name, over the symbol.
pub(super) fn rename_focus_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.{card}.rename"))
}

pub fn focus_restore_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.{card}.view"))
}

/// The toolbar control that opens the commands it has no room for.
pub fn toolbar_overflow_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.{card}.more"))
}

/// What that control opens, where the keyboard goes with it.
pub fn toolbar_overflow_content_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.{card}.more.content"))
}
fn branch_comparison_icon() -> widget::icon::Handle {
    static ICON: LazyLock<widget::icon::Handle> = LazyLock::new(|| {
        widget::icon::from_svg_bytes(&br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><g fill="none" stroke="black" stroke-width="1.7" stroke-linecap="round"><circle cx="6" cy="5" r="2"/><circle cx="6" cy="19" r="2"/><circle cx="18" cy="5" r="2"/><path d="M6 7v10M18 7c0 7-12 3-12 10"/></g></svg>"#[..]).symbolic(true)
    });
    ICON.clone()
}

/// The note that whitespace is ignored, which goes once it no longer is.
pub(super) fn whitespace_note_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.{card}.whitespace-note"))
}

/// The diff header's choice to ignore whitespace.
pub(super) fn whitespace_toggle_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("repository.{card}.ignore-whitespace"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExternalEditorCommand<'a>(CardId, &'a str);

/// An entry in the editor's context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorMenuCommand {
    Undo(CardId),
    Redo(CardId),
    Clipboard(CardId, ClipboardOp),
    Definition(CardId, Option<LspPosition>),
    References(CardId, Option<LspPosition>),
    ToggleComment(CardId),
    Format(CardId),
    Rename(CardId, Option<LspPosition>),
    Fixes(CardId, Option<LspPosition>),
}

impl widget::menu::Action for EditorMenuCommand {
    type Message = RepositoryAction;

    fn message(&self) -> RepositoryAction {
        match *self {
            Self::Undo(card) => RepositoryAction::Undo { card },
            Self::Redo(card) => RepositoryAction::Redo { card },
            Self::Clipboard(card, op) => RepositoryAction::Clipboard { card, op },
            Self::Definition(card, at) => RepositoryAction::Language {
                card,
                action: EditorLspAction::Definition(at),
            },
            Self::References(card, at) => RepositoryAction::Language {
                card,
                action: EditorLspAction::References(at),
            },
            Self::Format(card) => RepositoryAction::Language {
                card,
                action: EditorLspAction::Format,
            },
            Self::Rename(card, at) => refactor_action(card, RefactorAction::StartRename(at)),
            Self::Fixes(card, at) => refactor_action(card, RefactorAction::ListFixes(at)),
            Self::ToggleComment(card) => RepositoryAction::EditLines {
                card,
                edit: LineEdit::ToggleComment,
            },
        }
    }
}

fn refactor_action(card: CardId, action: RefactorAction) -> RepositoryAction {
    RepositoryAction::Language {
        card,
        action: EditorLspAction::Refactor(action),
    }
}

/// The editor's context menu: history, clipboard, and (when a language server
/// is attached) navigation actions, each showing the chord that does the same
/// thing.
/// While a Reload reads the file, `reading` leaves only the commands that
/// don't edit or query the reloaded buffer (Copy and Select all) available.
pub(super) fn editor_context_menu(
    card: CardId,
    document: &EditorDocument,
    reading: bool,
    has_lsp: bool,
    lsp_target: Option<LspPosition>,
) -> Vec<widget::menu::Tree<RepositoryAction>> {
    use widget::menu::{Item, KeyBind, key_bind::Modifier};
    let chord = |modifiers: &[Modifier], key: &str| KeyBind {
        modifiers: modifiers.to_vec(),
        key: iced::keyboard::Key::Character(key.into()),
    };
    let named = |modifiers: &[Modifier], key: iced::keyboard::key::Named| KeyBind {
        modifiers: modifiers.to_vec(),
        key: iced::keyboard::Key::Named(key),
    };
    let primary = if cfg!(target_os = "macos") {
        Modifier::Super
    } else {
        Modifier::Ctrl
    };
    let ctrl = [primary];
    let mut entries = vec![
        (
            "Undo",
            EditorMenuCommand::Undo(card),
            chord(&ctrl, "z"),
            !reading && document.history.can_undo(),
        ),
        (
            "Redo",
            EditorMenuCommand::Redo(card),
            chord(&[primary, Modifier::Shift], "z"),
            !reading && document.history.can_redo(),
        ),
        (
            "Cut",
            EditorMenuCommand::Clipboard(card, ClipboardOp::Cut),
            chord(&ctrl, "x"),
            !reading,
        ),
        (
            "Copy",
            EditorMenuCommand::Clipboard(card, ClipboardOp::Copy),
            chord(&ctrl, "c"),
            true,
        ),
        (
            "Paste",
            EditorMenuCommand::Clipboard(card, ClipboardOp::Paste),
            chord(&ctrl, "v"),
            !reading,
        ),
        (
            "Select all",
            EditorMenuCommand::Clipboard(card, ClipboardOp::SelectAll),
            chord(&ctrl, "a"),
            true,
        ),
    ];
    if document.indent_syntax().has_comments() {
        entries.push((
            "Toggle comment",
            EditorMenuCommand::ToggleComment(card),
            chord(&ctrl, "/"),
            !reading,
        ));
    }
    if has_lsp {
        entries.push((
            "Go to definition",
            EditorMenuCommand::Definition(card, lsp_target),
            named(&[], iced::keyboard::key::Named::F12),
            !reading,
        ));
        entries.push((
            "Find references",
            EditorMenuCommand::References(card, lsp_target),
            named(&[Modifier::Shift], iced::keyboard::key::Named::F12),
            !reading,
        ));
        entries.push((
            "Rename symbol",
            EditorMenuCommand::Rename(card, lsp_target),
            // F2 does it too, except where that renames the pane.
            named(&[Modifier::Shift], iced::keyboard::key::Named::F6),
            !reading,
        ));
        entries.push((
            "Quick fix",
            EditorMenuCommand::Fixes(card, lsp_target),
            chord(&ctrl, "."),
            !reading,
        ));
        entries.push((
            "Format file",
            EditorMenuCommand::Format(card),
            chord(&[Modifier::Alt, Modifier::Shift], "f"),
            !reading,
        ));
    }
    let key_binds = entries
        .iter()
        .map(|(_, command, chord, _)| (chord.clone(), *command))
        .collect::<HashMap<_, _>>();
    let mut items = Vec::with_capacity(entries.len() + 2);
    for (index, (label, command, _, enabled)) in entries.into_iter().enumerate() {
        if index == 2 || index == 6 {
            items.push(Item::Divider);
        }
        items.push(if enabled {
            Item::Button(label, None, command)
        } else {
            Item::ButtonDisabled(label, None, command)
        });
    }
    widget::menu::items(&key_binds, items)
}

impl widget::menu::Action for ExternalEditorCommand<'_> {
    type Message = RepositoryAction;

    fn message(&self) -> RepositoryAction {
        RepositoryAction::OpenExternal {
            card: self.0,
            editor_id: self.1.to_owned(),
        }
    }
}

fn toolbar_group<'a>(
    controls: Vec<Element<'a, RepositoryAction>>,
) -> Element<'a, RepositoryAction> {
    crate::ui_controls::toolbar_actions(controls)
}

/// Dedicated content toolbar, mounted separately from tabs and the scroll viewport.
pub fn selected_file_toolbar(
    card: CardId,
    runtime: &RepositoryRuntime,
) -> Option<Element<'_, RepositoryAction>> {
    selected_file_toolbar_with(
        card,
        runtime,
        None,
        &crate::shortcut_hints::EditorChords::default(),
        TabFocus::default(),
    )
}

/// [`selected_file_toolbar`] with a shell's own control group at its trailing
/// edge, such as a pull request review's file actions.
pub fn selected_file_toolbar_with<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    trailing: Option<Element<'a, RepositoryAction>>,
    chords: &crate::shortcut_hints::EditorChords,
    tab: TabFocus<'_>,
) -> Option<Element<'a, RepositoryAction>> {
    selected_file_toolbar_mapped_with(
        card,
        runtime,
        trailing,
        chords,
        tab,
        [false; 2],
        std::convert::identity,
    )
}

/// What a shell adds to the header of a pane's diff: the way through the
/// files the comparison belongs to, and the action that finishes with one.
#[derive(Debug, Clone)]
pub struct DiffReview<M> {
    pub stepper: Option<FileStepper<M>>,
    pub action: Option<ReviewAction<M>>,
    /// Whether stepping past the first or last change moves to another file
    /// when `stepper` is absent (for example in pull-request reviews and the
    /// standalone editor).
    pub files: [bool; 2],
}

/// Previous and next among the files a pane's comparison steps through.
#[derive(Debug, Clone)]
pub struct FileStepper<M> {
    /// Where the file is, such as "2 of 5 unstaged".
    pub position: String,
    /// The same said in full, for the tooltip and assistive technology.
    pub description: String,
    pub previous: Option<M>,
    pub next: Option<M>,
    pub previous_chord: Option<String>,
    pub next_chord: Option<String>,
}

/// The diff's primary action, such as staging the file.
#[derive(Debug, Clone)]
pub struct ReviewAction<M> {
    pub label: &'static str,
    /// Every label this slot can show, whose room it keeps so the header
    /// doesn't move as the label changes.
    pub labels: &'static [&'static str],
    pub message: Option<M>,
    /// What the tooltip says while the action can't be taken.
    pub disabled_reason: Option<String>,
    pub chord: Option<String>,
}

/// Compose shell actions into the file header while retaining the find strip
/// as a separate row. The shell owns its message type and its extra controls,
/// and says which chords it binds to the header's commands, and whether a step
/// past the file's first change and past its last goes on to another file.
pub fn selected_file_toolbar_mapped_with<'a, M: Clone + 'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    trailing: Option<Element<'a, M>>,
    chords: &crate::shortcut_hints::EditorChords,
    tab: TabFocus<'_>,
    files: [bool; 2],
    map: impl Fn(RepositoryAction) -> M + Clone + 'a,
) -> Option<Element<'a, M>> {
    file_chrome(card, runtime, trailing, chords, tab, None, files, map)
}

/// [`selected_file_toolbar_mapped_with`] for a shell that reviews changes:
/// while the pane shows a diff, a header under the toolbar holds the diff's
/// controls with `review`'s stepper and action, rather than the toolbar's
/// overflow.
pub fn selected_file_chrome_mapped_with<'a, M: Clone + 'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    trailing: Option<Element<'a, M>>,
    chords: &crate::shortcut_hints::EditorChords,
    tab: TabFocus<'_>,
    review: Option<DiffReview<M>>,
    map: impl Fn(RepositoryAction) -> M + Clone + 'a,
) -> Option<Element<'a, M>> {
    file_chrome(
        card, runtime, trailing, chords, tab, review, [false; 2], map,
    )
}

/// [`selected_file_chrome_mapped_with`], or without a `review` the toolbar
/// alone, whose own steps past the first change and past the last go on to
/// another file where `files` says so.
fn file_chrome<'a, M: Clone + 'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    trailing: Option<Element<'a, M>>,
    chords: &crate::shortcut_hints::EditorChords,
    tab: TabFocus<'_>,
    review: Option<DiffReview<M>>,
    files: [bool; 2],
    map: impl Fn(RepositoryAction) -> M + Clone + 'a,
) -> Option<Element<'a, M>> {
    let selected = runtime.selected.as_ref()?;
    // The diff's own controls move from the overflow to its header.
    let review = review.filter(|_| runtime.source_surface == SourceSurface::Diff);
    let in_header = review.is_some();
    let editing = runtime.source_surface == SourceSurface::Editor
        && runtime.markdown_mode == MarkdownMode::Edit;
    // A Reload keeps its buffer on screen, and the controls around it.
    let editable = matches!(
        runtime.document,
        DocumentState::Editable(_)
            | DocumentState::Loading {
                predecessor: Some(_)
            }
    );
    // A buffer reached through a symbolic link says so in the chrome, even in
    // a standalone window whose tab already names the file: the row the
    // reader clicked is not the file their keystrokes land in, and the file
    // list will report the save against the other name.
    let linked = runtime.linked_source();
    let title = (!runtime.standalone || linked.is_some()).then(|| {
        let file_name = |path: &Path| {
            path.file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned()
        };
        // A path is told apart by its end, so it gives way at its start.
        let one_line = |text: crate::ui_controls::FadeText<'static>| {
            text.edge(crate::ui_controls::FadeEdge::Start)
        };
        let mut label: Vec<Element<'_, RepositoryAction>> = Vec::new();
        let caption = linked.map(|source| {
            if runtime.standalone {
                format!(
                    "{} \u{2192} {}",
                    file_name(&selected.path),
                    file_name(source)
                )
            } else {
                format!("\u{2192} {}", file_name(source))
            }
        });
        let caption =
            caption.map(|caption| one_line(crate::ui_controls::FadeText::caption(caption)));
        if runtime.standalone {
            label.extend(caption.map(Element::from));
        } else {
            label.push(crate::file_icon::icon(&selected.path).into());
            let path = one_line(crate::ui_controls::fade_text(
                selected.path.to_string_lossy().into_owned(),
            ));
            // The path gives way to the caption when there is one; on its
            // own it fills the slot as it always has.
            label.push(match caption {
                Some(caption) => crate::ui_controls::trailing(path, caption, space::S),
                None => path.width(Length::Fill).into(),
            });
        }
        let tooltip = match linked {
            Some(source) => format!("{} \u{2192} {}", selected.path.display(), source.display()),
            None => selected.path.to_string_lossy().into_owned(),
        };
        widget::container(crate::interaction::tooltip(
            widget::row::with_children(label)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .width(Length::Fill),
            tooltip,
        ))
        .width(Length::Fill)
    });
    // Noneditable and failed files
    // still expose file information, so inspecting a binary diff is reversible.
    // Committed and pull-request diffs hold no document (`DocumentState::None`),
    // so they have no file-information surface to switch to.
    //
    // A file still on its way is shown as the text it almost always is, Edit
    // selected and nothing pressable, rather than as file information for a
    // moment.
    let opening = matches!(
        runtime.document,
        DocumentState::Loading { predecessor: None }
    );
    let has_editor_surface = !matches!(runtime.document, DocumentState::None);
    let mut controls: Vec<Element<'_, RepositoryAction>> = if has_editor_surface {
        let file_information = matches!(
            runtime.document,
            DocumentState::ReadOnly { .. }
                | DocumentState::Failed { .. }
                | DocumentState::Pdf { .. }
        );
        let preview = icon_button(
            Icon::Preview,
            if file_information {
                "View file information"
            } else {
                "Preview file"
            },
        )
        .selected(
            runtime.source_surface == SourceSurface::Editor
                && (!editable || !editing)
                && (file_information || runtime.offers_markdown_mode(true)),
        )
        .on_press_maybe(
            (if file_information {
                !runtime.is_saving()
            } else {
                runtime.can_apply_markdown_mode(true)
            })
            .then(|| {
                if file_information {
                    RepositoryAction::ApplySourceSurface { card, diff: false }
                } else {
                    RepositoryAction::ApplyMarkdownMode {
                        card,
                        preview: true,
                    }
                }
            }),
        );
        let preview = if editable {
            preview
        } else {
            preview.id(focus_restore_id(card))
        };
        let edit = icon_button(Icon::Edit, "Edit file")
            .selected((editable || opening) && editing)
            .on_press_maybe(runtime.can_apply_markdown_mode(false).then(|| {
                RepositoryAction::ApplyMarkdownMode {
                    card,
                    preview: false,
                }
            }));
        let edit = if editable {
            edit.id(focus_restore_id(card))
        } else {
            edit
        };
        let mut modes = vec![preview.into(), edit.into()];
        // A folder without Git has nothing to compare against, ever: an inactive
        // Diff there would only promise a view this pane can never open.
        if !runtime.directory_only {
            modes.push(
                icon_button(Icon::Diff, "View diff")
                    .selected(
                        runtime.source_surface == SourceSurface::Diff && runtime.can_show_diff(),
                    )
                    .on_press_maybe(
                        runtime
                            .can_show_diff()
                            .then(|| RepositoryAction::ApplySourceSurface { card, diff: true }),
                    )
                    .into(),
            );
        }
        vec![crate::ui_controls::segmented_controls(modes)]
    } else {
        Vec::new()
    };
    // File actions stay mounted whether or not they can run: an inactive
    // icon renders muted but keeps its tooltip, so the toolbar never jumps
    // around as edits, saves, and staging change what is available. What a
    // pane can never do, such as staging in a folder without Git, is absent.
    let mut document_actions = Vec::new();
    let mut note_save_as = None;
    // A file on its way keeps Discard and Save in place, inactive, so the
    // controls after them don't shift left and back as each file opens.
    if editable || matches!(runtime.document, DocumentState::Loading { .. }) {
        document_actions.push(
            icon_button(
                Icon::RevertFile,
                crate::interaction::RichTip::new("Discard unsaved edits").row(
                    crate::interaction::TipRow::shortcut(
                        "Undo restores them",
                        format!("{}+Z", cagents::settings::ModifierNames::CURRENT.primary),
                    ),
                ),
            )
            .on_press_maybe(
                runtime
                    .can_discard_edits()
                    .then(|| RepositoryAction::DiscardEdits { card }),
            )
            .into(),
        );
        // A note is saved from its buffer, so a write of it under way does
        // not hold Save as back.
        let save_as = (runtime.note && matches!(runtime.document, DocumentState::Editable(_)))
            .then_some(RepositoryAction::Save {
                card,
                overwrite: false,
            });
        controls.push(if runtime.note {
            icon_button(Icon::Save, "Save as…")
                .chord(chords.save.clone())
                .on_press_maybe(save_as.clone())
                .into()
        } else {
            icon_button(
                Icon::Save,
                if runtime.is_saving() {
                    "Saving file…"
                } else if runtime.is_dirty() {
                    "Save unsaved changes"
                } else {
                    "Save file"
                },
            )
            .chord(chords.save.clone())
            .selected(runtime.is_dirty())
            .on_press_maybe(runtime.can_save().then(|| RepositoryAction::Save {
                card,
                overwrite: false,
            }))
            .into()
        });
        // A note's only way to a file of its own is also listed by name
        // among the file actions, where a menu of them would put it.
        if runtime.note {
            note_save_as = Some(
                widget::button::text("Save as…")
                    .leading_icon(Icon::Save)
                    .on_press_maybe(save_as)
                    .into(),
            );
        }
    }
    // Stage and unstage follow the file the buffer is. On a symbolic link
    // that is the target's row, or nothing when that row has no changes.
    let subject = runtime.subject_file();
    let staged = subject.as_ref().is_some_and(|file| file.staged);
    let unstaged = subject.as_ref().is_some_and(|file| file.unstaged);
    let staging = if in_header {
        &[]
    } else {
        staging_choices(runtime)
    };
    for &(stage, icon, label) in staging {
        let has_changes = if stage { unstaged } else { staged };
        document_actions.push(
            icon_button(icon, label)
                .on_press_maybe(
                    (has_changes
                        && !runtime.mutation_refresh_pending
                        && !runtime.blocks_navigation())
                    .then(|| RepositoryAction::StageSelected { card, stage }),
                )
                .into(),
        );
    }
    if !document_actions.is_empty() {
        controls.push(toolbar_group(document_actions));
    }
    // Diff navigation follows the file it compares: view modes, file
    // actions, then diff scope.
    if !in_header {
        if !runtime.directory_only && !runtime.reviews_pull_request() {
            controls.push(diff_basis_controls(card, runtime, true));
        }
        if runtime.source_surface == SourceSurface::Diff {
            controls.push(
                widget::row::with_children(diff_review_controls(
                    card, runtime, chords, files, false,
                ))
                .spacing(crate::design::TOOLBAR_GROUP_SPACING)
                .align_y(Alignment::Center)
                .into(),
            );
        }
    }
    if editing && runtime.lsp_document.is_some() {
        let errors = runtime
            .language
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == crate::lsp::LspSeverity::Error)
            .count();
        let warnings = runtime
            .language
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == crate::lsp::LspSeverity::Warning)
            .count();
        controls.push(crate::interaction::tooltip(
            widget::button::custom(crate::design::caption(format!(
                "{errors} errors · {warnings} warnings"
            )))
            .name(format!(
                "Show problems: {errors} errors, {warnings} warnings"
            ))
            .class(crate::ui_controls::control_style(false, None))
            .on_press(RepositoryAction::Language {
                card,
                action: EditorLspAction::Diagnostics,
            }),
            "Show problems",
        ));
    }
    let mut secondary = Vec::new();
    if !runtime.standalone
        && let Some(editor) = runtime.external_editors.first()
    {
        let icon = |editor: &crate::sidebar::SidebarEditor| {
            if Path::new(&editor.icon).is_absolute() {
                widget::icon::from_path(PathBuf::from(&editor.icon))
            } else {
                widget::icon::from_name(editor.icon.clone()).handle()
            }
        };
        let button = icon_button(
            icon(editor),
            format!("Open in {} · right-click for other editors", editor.name),
        )
        .on_press_maybe(runtime.can_open_external().then(|| {
            RepositoryAction::OpenExternal {
                card,
                editor_id: editor.id.clone(),
            }
        }));
        if runtime.is_saving() {
            secondary.push(button.into());
        } else {
            let entries = runtime
                .external_editors
                .iter()
                .map(|editor| {
                    widget::menu::Item::Button(
                        editor.name.clone(),
                        Some(icon(editor)),
                        ExternalEditorCommand(card, editor.id.as_str()),
                    )
                })
                .collect();
            secondary.push(crate::interaction::context_menu(
                button,
                widget::menu::items(&HashMap::new(), entries),
            ));
        }
    }
    // The common commands stay visible. File, comparison, review and external
    // editor commands use a popover rather than clipping an icon rail.
    let primary_count = usize::from(has_editor_surface) + usize::from(editable);
    let mut overflow: Vec<_> = note_save_as.into_iter().collect();
    overflow.extend(controls.drain(primary_count.min(controls.len())..));
    overflow.extend(secondary);
    overflow.extend(language_choice(card, runtime));
    // Tab doing something other than indenting is a mode the reader turned
    // on, so it stays in sight while it lasts, out of the overflow, and
    // pressing it turns it off.
    if editing && editable && tab.moves {
        controls.push(crate::interaction::tooltip(
            widget::button::custom(crate::design::caption("Tab moves focus"))
                .name("Tab moves focus")
                .description("Press to make Tab indent again")
                .class(crate::ui_controls::control_style(true, None))
                .on_press(RepositoryAction::ToggleTabFocus { card }),
            crate::interaction::TipBody::from("Make Tab indent again").shortcut(
                tab.toggle
                    .map(|chord| crate::interaction::KeyChord::new(chord.to_owned())),
            ),
        ));
    }
    // A More that opens onto nothing would only look broken.
    if !overflow.is_empty() {
        let more = icon_button(Icon::More, "More file actions")
            .id(toolbar_overflow_id(card))
            .selected(runtime.toolbar_overflow_open)
            .on_press(RepositoryAction::ToggleToolbarOverflow { card });
        controls.push(crate::ui_controls::popover(
            more,
            runtime.toolbar_overflow_open.then(|| {
                widget::container(
                    widget::column::with_children(overflow)
                        .spacing(crate::design::TOOLBAR_GROUP_SPACING),
                )
                .id(toolbar_overflow_content_id(card))
                .padding(crate::design::TOOLBAR_INSET)
                .into()
            }),
            widget::popover::Position::Bottom,
            crate::ui_controls::Close::new(
                RepositoryAction::CloseToolbarOverflow { card },
                toolbar_overflow_id(card),
                move |opener| RepositoryAction::DismissToolbarOverflow { card, opener },
            ),
        ));
    }
    let actions = widget::row::with_children(controls)
        .spacing(crate::design::TOOLBAR_GROUP_SPACING)
        .align_y(Alignment::Center)
        .height(crate::design::HEADER_CONTENT_HEIGHT);
    let mut header = Vec::with_capacity(3);
    if let Some(title) = title {
        let title: Element<'a, RepositoryAction> = title.into();
        header.push(title.map(map.clone()));
    } else {
        header.push(iced::widget::Space::new().width(Length::Fill).into());
    }
    let actions: Element<'a, RepositoryAction> = actions.into();
    header.push(actions.map(map.clone()));
    header.extend(trailing);
    let toolbar = widget::container(
        widget::row::with_children(header)
            .spacing(crate::design::TOOLBAR_GROUP_SPACING)
            .align_y(Alignment::Center)
            .width(Length::Fill),
    )
    .padding([0.0, crate::design::TOOLBAR_INSET])
    .height(crate::design::HEADER_CONTENT_HEIGHT)
    .align_y(Alignment::Center)
    .width(Length::Fill);
    // The strip is mounted here rather than beside the buffer because it is
    // a subordinate row of this editor's chrome, not a surface of its own:
    // it must sit under the toolbar and directly above the text it searches.
    let mut rows = vec![toolbar.into()];
    if let Some(review) = review {
        rows.push(crate::design::horizontal_rule());
        rows.push(diff_header(card, runtime, review, chords, map.clone()));
    } else if let Some(notes) = diff_notes_strip(card, runtime) {
        rows.push(notes.map(map.clone()));
    }
    rows.extend(conflict_strip(card, runtime).map(|strip| strip.map(map.clone())));
    rows.extend(find_strip(card, runtime).map(|find| find.map(map)));
    // Pressing the note takes it away, and the keyboard with it.
    let noted = runtime.source_surface == SourceSurface::Diff
        && whitespace_note_label(runtime, in_header).is_some();
    let note = noted.then(|| whitespace_note_id(card));
    let choice = if in_header {
        whitespace_toggle_id(card)
    } else {
        toolbar_overflow_id(card)
    };
    Some(crate::interaction::focus_fallbacks(
        widget::column::with_children(rows).width(Length::Fill),
        vec![(note, choice)],
    ))
}

/// Below this width the diff header switches its labelled basis, layout,
/// option and hunk-navigation controls to compact icon buttons so narrow panes
/// keep every action reachable without clipping.
const DIFF_HEADER_COMPACT_WIDTH: f32 = 460.0;
/// Base single-line width of labelled diff review controls (mode, wrap,
/// ignore whitespace, hunk stepper and change counts), without basis tabs,
/// file stepper or primary action.
const DIFF_HEADER_BASE_WIDTH: f32 = 700.0;
/// Extra single-line width needed when the basis segmented control is shown.
const DIFF_HEADER_BASIS_WIDTH: f32 = 300.0;
/// Extra single-line width needed when a file stepper sits at the start.
const DIFF_HEADER_STEPPER_WIDTH: f32 = 240.0;
/// Extra single-line width needed when a primary or staging action sits at the
/// trailing edge.
const DIFF_HEADER_ACTION_WIDTH: f32 = 150.0;

/// The comparison whose notes belong beside its controls. Without lines to
/// show, the pane says it in their place.
fn noted_diff(runtime: &RepositoryRuntime) -> Option<&DiffModel> {
    runtime
        .diff_model()
        .filter(|model| !model.is_empty() || runtime.shows_unchanged_lines(model))
}

/// How many changes in whitespace a comparison leaves out of its counts.
pub(super) fn hidden_whitespace_note(runtime: &RepositoryRuntime) -> Option<String> {
    match noted_diff(runtime)?.hidden_whitespace() {
        0 => None,
        1 => Some("1 whitespace change hidden".to_owned()),
        hidden => Some(format!("{hidden} whitespace changes hidden")),
    }
}

/// The change of a file's mode, which none of its lines show.
pub(super) fn mode_note(runtime: &RepositoryRuntime) -> Option<&'static str> {
    noted_diff(runtime).and_then(mode_change)
}

/// What the [`whitespace_note`] of a diff says, if it has one. One without a
/// header says that whitespace is ignored even where that hides nothing.
fn whitespace_note_label(runtime: &RepositoryRuntime, in_header: bool) -> Option<String> {
    hidden_whitespace_note(runtime).or_else(|| {
        (runtime.diff_ignore_whitespace && !in_header).then(|| "Ignoring whitespace".to_owned())
    })
}

/// The room beside a [`whitespace_note`]'s words.
const NOTE_PADDING: f32 = space::S;

/// `label`, which says that whitespace is ignored, as the way to show it.
fn whitespace_note<'a>(
    card: CardId,
    runtime: &RepositoryRuntime,
    label: String,
) -> Element<'a, RepositoryAction> {
    crate::interaction::tooltip(
        widget::button::custom(crate::design::caption(label.clone()))
            .id(whitespace_note_id(card))
            .name(label)
            .description("Press to show whitespace changes")
            .class(crate::ui_controls::control_style(true, None))
            .padding([space::XXS, NOTE_PADDING])
            .on_press_maybe(runtime.can_change_diff_layout().then_some(
                RepositoryAction::SetDiffIgnoreWhitespace {
                    card,
                    ignore: false,
                },
            )),
        "Show whitespace",
    )
}

/// What a diff without a header of its own says under the toolbar, whose
/// overflow holds the diff's controls. Ignoring whitespace is a mode the
/// reader turned on, perhaps in another pane, so it stays in sight while it
/// lasts.
fn diff_notes_strip<'a>(
    card: CardId,
    runtime: &RepositoryRuntime,
) -> Option<Element<'a, RepositoryAction>> {
    if runtime.source_surface != SourceSurface::Diff {
        return None;
    }
    let mut notes: Vec<Element<'a, RepositoryAction>> = Vec::new();
    notes.extend(
        whitespace_note_label(runtime, false).map(|label| whitespace_note(card, runtime, label)),
    );
    notes.extend(mode_note(runtime).map(|note| crate::design::caption(note).into()));
    if notes.is_empty() {
        return None;
    }
    Some(
        widget::container(
            widget::row::with_children(notes)
                .spacing(crate::design::TOOLBAR_GROUP_SPACING)
                .align_y(Alignment::Center)
                .wrap()
                .vertical_spacing(space::S),
        )
        .padding(iced::Padding {
            top: 0.0,
            right: crate::design::TOOLBAR_INSET,
            bottom: space::S,
            left: crate::design::TOOLBAR_INSET,
        })
        .width(Length::Fill)
        .into(),
    )
}

/// The most of a marker's name a button shows.
const SIDE_NAME: usize = 24;

/// The conflicts of the text below: the choice of one the caret is in, the way
/// to the others, and once none is left, the way to say so to Git.
pub(super) fn conflict_strip<'a>(
    card: CardId,
    runtime: &RepositoryRuntime,
) -> Option<Element<'a, RepositoryAction>> {
    use crate::ui_controls::button;
    let (conflicts, revision, line) = runtime.shown_conflicts()?;
    let count = conflicts.whole.len();
    let within = conflicts.at(line);
    let said = match (within, count, conflicts.broken.first()) {
        (Some(index), ..) => format!(
            "Conflict {} of {count}, from line {}",
            index + 1,
            conflicts.whole[index].lines.start + 1
        ),
        (None, 0, None) => {
            "No conflict markers found. Check that the file has what you want from both sides."
                .to_owned()
        }
        (None, 0, Some(broken)) => format!(
            "Line {} has a conflict marker without its counterpart. Edit it by hand.",
            broken + 1
        ),
        (None, 1, _) => "1 conflict left".to_owned(),
        (None, count, _) => format!("{count} conflicts left"),
    };
    let mut row: Vec<Element<'a, RepositoryAction>> = vec![
        crate::design::body(said)
            .wrapping(iced::widget::text::Wrapping::Word)
            .into(),
    ];
    if let Some(index) = within {
        let [upper, lower] = &conflicts.whole[index].names;
        // Two sides called the same are told apart by where they are.
        let named = upper != lower;
        let choice = |label: String, description: String, keep| -> Element<'a, RepositoryAction> {
            button::secondary(label)
                .compact()
                .description(description)
                .on_press(RepositoryAction::KeepLines {
                    card,
                    revision,
                    conflict: index,
                    keep,
                })
                .into()
        };
        let side = |name: &str, place: &str, keep| {
            let label = if named && !name.is_empty() {
                format!("Keep {}", short_name(name))
            } else {
                format!("Keep {place}")
            };
            let of = if name.is_empty() {
                String::new()
            } else {
                format!(", from {name}")
            };
            choice(label, format!("Keep only the {place} lines{of}"), keep)
        };
        row.extend([
            side(upper, "upper", KeptLines::Upper),
            side(lower, "lower", KeptLines::Lower),
            choice(
                "Keep both".to_owned(),
                "Keep the upper lines, then the lower ones".to_owned(),
                KeptLines::Both,
            ),
        ]);
    }
    // Staging reads the file on disk, so unsaved edits must be saved first, and
    // staging a file that is gone from disk would delete it.
    let mark_resolved_action = (!runtime.is_dirty()
        && !runtime.deleted_on_disk()
        && runtime.selected_staging_selection(true).is_some())
    .then_some(RepositoryAction::StageSelected { card, stage: true });
    let mark_resolved_disabled_reason = if runtime.is_dirty() {
        Some("Save your edits before marking resolved")
    } else if runtime.is_saving() {
        Some("Waiting for the save to finish")
    } else if runtime.deleted_on_disk() {
        Some("Save the file before marking resolved")
    } else {
        None
    };
    let mark_resolved =
        |primary: bool, action: Option<RepositoryAction>| -> Element<'a, RepositoryAction> {
            let button = if primary {
                button::primary("Mark resolved")
            } else {
                button::secondary("Mark resolved")
            }
            .compact()
            .description("Stage the file as it is now")
            .on_press_maybe(action);
            match mark_resolved_disabled_reason {
                Some(reason) => button.disabled_reason(reason).into(),
                None => button.into(),
            }
        };
    if conflicts.is_empty() {
        row.push(if runtime.is_dirty() {
            button::primary("Save")
                .compact()
                .on_press_maybe(runtime.can_save().then_some(RepositoryAction::Save {
                    card,
                    overwrite: false,
                }))
                .into()
        } else {
            mark_resolved(true, mark_resolved_action)
        });
    } else {
        row.push(toolbar_group(vec![
            icon_button(Icon::ChevronUp, "Previous conflict")
                .on_press(RepositoryAction::PreviousChange { card })
                .into(),
            icon_button(Icon::ChevronDown, "Next conflict")
                .on_press(RepositoryAction::NextChange { card })
                .into(),
        ]));
        row.push(mark_resolved(false, mark_resolved_action));
    }
    Some(
        widget::container(
            widget::row::with_children(row)
                .spacing(crate::design::TOOLBAR_GROUP_SPACING)
                .align_y(Alignment::Center)
                .wrap()
                .vertical_spacing(space::S),
        )
        .padding(iced::Padding {
            top: 0.0,
            right: crate::design::TOOLBAR_INSET,
            bottom: space::S,
            left: crate::design::TOOLBAR_INSET,
        })
        .width(Length::Fill)
        .into(),
    )
}

fn short_name(name: &str) -> String {
    match name.char_indices().nth(SIDE_NAME) {
        Some((end, _)) => format!("{}…", name[..end].trim_end()),
        None => name.to_owned(),
    }
}

fn header_has_standalone_staging(runtime: &RepositoryRuntime) -> bool {
    runtime.standalone
        && matches!(
            runtime.diff_basis,
            DiffBasis::IndexToWorktree | DiffBasis::HeadToIndex
        )
        && !staging_choices(runtime).is_empty()
}

/// The width from which the diff header is one line, with its notes.
pub(super) fn diff_header_one_line(
    runtime: &RepositoryRuntime,
    has_stepper: bool,
    has_action: bool,
) -> f32 {
    let room = |note: &str, padding: f32| {
        crate::design::TOOLBAR_GROUP_SPACING
            + crate::design::caption_width_bound(note)
            + 2.0 * padding
    };
    let basis = if !runtime.directory_only && !runtime.reviews_pull_request() {
        DIFF_HEADER_BASIS_WIDTH
    } else {
        0.0
    };
    let stepper = if has_stepper {
        DIFF_HEADER_STEPPER_WIDTH
    } else {
        0.0
    };
    let action = if has_action || header_has_standalone_staging(runtime) {
        DIFF_HEADER_ACTION_WIDTH
    } else {
        0.0
    };
    DIFF_HEADER_BASE_WIDTH
        + basis
        + stepper
        + action
        + hidden_whitespace_note(runtime).map_or(0.0, |note| room(&note, NOTE_PADDING))
        + mode_note(runtime).map_or(0.0, |note| room(note, 0.0))
}

/// What happened to a file that can now be run, or no longer can.
fn mode_change(model: &DiffModel) -> Option<&'static str> {
    match (model.absent, model.executable) {
        ([false, false], [false, true]) => Some("Now executable"),
        ([false, false], [true, false]) => Some("No longer executable"),
        _ => None,
    }
}

/// The header of a pane's diff: where the file is among its changes and the
/// way to the others, what it is compared against, its size, the way
/// through its hunks, and what finishes with it.
pub(super) fn diff_header<'a, M: Clone + 'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    review: DiffReview<M>,
    chords: &crate::shortcut_hints::EditorChords,
    map: impl Fn(RepositoryAction) -> M + Clone + 'a,
) -> Element<'a, M> {
    let chords = chords.clone();
    crate::ui_controls::responsive(move |size| {
        let stepper = review.stepper.clone().map(|stepper| {
            let label = crate::interaction::tooltip(
                crate::design::caption(stepper.position.clone()),
                stepper.description.clone(),
            );
            crate::ui_controls::toolbar_actions(vec![
                icon_button(Icon::ChevronLeft, "Previous changed file")
                    .dense()
                    .chord(stepper.previous_chord.clone())
                    .on_press_maybe(stepper.previous.clone())
                    .into(),
                icon_button(Icon::ChevronRight, "Next changed file")
                    .dense()
                    .chord(stepper.next_chord.clone())
                    .on_press_maybe(stepper.next.clone())
                    .into(),
                // After the buttons, which its length would otherwise move.
                label,
            ])
        });
        let action: Option<Element<'a, M>> = review
            .action
            .clone()
            .map(|action| {
                let button = crate::ui_controls::button::primary(action.label)
                    .keep_room_for(action.labels.iter().copied())
                    .compact()
                    // It is back as soon as Git is done, and the keyboard with it.
                    .focus_stop(true)
                    .on_press_maybe(action.message.clone());
                let button = match action.disabled_reason.clone() {
                    Some(reason) => button.disabled_reason(reason),
                    None => button,
                };
                match action.chord.clone() {
                    Some(chord) if action.message.is_some() => crate::interaction::tooltip(
                        button,
                        crate::interaction::RichTip::new(action.label).shortcut(chord),
                    ),
                    _ => button.into(),
                }
            })
            .or_else(|| {
                if !header_has_standalone_staging(runtime) {
                    return None;
                }
                let stage = runtime.diff_basis == DiffBasis::IndexToWorktree;
                let subject = runtime.subject_file();
                let has_changes = subject
                    .as_ref()
                    .is_some_and(|file| if stage { file.unstaged } else { file.staged });
                let (label, name, empty_reason) = if stage {
                    (
                        "Stage file",
                        "Stage file changes",
                        "This file has no unstaged changes",
                    )
                } else {
                    (
                        "Unstage file",
                        "Unstage file changes",
                        "This file has no staged changes",
                    )
                };
                let disabled_reason = if runtime.mutation_refresh_pending {
                    Some("Waiting for Git to finish the last change")
                } else if runtime.blocks_navigation() {
                    Some("Save or discard your edits first")
                } else if !has_changes {
                    Some(empty_reason)
                } else {
                    None
                };
                let mut button = crate::ui_controls::button::secondary(label)
                    .name(name)
                    .compact()
                    .on_press_maybe(
                        disabled_reason
                            .is_none()
                            .then(|| RepositoryAction::StageSelected { card, stage }),
                    );
                if let Some(reason) = disabled_reason {
                    button = button.disabled_reason(reason);
                }
                Some(Element::from(button).map(map.clone()))
            });
        let labelled = size.width >= DIFF_HEADER_COMPACT_WIDTH;
        let mut comparison: Vec<Element<'a, RepositoryAction>> = Vec::new();
        if !runtime.directory_only && !runtime.reviews_pull_request() {
            comparison.push(diff_basis_controls(card, runtime, labelled));
        }
        // Past the file's last change is the next file.
        let files = (review.stepper.as_ref()).map_or(review.files, |files| {
            [files.previous.is_some(), files.next.is_some()]
        });
        comparison.extend(diff_review_controls(
            card, runtime, &chords, files, labelled,
        ));
        comparison.extend(
            whitespace_note_label(runtime, true).map(|note| whitespace_note(card, runtime, note)),
        );
        comparison.extend(mode_note(runtime).map(|note| crate::design::caption(note).into()));
        let comparison = widget::row::with_children(comparison)
            .spacing(crate::design::TOOLBAR_GROUP_SPACING)
            .align_y(Alignment::Center);
        let spacer = || -> Element<'a, M> { iced::widget::Space::new().width(Length::Fill).into() };
        let line = |children: Vec<Element<'a, M>>| -> Element<'a, M> {
            widget::container(
                widget::row::with_children(children)
                    .spacing(crate::design::TOOLBAR_GROUP_SPACING)
                    .align_y(Alignment::Center)
                    .width(Length::Fill),
            )
            .padding([0.0, crate::design::TOOLBAR_INSET])
            .height(crate::design::HEADER_CONTENT_HEIGHT)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .into()
        };
        let one_line = diff_header_one_line(runtime, stepper.is_some(), review.action.is_some());
        if size.width >= one_line {
            let mut children: Vec<Element<'a, M>> = stepper.into_iter().collect();
            let comparison: Element<'a, RepositoryAction> = comparison.into();
            children.push(comparison.map(map.clone()));
            children.push(spacer());
            children.extend(action);
            line(children)
        } else {
            let first = (stepper.is_some() || action.is_some()).then(|| {
                let mut first: Vec<Element<'a, M>> = stepper.into_iter().collect();
                first.push(spacer());
                first.extend(action);
                line(first)
            });
            // The narrowest pane is narrower than these controls together, so
            // a group that does not fit goes to the next line whole.
            let comparison: Element<'a, RepositoryAction> = comparison
                .wrap()
                .vertical_spacing(crate::design::space::S)
                .into();
            let comparison = widget::container(comparison.map(map.clone()))
                .padding(iced::Padding {
                    top: if first.is_some() {
                        0.0
                    } else {
                        crate::design::space::S
                    },
                    right: crate::design::TOOLBAR_INSET,
                    bottom: crate::design::space::S,
                    left: crate::design::TOOLBAR_INSET,
                })
                .width(Length::Fill);
            widget::column::with_children(first.into_iter().chain([comparison.into()]))
                .width(Length::Fill)
                .into()
        }
    })
    .height(Length::Shrink)
    .into()
}

/// Stage and unstage, where the pane has an index to move the file's changes
/// into and out of: not in a folder without Git, and not in a pull request
/// review, whose changes are commits rather than the worktree's.
pub(super) fn staging_choices(
    runtime: &RepositoryRuntime,
) -> &'static [(bool, Icon, &'static str)] {
    if runtime.directory_only || runtime.reviews_pull_request() {
        &[]
    } else {
        &[
            (true, Icon::Plus, "Stage file changes"),
            (false, Icon::Minus, "Unstage file changes"),
        ]
    }
}

/// "Language" for a buffer its name does not type: whether its preview and
/// highlighting follow its content, or the language the reader settled on.
pub(super) fn language_choice(
    card: CardId,
    runtime: &RepositoryRuntime,
) -> Option<Element<'_, RepositoryAction>> {
    let (markdown, chosen) = runtime.language_offer()?;
    let enabled = !runtime.is_saving();
    // While a choice stands, the buffer reads as the choice rather than as
    // what was detected, so only Automatic itself can say what that is.
    let automatic = match chosen {
        None if markdown => "Detect from the content (now Markdown)",
        None => "Detect from the content (now plain text)",
        Some(_) => "Detect from the content",
    };
    let choices = [
        (None, "Automatic", automatic),
        (
            Some(DocumentLanguage::Markdown),
            "Markdown",
            "Always Markdown",
        ),
        (
            Some(DocumentLanguage::PlainText),
            "Plain text",
            "Always plain text",
        ),
    ];
    let buttons = choices
        .into_iter()
        .map(|(language, label, tooltip)| {
            let selected = chosen == language;
            crate::ui_controls::Segment::new(label, selected)
                .name(format!("Language: {label}"))
                .tooltip(tooltip)
                .on_press_maybe(
                    enabled.then_some(RepositoryAction::ChooseLanguage { card, language }),
                )
        })
        .collect();
    Some(
        widget::row::with_children(vec![
            crate::design::caption("Language").into(),
            crate::ui_controls::segmented_compact(buttons),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center)
        .into(),
    )
}

/// The find strip, while find is open over a buffer that is on screen.
pub(super) fn find_strip<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
) -> Option<Element<'a, RepositoryAction>> {
    if !runtime.find_is_shown() {
        return None;
    }
    let loading = runtime.committed_diff_loading();
    // Over the preview or a comparison there is nothing to replace, and no
    // buffer selection to search within.
    let diff = loading || runtime.diff_text_visible();
    let buffer = !diff && !runtime.preview_surface_visible();
    let (index, total, error, searching) = if diff {
        let find = &runtime.diff_find;
        let searching = loading || find.searching();
        (find.current(), find.total(), find.error(), searching)
    } else if !buffer {
        let find = &runtime.preview_find;
        (find.current(), find.total(), find.error(), false)
    } else {
        (
            runtime.find_index,
            runtime.find_total,
            runtime.find_error.as_deref(),
            runtime.find_cache.as_ref() != runtime.wanted_find().as_ref(),
        )
    };
    let matched = total != 0;
    let has_editor_results = runtime.has_editor_results();
    let mut row: Vec<Element<'a, RepositoryAction>> = Vec::new();
    if buffer {
        row.push(
            icon_button(Icon::Search, "Find and replace")
                .selected(runtime.replace_open)
                .on_press(RepositoryAction::ToggleReplace { card })
                .into(),
        );
    }
    row.push(crate::interaction::focused_key(
        crate::ui_controls::field::search(
            if diff {
                "Find in changes"
            } else {
                "Find in file"
            },
            &runtime.find_query,
        )
        .id(find_focus_id(card))
        .on_input(move |query| RepositoryAction::FindQueryChanged { card, query })
        .on_focus(RepositoryAction::FindInputFocus {
            card,
            focused: true,
        })
        .on_unfocus(RepositoryAction::FindInputFocus {
            card,
            focused: false,
        })
        .width(Length::Fill),
        move |event| {
            let keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(key),
                modifiers,
                ..
            } = event
            else {
                return None;
            };
            match key {
                keyboard::key::Named::Escape => Some(if has_editor_results {
                    RepositoryAction::Language {
                        card,
                        action: EditorLspAction::Dismiss,
                    }
                } else {
                    RepositoryAction::CloseFind { card }
                }),
                keyboard::key::Named::Enter
                    if !modifiers.control() && !modifiers.alt() && !modifiers.logo() =>
                {
                    Some(if modifiers.shift() {
                        RepositoryAction::FindPrevious { card }
                    } else {
                        RepositoryAction::FindNext { card }
                    })
                }
                _ => None,
            }
        },
    ));
    // A count is read off the cache the search filled in; an empty query has
    // not searched for anything and says nothing rather than "No results".
    if !runtime.find_query.is_empty() {
        row.push(
            crate::design::caption(if error.is_some() {
                "Invalid expression".into()
            } else if searching {
                "Searching…".to_owned()
            } else if matched {
                format!("{} of {}", index + 1, total)
            } else {
                "No results".to_owned()
            })
            .into(),
        );
    }
    for (icon, label, action) in [
        (
            Icon::ChevronUp,
            crate::interaction::find_tips::previous(),
            RepositoryAction::FindPrevious { card },
        ),
        (
            Icon::ChevronDown,
            crate::interaction::find_tips::next(),
            RepositoryAction::FindNext { card },
        ),
    ] {
        row.push(
            icon_button(icon, label)
                .on_press_maybe(matched.then_some(action))
                .into(),
        );
    }
    row.push(
        icon_button(Icon::Close, crate::interaction::find_tips::close())
            .on_press(RepositoryAction::CloseFind { card })
            .into(),
    );
    let find = widget::row::with_children(row)
        .spacing(space::S)
        .align_y(Alignment::Center)
        .width(Length::Fill);
    let mut strips: Vec<Element<'a, RepositoryAction>> = vec![find.into()];
    let mut options = vec![crate::ui_controls::find_options(
        runtime.find_options.case_sensitive,
        runtime.find_options.regex,
        runtime.find_options.whole_word,
        move |option, enabled| RepositoryAction::FindOptionsChanged {
            card,
            option,
            enabled,
        },
    )];
    if !buffer {
        strips.push(
            widget::row::with_children(options)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
        );
        if let Some(error) = error {
            strips.push(find_error(error));
        }
        return Some(
            widget::container(widget::column::with_children(strips))
                .padding([0.0, space::M])
                .width(Length::Fill)
                .into(),
        );
    }
    let selection_enabled =
        runtime.find_selection.is_some() || runtime.find_selection_candidate.is_some();
    let selection =
        crate::ui_controls::field::checkbox(runtime.find_selection.is_some()).label("Selection");
    options.push(if selection_enabled {
        selection
            .on_toggle(move |enabled| RepositoryAction::FindSelectionChanged { card, enabled })
            .tip("Search the selection captured when enabled")
    } else {
        // Nothing is selected to search within.
        crate::interaction::disabled_tooltip(
            selection.description(FIND_SELECTION_UNAVAILABLE),
            FIND_SELECTION_UNAVAILABLE,
        )
    });
    strips.push(
        widget::row::with_children(options)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into(),
    );
    if let Some(error) = error {
        strips.push(find_error(error));
    }
    if runtime.find_replacement.is_some() {
        strips.push(
            widget::text::body("Preparing replacements… You can keep editing to cancel.")
                .size(12)
                .into(),
        );
    }
    if runtime.replace_open {
        strips.push(
            widget::row::with_children(vec![
                crate::interaction::focused_key(
                    crate::ui_controls::field::text("Replace with", &runtime.replace_query)
                        .id(replace_focus_id(card))
                        .on_focus(RepositoryAction::ReplaceInputFocus { card })
                        .on_input(move |query| RepositoryAction::ReplaceQueryChanged {
                            card,
                            query,
                        })
                        .width(Length::Fill),
                    move |event| replace_field_key(card, has_editor_results, event),
                ),
                {
                    let preserve =
                        crate::ui_controls::field::checkbox(runtime.replace_preserve_case)
                            .label("Preserve case");
                    if runtime.find_options.regex {
                        crate::interaction::disabled_tooltip(
                            preserve.description(PRESERVE_CASE_UNAVAILABLE),
                            PRESERVE_CASE_UNAVAILABLE,
                        )
                    } else {
                        preserve
                            .on_toggle(move |enabled| RepositoryAction::PreserveCaseChanged {
                                card,
                                enabled,
                            })
                            .tip("Keep each matched word's upper, lower or title case")
                    }
                },
                crate::interaction::tooltip(
                    crate::ui_controls::button::secondary("Replace").on_press_maybe(
                        (matched && !runtime.is_saving() && runtime.find_replacement.is_none())
                            .then_some(RepositoryAction::ReplaceMatch { card, all: false }),
                    ),
                    crate::interaction::find_tips::replace(),
                ),
                crate::interaction::tooltip(
                    crate::ui_controls::button::secondary("Replace all").on_press_maybe(
                        (matched && !runtime.is_saving() && runtime.find_replacement.is_none())
                            .then_some(RepositoryAction::ReplaceMatch { card, all: true }),
                    ),
                    crate::interaction::find_tips::replace_all(),
                ),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into(),
        );
    }
    Some(
        widget::container(widget::column::with_children(strips))
            .padding([0.0, space::M])
            .width(Length::Fill)
            .into(),
    )
}

/// Keys the Replace field answers while it has the keyboard: Enter replaces
/// the current match, Ctrl+Enter or Ctrl+Alt+Enter (Cmd on macOS) replaces
/// every match, Shift+Enter steps back like it does in the Find field, and
/// Escape closes Find.
pub(super) fn replace_field_key(
    card: CardId,
    has_editor_results: bool,
    event: &keyboard::Event,
) -> Option<RepositoryAction> {
    let keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(key),
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    match key {
        keyboard::key::Named::Escape => Some(if has_editor_results {
            RepositoryAction::Language {
                card,
                action: EditorLspAction::Dismiss,
            }
        } else {
            RepositoryAction::CloseFind { card }
        }),
        keyboard::key::Named::Enter if modifiers.shift() => {
            (!modifiers.control() && !modifiers.alt() && !modifiers.logo())
                .then_some(RepositoryAction::FindPrevious { card })
        }
        keyboard::key::Named::Enter if modifiers.control() || modifiers.logo() => {
            Some(RepositoryAction::ReplaceMatch { card, all: true })
        }
        keyboard::key::Named::Enter if !modifiers.alt() => {
            Some(RepositoryAction::ReplaceMatch { card, all: false })
        }
        _ => None,
    }
}

pub(super) fn find_error<'a>(error: &str) -> Element<'a, RepositoryAction> {
    widget::text::body(format!("Find: {error}"))
        .size(12)
        .class(cosmic::theme::Text::Custom(crate::design::destructive_text))
        .into()
}

fn selected_file_view<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    review: Option<&'a crate::pull_request_review::State>,
    tab: TabFocus<'_>,
) -> Element<'a, RepositoryAction> {
    match runtime.source_surface {
        SourceSurface::Editor => editor_surface(card, runtime, tab),
        SourceSurface::Diff => {
            let surface = diff_surface(card, runtime, review);
            match review.and_then(|review| shown_part_strip(card, runtime, review)) {
                Some(strip) => widget::column::with_children([strip, surface]).into(),
                None => surface,
            }
        }
    }
}

/// Says that a file under review was viewed before, and which of its changes
/// are shown, with the way to the others.
fn shown_part_strip<'a>(
    card: CardId,
    runtime: &RepositoryRuntime,
    review: &crate::pull_request_review::State,
) -> Option<Element<'a, RepositoryAction>> {
    use crate::pull_request_review::{Action, ShownPart};
    let path = &runtime.selected.as_ref()?.path;
    let shown = review.shown_part(path, &runtime.diff_basis)?;
    let path = RepoPath::parse(path).ok()?;
    let (said, offer) = match shown {
        ShownPart::Comparing => ("The pull request changed. Reading what’s new…", None),
        ShownPart::SinceViewed => (
            "Showing only what changed since you viewed this file.",
            Some(("Show all changes", Action::ShowWhole { path, whole: true })),
        ),
        ShownPart::Whole => (
            "Changed since you viewed it.",
            Some((
                "Show only what changed",
                Action::ShowWhole { path, whole: false },
            )),
        ),
        ShownPart::OnlyWhole(why) => (why, None),
        ShownPart::Earlier => (
            "The pull request has changed since this version.",
            Some(("Show the current one", Action::SelectFile(path))),
        ),
    };
    Some(
        widget::container(
            widget::row::with_children(std::iter::once(crate::design::caption(said).into()).chain(
                offer.map(|(offer, action)| {
                    crate::ui_controls::button::secondary(offer)
                        .compact()
                        .on_press(RepositoryAction::Review { card, action })
                        .into()
                }),
            ))
            .spacing(space::S)
            .align_y(Alignment::Center)
            .wrap(),
        )
        .padding([space::XS, crate::design::TOOLBAR_INSET])
        .width(Length::Fill)
        .into(),
    )
}

pub(super) fn local_file_error_detail(path: &Path, error: impl std::fmt::Display) -> String {
    format!("{} on this device: {error}", path.display())
}

pub(super) fn editor_surface<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    tab: TabFocus<'_>,
) -> Element<'a, RepositoryAction> {
    let content = match &runtime.document {
        DocumentState::None => information_state("No file selected", empty_file_hint(runtime)),
        // A Reload keeps the buffer it may replace on screen, as it was,
        // until the file is read: the reader's place and the editor's
        // layout stay put rather than flashing through a spinner.
        DocumentState::Loading {
            predecessor: Some(document),
        } => editable_document_view(card, runtime, document, tab),
        DocumentState::Loading { predecessor: None } => loading(),
        DocumentState::Failed { path, message } => {
            let name = path.file_name().unwrap_or(path.as_os_str());
            let failed = crate::ui_controls::placeholder(format!(
                "Could not open {}",
                name.to_string_lossy()
            ))
            .icon(Icon::Info)
            .detail(message.as_str());
            // Its device may only have been out of reach.
            if runtime.files_on_device() {
                failed
                    .action(
                        crate::ui_controls::button::secondary("Retry")
                            .description("Read the file again")
                            .on_press(RepositoryAction::ReadAgain { card }),
                    )
                    .into()
            } else {
                failed.into()
            }
        }
        // Most often a folder, which a link names just as it does a file.
        DocumentState::ReadOnly {
            path,
            reason: ReadOnlyReason::NotRegularFile,
        } if runtime.files_on_device() => crate::ui_controls::placeholder(format!(
            "{} isn't a file",
            path.file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
        ))
        .icon(Icon::Info)
        .detail("If it is a folder, Device files shows what is in it.")
        .action(
            crate::ui_controls::button::secondary("Open in Device files").on_press(
                RepositoryAction::OpenInDeviceFiles {
                    card,
                    path: runtime.descriptor.worktree.join(path),
                },
            ),
        )
        .into(),
        DocumentState::ReadOnly { path, reason } => read_only_state(path, reason),
        DocumentState::Editable(document) => editable_document_view(card, runtime, document, tab),
        DocumentState::Image {
            image,
            file_bytes,
            zoom,
            source: _,
        } => image_document_view(card, image, *file_bytes, *zoom),
        DocumentState::Pdf {
            source: _,
            path: _,
            pages,
            page,
            tone,
            zoom,
            handle,
            width,
            height,
            points_wide,
            rendering,
            message,
            chosen_tone: _,
        } => pdf_document_view(
            card,
            *pages,
            PdfView {
                page: *page,
                tone: *tone,
                zoom: *zoom,
            },
            handle,
            *width,
            *height,
            *points_wide,
            rendering.is_some(),
            message,
        ),
    };
    // The content first, so a notice under it never moves its text.
    let mut rows = vec![content];
    if let Some(error) = runtime.document_watch.as_ref().and_then(FileWatch::error) {
        rows.push(
            widget::row::with_children(vec![
                crate::design::body(format!("Live updates unavailable: {error}"))
                    .width(Length::Fill)
                    .into(),
                icon_button(Icon::Refresh, "Retry live updates")
                    .on_press(RepositoryAction::RetryDocumentWatch { card })
                    .into(),
            ])
            .spacing(space::S)
            .into(),
        );
    }
    widget::column::with_children(rows)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

/// A raster or SVG image with fit/zoom controls, visible dimensions, and
/// seamless GPU-safe tiled rendering.
fn image_document_view<'a>(
    card: CardId,
    image: &'a crate::image_surface::TiledImage,
    file_bytes: u64,
    zoom: crate::editor::ImageZoom,
) -> Element<'a, RepositoryAction> {
    let metadata = if file_bytes > 0 {
        format!(
            "{} × {} · {}",
            image.width,
            image.height,
            crate::image_surface::format_byte_size(file_bytes)
        )
    } else {
        format!("{} × {}", image.width, image.height)
    };

    let mode_button = |label: &'static str,
                       tip: &'static str,
                       target: crate::editor::ImageZoom|
     -> Element<'a, RepositoryAction> {
        let selected = zoom == target;
        crate::interaction::tooltip(
            widget::button::custom(
                widget::container(
                    crate::design::caption(label).wrapping(iced::widget::text::Wrapping::None),
                )
                .height(Length::Fill)
                .align_y(Alignment::Center),
            )
            .padding([0.0, space::S])
            .height(crate::design::COMPACT_CONTROL_SIZE)
            .class(crate::ui_controls::control_style(selected, None))
            .on_press(RepositoryAction::ImageZoom { card, zoom: target }),
            tip,
        )
    };

    let modes = crate::ui_controls::segmented_controls(vec![
        mode_button(
            "Fit",
            "Fit entire image in view",
            crate::editor::ImageZoom::Fit,
        ),
        mode_button(
            "Fit width",
            "Fit image width to the pane and scroll vertically",
            crate::editor::ImageZoom::FitWidth,
        ),
        mode_button(
            "100%",
            "View at actual pixel size (100%)",
            crate::editor::ImageZoom::actual(),
        ),
    ]);

    let step = |to: Option<crate::editor::ImageZoom>, glyph: Icon, label: &'static str| {
        icon_button(glyph, label)
            .on_press_maybe(to.map(|zoom| RepositoryAction::ImageZoom { card, zoom }))
    };

    let controls: Vec<Element<'a, RepositoryAction>> = vec![
        crate::design::caption(metadata)
            .width(Length::Fill)
            .wrapping(iced::widget::text::Wrapping::None)
            .into(),
        modes,
        step(zoom.smaller(), Icon::ZoomOut, "Zoom out").into(),
        crate::interaction::tooltip(
            widget::container(
                crate::design::body(zoom.label())
                    .width(Length::Fill)
                    .center(),
            )
            .width(Length::Fixed(ZOOM_LABEL_WIDTH)),
            "Current image zoom",
        ),
        step(zoom.larger(), Icon::ZoomIn, "Zoom in").into(),
        icon_button(
            Icon::Copy,
            crate::interaction::RichTip::new("Copy image").shortcut(format!(
                "{}+C",
                cagents::settings::ModifierNames::CURRENT.primary
            )),
        )
        .on_press(RepositoryAction::CopyImage { card })
        .into(),
    ];

    widget::column::with_children(vec![
        widget::container(
            widget::row::with_children(controls)
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .width(Length::Fill),
        )
        .padding([0.0, space::M])
        .height(crate::design::DENSE_ROW_HEIGHT)
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .into(),
        crate::interaction::context_menu_lazy(image_surface_view(image.clone(), zoom), move || {
            image_context_menu(card)
        }),
    ])
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

/// The image's context menu entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CopyImageCommand(CardId);

impl widget::menu::Action for CopyImageCommand {
    type Message = RepositoryAction;

    fn message(&self) -> RepositoryAction {
        RepositoryAction::CopyImage { card: self.0 }
    }
}

/// Copy image, with the chord that does the same over the focused pane, as
/// the chat's image menu offers it. Where the clipboard cannot hold image
/// data, choosing it says why, which a disabled entry could not.
fn image_context_menu(card: CardId) -> Vec<widget::menu::Tree<RepositoryAction>> {
    use widget::menu::{Item, KeyBind, key_bind::Modifier};
    let command = CopyImageCommand(card);
    let key_binds = HashMap::from([(
        KeyBind {
            modifiers: vec![if cfg!(target_os = "macos") {
                Modifier::Super
            } else {
                Modifier::Ctrl
            }],
            key: iced::keyboard::Key::Character("c".into()),
        },
        command,
    )]);
    widget::menu::items(&key_binds, vec![Item::Button("Copy image", None, command)])
}

fn image_surface_view(
    image: crate::image_surface::TiledImage,
    zoom: crate::editor::ImageZoom,
) -> Element<'static, RepositoryAction> {
    let surface = crate::image_surface::TiledImageSurface::new(image, zoom);
    match zoom {
        crate::editor::ImageZoom::Fit => widget::container(surface)
            .padding(space::M)
            .width(Length::Fill)
            .height(Length::Fill)
            .into(),
        crate::editor::ImageZoom::FitWidth => {
            let sheet = widget::container(surface)
                .padding(crate::design::with_vertical_rail(iced::Padding::from(
                    crate::design::BORDER_WIDTH,
                )))
                .width(Length::Fill);
            widget::container(
                widget::scrollable(sheet)
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        crate::design::scrollbar(),
                    ))
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
            .padding(space::M)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
        }
        crate::editor::ImageZoom::Scaled(_) => {
            let sheet = widget::container(surface).padding(crate::design::with_both_rails(
                iced::Padding::from(crate::design::BORDER_WIDTH),
            ));
            widget::container(
                widget::scrollable(sheet)
                    .direction(iced::widget::scrollable::Direction::Both {
                        vertical: crate::design::scrollbar(),
                        horizontal: crate::design::scrollbar(),
                    })
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
            .padding(space::M)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
        }
    }
}

/// A paged document: the page, and the controls for moving through it.
///
/// The page counter is a label rather than a field because a reader turning
/// pages wants the next one, not a number entry; `Home` and `End` reach the
/// ends in one press through the first and last controls.
#[allow(clippy::too_many_arguments)]
pub(super) fn pdf_document_view<'a>(
    card: CardId,
    pages: usize,
    view: PdfView,
    handle: &iced::widget::image::Handle,
    width: u32,
    height: u32,
    points_wide: f32,
    rendering: bool,
    message: &'a Option<String>,
) -> Element<'a, RepositoryAction> {
    let PdfView { page, tone, zoom } = view;
    let inverted = matches!(tone, crate::editor::PdfTone::Inverted { .. });
    let turn = |to: usize, glyph: Icon, label: &'static str, enabled: bool| {
        icon_button(glyph, label).on_press_maybe(enabled.then(|| RepositoryAction::PdfPage {
            card,
            page: to,
            tone,
            zoom,
        }))
    };
    // A one-page document has no pages to turn, so it draws no "1 / 1"
    // among four controls that could never be pressed.
    let mut controls: Vec<Element<'a, RepositoryAction>> = Vec::with_capacity(12);
    if pages > 1 {
        controls.extend([
            turn(0, Icon::First, "First page", page > 0).into(),
            turn(
                page.saturating_sub(1),
                Icon::ChevronLeft,
                "Previous page",
                page > 0,
            )
            .into(),
            crate::design::body(format!("{} / {pages}", page + 1)).into(),
            turn(page + 1, Icon::ChevronRight, "Next page", page + 1 < pages).into(),
            turn(pages - 1, Icon::Last, "Last page", page + 1 < pages).into(),
        ]);
    }
    // The status sits on the flexible gap's left, so that a render starting or
    // landing cannot move the controls on its right. The zoom controls are the
    // ones a reader presses repeatedly, and a caption appearing beneath the
    // cursor between two presses would put the second press on a different
    // control.
    //
    // A caption takes the gap rather than its own width, because a row lays
    // out its rigid children against what the ones before them left: a long
    // failure message sized to its text would leave the controls after it
    // nothing and collapse them to nothing at all.
    let caption = |text: String| {
        crate::design::caption(text)
            .width(Length::Fill)
            .wrapping(iced::widget::text::Wrapping::None)
    };
    if let Some(message) = message {
        controls.push(caption(message.clone()).into());
    } else if rendering {
        controls.push(caption("Rendering…".to_owned()).into());
    } else {
        controls.push(iced::widget::Space::new().width(Length::Fill).into());
    }
    let step = |to: Option<crate::editor::PdfZoom>, glyph: Icon, label: &'static str| {
        icon_button(glyph, label)
            .on_press_maybe(to.map(|zoom| RepositoryAction::PdfZoom { card, zoom }))
    };
    controls.push(step(zoom.smaller(), Icon::ZoomOut, "Draw the page smaller").into());
    controls.push(crate::interaction::tooltip(
        // A fixed width, because the label is between the two controls a
        // reader presses repeatedly and "Fit", "50%" and "125%" are three
        // different widths. The text fills that width so that it is the
        // label rather than the box that is centred on.
        widget::container(
            crate::design::body(
                zoom.percent()
                    .map_or_else(|| "Fit".to_owned(), |percent| format!("{percent}%")),
            )
            .width(Length::Fill)
            .center(),
        )
        .width(Length::Fixed(ZOOM_LABEL_WIDTH)),
        "How large the page is drawn, against the size it would print",
    ));
    controls.push(step(zoom.larger(), Icon::ZoomIn, "Draw the page larger").into());
    controls.push(
        // Enabled even while fitted, because this is the mode the viewer is
        // in rather than an action: pressing it again asks for what is already
        // drawn, which the update rejects, and staying enabled is what lets
        // the selected surface say that fitting is what the size means now.
        icon_button(Icon::ZoomFit, "Fit the page to the pane")
            .selected(zoom.is_fit())
            .on_press(RepositoryAction::PdfZoom {
                card,
                zoom: crate::editor::PdfZoom::Fit,
            })
            .into(),
    );
    controls.push(
        icon_button(
            if inverted {
                Icon::Brightness
            } else {
                Icon::Night
            },
            if inverted {
                "Show the document's own colors"
            } else {
                "Adapt the document to a dark surface"
            },
        )
        .selected(inverted)
        .on_press(RepositoryAction::PdfTone {
            card,
            tone: if inverted {
                crate::editor::PdfTone::Original
            } else {
                // Deliberately re-read rather than remembered: the reader
                // may have changed their theme since the page was opened.
                pdf_tone_inverted(&cosmic::theme::active())
            },
        })
        .into(),
    );
    widget::column::with_children(vec![
        widget::container(
            widget::row::with_children(controls)
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .width(Length::Fill),
        )
        .padding([0.0, space::M])
        .height(crate::design::DENSE_ROW_HEIGHT)
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .into(),
        crate::interaction::tooltip(
            widget::container(pdf_page_surface(
                handle.clone(),
                zoom,
                points_wide,
                width,
                height,
            ))
            .padding(space::M)
            .width(Length::Fill)
            .height(Length::Fill),
            format!("Page {} of {pages}, {width} × {height} pixels", page + 1),
        ),
    ])
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

/// The sheet the page is drawn on.
///
/// At `PdfZoom::Fit` the page fills the pane's width and scrolls, rather than
/// being shrunk to fit its height: a document is read a column at a time, and
/// a whole page scaled into a wide pane is too small to read. Every other step
/// is a fraction of the page's printed width, so nothing here measures the
/// pane. Measuring it would mean `Responsive`, which implements no
/// `a11y_nodes` and would take this region's scroll view and image out of the
/// accessibility tree.
fn pdf_page_surface(
    handle: iced::widget::image::Handle,
    zoom: crate::editor::PdfZoom,
    points_wide: f32,
    raster_width: u32,
    raster_height: u32,
) -> Element<'static, RepositoryAction> {
    let drawn = zoom.logical_width(points_wide).map(|width| {
        // Both axes are stated, at the raster's own aspect, so that
        // `ContentFit::Contain` fills the box exactly whichever way it has to
        // scale and the hairline sits on the paper rather than around a
        // letterboxed image. Left to `Length::Shrink` the height would
        // collapse to the raster's pixel height, which is the wrong shape for
        // any page drawn wider than it was rendered.
        let height = width * raster_height.max(1) as f32 / raster_width.max(1) as f32;
        (width, height)
    });
    let sheet = widget::container(
        iced::widget::image(handle)
            .content_fit(iced::ContentFit::Contain)
            .width(drawn.map_or(Length::Fill, |(width, _)| Length::Fixed(width)))
            .height(drawn.map_or(Length::Shrink, |(_, height)| Length::Fixed(height))),
    )
    // A hairline around the sheet, because a recolored page is close in tone
    // to the surface behind it and a reader needs to see where the paper ends.
    .class(cosmic::theme::Container::Custom(Box::new(page_edge)));
    // Both rails are reserved rather than left to float, because a thumb over
    // the page is a thumb over the text the reader zoomed in to read. A page
    // drawn at a fixed size may need either axis, so a scrollable that can
    // move on both is used whenever the size is the reader's choice. As in the
    // removed-lines pane, the reservation is an inset on the content and the
    // thumbs are anchored to the viewport, so it clears a thumb whenever the
    // other axis is at its end and only narrows the overlap elsewhere.
    //
    // The page's top left corner stays at the pane's, at every size the reader
    // chooses. Centring a page narrower than the pane would need the pane's
    // width, which a two-axis scrollable does not report while its content
    // fits, and it would move the page sideways as it crossed the pane's width
    // on the way in.
    let sheet = widget::container(sheet).padding(if drawn.is_some() {
        crate::design::with_both_rails(iced::Padding::ZERO)
    } else {
        crate::design::with_vertical_rail(iced::Padding::ZERO)
    });
    widget::scrollable(sheet)
        .direction(if drawn.is_some() {
            iced::widget::scrollable::Direction::Both {
                vertical: crate::design::scrollbar(),
                horizontal: crate::design::scrollbar(),
            }
        } else {
            iced::widget::scrollable::Direction::Vertical(crate::design::scrollbar())
        })
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

pub(super) fn completion_row(
    card: CardId,
    runtime: &RepositoryRuntime,
    index: usize,
) -> Option<Element<'_, RepositoryAction>> {
    let item = runtime.language.completions.get(index)?;
    let target = runtime.completion_target(card, index)?;
    let key = target.native_key();
    let label = crate::design::body(&item.label).width(Length::Fill);
    let detail = crate::ui_controls::FadeText::caption(item.detail.as_deref().unwrap_or_default());
    let button = widget::button::custom(widget::column::with_children(vec![
        label.into(),
        detail.into(),
    ]))
    .class(crate::ui_controls::control_style(
        index == runtime.language.selected,
        None,
    ))
    .width(Length::Fill)
    .on_press(RepositoryAction::Language {
        card,
        action: EditorLspAction::Choose { index, target },
    });
    Some(crate::ui_controls::owned(key, button))
}

/// The surface a popup over the editor's text is drawn on.
fn editor_popup<'a>(
    content: impl Into<Element<'a, RepositoryAction>>,
) -> Element<'a, RepositoryAction> {
    widget::container(content)
        .class(crate::design::surface(
            Some(crate::design::raised),
            [crate::design::RADIUS_S; 4],
            true,
        ))
        .padding(space::M)
        .into()
}

/// The rename field, or the fixes to choose from, at the caret.
fn refactor_popup(card: CardId, popup: &RefactorPopup) -> Element<'_, RepositoryAction> {
    match popup {
        RefactorPopup::Naming {
            old,
            new,
            asked,
            problem,
        } => {
            let field = crate::interaction::focused_key(
                crate::ui_controls::field::text("New name", new.as_str())
                    .id(rename_focus_id(card))
                    .on_input(move |name| refactor_action(card, RefactorAction::RenameInput(name)))
                    .width(Length::Fill),
                move |event| {
                    let keyboard::Event::KeyPressed {
                        key: keyboard::Key::Named(key),
                        ..
                    } = event
                    else {
                        return None;
                    };
                    match key {
                        keyboard::key::Named::Escape => Some(RepositoryAction::Language {
                            card,
                            action: EditorLspAction::Dismiss,
                        }),
                        keyboard::key::Named::Enter => {
                            Some(refactor_action(card, RefactorAction::Rename))
                        }
                        _ => None,
                    }
                },
            );
            let state: Cow<'_, str> = if *asked {
                "Renaming\u{2026}".into()
            } else if let Some(problem) = problem {
                problem.as_str().into()
            } else {
                format!("Enter renames \u{201c}{old}\u{201d} everywhere it is used").into()
            };
            editor_popup(
                widget::column::with_children(vec![
                    field,
                    crate::design::caption(state)
                        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                        .into(),
                ])
                .spacing(space::XS)
                .width(320),
            )
        }
        RefactorPopup::Working { doing, .. } => editor_popup(
            crate::design::caption(doing.as_str())
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .width(320),
        ),
        RefactorPopup::Fixes {
            list,
            items,
            selected,
        } => editor_popup(
            widget::column::with_children(
                items
                    .iter()
                    .enumerate()
                    .skip(selected.saturating_sub(4))
                    .take(10)
                    .map(|(index, item)| {
                        let button = widget::button::custom(
                            crate::design::body(item.title.as_str())
                                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                                .width(Length::Fill),
                        )
                        .class(crate::ui_controls::control_style(index == *selected, None))
                        .width(Length::Fill)
                        .on_press(refactor_action(
                            card,
                            RefactorAction::TakeFix { index, list: *list },
                        ));
                        crate::ui_controls::owned((*list, index), button)
                    })
                    .collect::<Vec<_>>(),
            )
            .spacing(space::XS)
            .width(420),
        ),
    }
}

/// What the last change across files did, and the way back.
fn refactor_notice(
    card: CardId,
    runtime: &RepositoryRuntime,
) -> Option<Element<'_, RepositoryAction>> {
    use crate::ui_controls::button;
    Some(match runtime.refactor_notice()? {
        RefactorNotice::Writing(doing) => notice(None, doing.into(), None, Vec::new()),
        RefactorNotice::Said(said) => notice(
            Some(said.heading.as_str()),
            said.detail.as_str().into(),
            None,
            Vec::new(),
        ),
        RefactorNotice::Done(Done { change, problem }) => notice(
            None,
            change.purpose.done(change.files()).into(),
            problem.as_deref(),
            vec![
                button::secondary("Undo")
                    .description("Put every one of these files back as it was")
                    .on_press_maybe(
                        (!runtime.refactor_running())
                            .then(|| refactor_action(card, RefactorAction::Undo)),
                    )
                    .into(),
                icon_button(Icon::Close, "Close")
                    .compact()
                    .on_press(refactor_action(card, RefactorAction::CloseNotice))
                    .into(),
            ],
        ),
    })
}

/// What the reader must know about the file on disk, and their way out.
///
/// A newer file the buffer could not take gets the labelled choice: Reload
/// (an edit the reader can undo), Compare, or Keep mine. Every other disk or
/// save problem says what happened beside the one or two commands that
/// resolve it.
fn disk_notice<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    document: &'a EditorDocument,
) -> Option<Element<'a, RepositoryAction>> {
    use crate::ui_controls::button;
    // The reader chose Reload, and the read answers the notice: taken, it
    // clears it, and refused, it says why in its place.
    if runtime.retains_reload_buffer() {
        return None;
    }
    let choosable = !runtime.is_saving() && !runtime.has_editor_recovery();
    let reload = (!runtime.is_saving()).then_some(RepositoryAction::Reload { card });
    // What the failing component reported, beneath what it means.
    let mut cause = None;
    let (heading, detail, actions): (
        Option<&str>,
        Cow<'a, str>,
        Vec<Element<'a, RepositoryAction>>,
    ) = if let Some(version) = &document.disk_version {
        let comparing = runtime.current_disk_comparison().is_some();
        let reload = choosable.then_some(RepositoryAction::Reload { card });
        // A save that failed for its own reason, not because of this
        // newer file, still needs saying.
        let save_error = document
            .error
            .as_deref()
            .filter(|error| !document.error_from_document_watch && *error != SAVE_CONFLICT);
        // Autosave is only worth mentioning to someone who has it on.
        let (heading, detail) = match (version.origin, runtime.auto_save) {
            (DiskVersionOrigin::Recovered, _) => (
                if document.error.as_deref() == Some(SAVE_CONFLICT) {
                    "Not saved: choose which version to keep"
                } else {
                    "Recovered unsaved edits"
                },
                "The editor closed before these edits were safely saved, and the file on disk is another version. Compare shows how they differ. Keep mine replaces the file on disk; Reload takes it, and you can undo that.",
            ),
            (DiskVersionOrigin::Undone, true) => (
                "Older than the file on disk",
                "The file has changed since this text was written, and autosave is paused until you choose. Reload takes the file on disk; Keep mine saves this text over it.",
            ),
            (DiskVersionOrigin::Undone, false) => (
                "Older than the file on disk",
                "The file has changed since this text was written. Reload takes the file on disk; Keep mine lets your next save replace it.",
            ),
            (DiskVersionOrigin::Changed, true) => (
                "Changed on disk",
                "Your unsaved edits are kept, and autosave is paused until you choose. Reload takes the new version, and you can undo it.",
            ),
            (DiskVersionOrigin::Changed, false) => (
                "Changed on disk",
                "Your unsaved edits are kept. Reload takes the new version, and you can undo it.",
            ),
        };
        (
            Some(heading),
            save_error.unwrap_or(detail).into(),
            vec![
                button::primary("Reload")
                    .description("Replace your edits with the file on disk")
                    .on_press_maybe(reload)
                    .into(),
                button::secondary("Compare")
                    .instead("Hide comparison", comparing)
                    .description("Show how your edits differ from the file on disk")
                    .on_press(RepositoryAction::CompareWithDisk { card })
                    .into(),
                button::secondary("Keep mine")
                    .description("Keep your edits; the next save replaces the file on disk")
                    .on_press_maybe(
                        choosable.then_some(RepositoryAction::KeepBufferVersion { card }),
                    )
                    .into(),
            ],
        )
    } else if let Some(problem) = &document.disk_problem {
        // A save that failed since is the newer news.
        let save_error = document
            .error
            .as_deref()
            .filter(|_| !document.error_from_document_watch);
        cause = problem.cause().filter(|_| save_error.is_none());
        let save = |overwrite| {
            runtime
                .can_save()
                .then_some(RepositoryAction::Save { card, overwrite })
        };
        let overwrite = || {
            button::secondary("Overwrite")
                .description("Save your text over what is there now")
                .on_press_maybe(save(true))
                .into()
        };
        let open_instead = || {
            button::secondary("Discard my edits")
                .description("Drop your text and open what is there now. You can't undo this")
                .on_press_maybe(choosable.then_some(RepositoryAction::OpenInstead { card }))
                .into()
        };
        let actions = match problem {
            DiskProblem::Deleted => vec![
                button::primary("Save again")
                    .description("Create the file again with this text")
                    .on_press_maybe(save(false))
                    .into(),
            ],
            DiskProblem::Unreadable { .. } => {
                let retry = button::primary("Retry")
                    .description("Read the file again")
                    .on_press_maybe(choosable.then_some(RepositoryAction::ReadAgain { card }))
                    .into();
                // A save here reads what it replaces first, so it would
                // fail as this read did. A device may take it.
                if runtime.host.is_local() {
                    vec![retry]
                } else {
                    vec![retry, overwrite()]
                }
            }
            DiskProblem::Relinked { opens } => {
                let source = super::file_name(&document.source);
                // Its file changed as well, so writing it is a choice.
                let changed = save_error == Some(SAVE_CONFLICT);
                let mut actions = vec![if changed {
                    button::primary(format!("Overwrite {source}"))
                        .description("Replace what that file holds now with your text")
                        .on_press_maybe(save(true))
                        .into()
                } else {
                    button::primary(format!("Save to {source}"))
                        .description("Save your text to the file it came from")
                        .on_press_maybe(save(false))
                        .into()
                }];
                if *opens {
                    actions.push(open_instead());
                }
                actions
            }
            DiskProblem::NotText { .. } => vec![overwrite(), open_instead()],
        };
        (
            Some(problem.heading()),
            save_error.map_or_else(|| problem.detail(document).into(), Into::into),
            actions,
        )
    } else if let Some(unconfirmed) = document.durability_warning().filter(|_| !document.conflict) {
        cause = Some(unconfirmed);
        let (heading, detail) = match document.error.as_deref() {
            Some(error) => (None, error),
            // Says what each button does to the text, since the file and
            // the buffer may differ by now.
            None if runtime.auto_save => (
                Some("Saved, but not confirmed"),
                "Your last save is in the file, but it might not survive a power cut, because the disk didn't confirm it. Autosave waits until you choose: Retry save writes your text again; Reload keeps the file as it is, without anything you typed since.",
            ),
            None => (
                Some("Saved, but not confirmed"),
                "Your last save is in the file, but it might not survive a power cut, because the disk didn't confirm it. Retry save writes your text again; Reload keeps the file as it is, without anything you typed since.",
            ),
        };
        (
            heading,
            detail.into(),
            vec![
                button::primary("Retry save")
                    .description("Write your text to the file again")
                    .on_press_maybe(runtime.can_save().then_some(RepositoryAction::Save {
                        card,
                        overwrite: false,
                    }))
                    .into(),
                button::secondary("Reload")
                    .description(if document.dirty {
                        "Drop what you typed since the save. You can undo it"
                    } else {
                        "Keep the file as it is on disk"
                    })
                    .on_press_maybe(reload)
                    .into(),
            ],
        )
    } else {
        let error = document.error.as_deref()?;
        let mut actions: Vec<Element<'a, RepositoryAction>> = Vec::new();
        if document.conflict {
            actions.push(
                button::primary("Reload")
                    .description("Open the file as it is on disk now")
                    .on_press_maybe(reload)
                    .into(),
            );
            // Saving over a missing or unreadable file recreates it, which
            // is the reader's call.
            actions.push(
                button::secondary("Overwrite")
                    .description("Save your edits over the file on disk")
                    .on_press_maybe(runtime.can_save().then_some(RepositoryAction::Save {
                        card,
                        overwrite: true,
                    }))
                    .into(),
            );
        } else if document.write_protection == super::WriteProtection::Refused {
            return Some(notice(
                Some("Read-only file"),
                format!(
                    "{} has permissions that let nobody write it. Your text is kept here.",
                    super::file_name(&document.source)
                )
                .into(),
                None,
                vec![
                    button::primary("Save anyway")
                        .description("Save your text; the file keeps its permissions")
                        .on_press_maybe(runtime.can_save().then_some(RepositoryAction::Save {
                            card,
                            overwrite: true,
                        }))
                        .into(),
                ],
            ));
        }
        (None, error.into(), actions)
    };
    Some(notice(heading, detail, cause, actions))
}

/// What happened to the file in the editor, above it, beside what the reader
/// can do.
fn notice<'a>(
    heading: Option<&'a str>,
    detail: Cow<'a, str>,
    cause: Option<&'a str>,
    actions: Vec<Element<'a, RepositoryAction>>,
) -> Element<'a, RepositoryAction> {
    let text = widget::column::with_children(
        heading
            .map(|heading| crate::design::heading(heading).into())
            .into_iter()
            .chain(std::iter::once(
                crate::design::body(detail)
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .into(),
            ))
            .chain(cause.map(|cause| {
                crate::design::caption(cause)
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .class(cosmic::theme::Text::Custom(crate::design::muted_text))
                    .into()
            }))
            .collect::<Vec<Element<'a, RepositoryAction>>>(),
    )
    .spacing(space::XXS)
    .width(Length::Fill);
    widget::container(
        widget::row::with_children([
            text.into(),
            widget::row::with_children(actions)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
        ])
        .spacing(space::M)
        .align_y(Alignment::Center),
    )
    .class(cosmic::theme::Container::Secondary)
    .padding([space::S, space::M])
    .width(Length::Fill)
    .into()
}

/// What one child of a diff's column is, so that it keeps its shaped text,
/// focus and hover when rows mounted or unfolded above it move it to another
/// place among them.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum DiffChild {
    /// The discussions above the first row.
    Leading,
    /// The room of the rows above the mounted ones.
    Above,
    /// A row of the model, which each layout numbers its own way.
    Code(DiffMode, usize),
    /// What is left folded of an unchanged run. It has at most one fold, which
    /// stays the same control as lines are revealed from either end.
    Fold(usize),
    /// The room of the rows below the mounted ones.
    Below,
    /// The room of the horizontal scrollbar.
    Rail,
}

#[cfg(test)]
std::thread_local! {
    /// How many pages of diff rows this thread has built.
    pub(super) static DIFF_PAGES_BUILT: Cell<usize> = const { Cell::new(0) };
}

/// Everything a page of diff rows is built from that can change before the
/// application's next view. A page is kept from one layout to the next while
/// this stays equal, so whatever else its rows come to read that isn't fixed
/// for the view's life has to be added here.
///
/// The comparison, its rows, folds, wrapping, measured discussions, find
/// matches and typography are plain borrows of the runtime, which only the
/// application can change, and then it makes a new view. The selection isn't
/// here because it is read as the rows are drawn.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct DiffMount {
    /// The application's theme, for every colour and which highlighting.
    pub(super) theme: cosmic::Theme,
    /// The interface font, which a fold's label takes as it is built.
    pub(super) font: Font,
    pub(super) code_width: f32,
    pub(super) horizontal: f32,
    pub(super) viewport_height: f32,
    pub(super) visible: VisibleRows,
    pub(super) cards: Option<Unsettled>,
}

/// Review discussions on the page. Their cards read the clock for a comment's
/// age and a shared cache for highlighted code, so a page showing them equals
/// no other and is built at every layout.
#[derive(Debug, Clone)]
pub(super) struct Unsettled;

impl PartialEq for Unsettled {
    fn eq(&self, _: &Self) -> bool {
        false
    }
}

impl DiffMount {
    /// What to mount of `rows` in `size`, scrolled to `viewport` and
    /// `horizontal`.
    fn read(
        size: iced::Size,
        geometry: DiffScrollGeometry,
        code_width: f32,
        rows: &RowOffsets,
        mut viewport: ListViewport,
        horizontal: f32,
    ) -> Self {
        if size.height.is_finite() && size.height > 0.0 {
            viewport.height = size.height;
        }
        if viewport.height.is_finite() && viewport.height > 0.0 {
            let max_offset =
                (rows.total_height() + crate::design::SCROLLBAR_GUTTER - viewport.height).max(0.0);
            viewport.offset = viewport.offset.clamp(0.0, max_offset);
        }
        Self {
            theme: cosmic::theme::active(),
            font: cosmic::font::default(),
            code_width,
            horizontal: horizontal.clamp(0.0, geometry.overflow(code_width)),
            viewport_height: viewport.height,
            visible: visible_diff_rows(rows, viewport),
            cards: None,
        }
    }
}

/// The buffer against the newer file on disk, read-only, in the comparison
/// layout the reader chose for diffs: lines only on disk are removed, lines
/// only in the buffer are added.
pub(super) fn disk_comparison_view<'a>(
    _card: CardId,
    runtime: &'a RepositoryRuntime,
    comparison: &'a DiskComparison,
) -> Element<'a, RepositoryAction> {
    let (model, layout) = match &comparison.state {
        DiffState::Loading { .. } => return loading(),
        DiffState::Ready(RenderedDiff::Text { model, .. }, layout) => (model, layout),
        DiffState::Ready(RenderedDiff::Error(error), _) => {
            return information_state("Could not compare with the file on disk", error.clone());
        }
        DiffState::Ready(RenderedDiff::NoText(content), _) => return no_text_view(content),
    };
    if model.is_empty() {
        return information_state(
            "No differences",
            "Your edits and the file on disk hold the same text.",
        );
    }
    let mode = runtime.diff_mode;
    // Which side is which, in the tones the rows use: neither side is the
    // reader's mistake, so the names say where the text is, not who is right.
    let side = |label: &'static str, style: fn(&cosmic::Theme) -> iced::widget::text::Style| {
        crate::design::caption(label).class(cosmic::theme::Text::Custom(style))
    };
    let legend = widget::row::with_children([
        side("\u{2212} On disk", crate::design::removed_text).into(),
        side("+ Your text", crate::design::added_text).into(),
    ])
    .spacing(space::M)
    .padding([space::XS, space::M]);
    let typography = runtime.diff_typography();
    let gutter = typography.gutter_width(model.row_count(DiffMode::Inline));
    let rows = layout.rows(mode);
    let read = move |size: iced::Size| {
        DiffMount::read(
            size,
            DiffScrollGeometry::new(size.width, gutter, mode),
            typography.code_width(model),
            rows,
            comparison.live_viewport(),
            comparison.live_horizontal(),
        )
    };
    let rows = crate::ui_controls::responsive_reading(read, move |size, mount| {
        #[cfg(test)]
        DIFF_PAGES_BUILT.set(DIFF_PAGES_BUILT.get() + 1);
        let &DiffMount {
            code_width,
            horizontal,
            viewport_height,
            visible,
            ..
        } = mount;
        let geometry = DiffScrollGeometry::new(size.width, gutter, mode);
        let viewport_width = geometry.viewport_width;
        let overflow = geometry.overflow(code_width);
        let drawn = DrawnCode::one_line(code_width, horizontal);
        let palette = DiffPalette::new(&mount.theme);
        let mut children: Vec<(DiffChild, Element<'a, RepositoryAction>)> =
            Vec::with_capacity(visible.end - visible.start + 3);
        if visible.top_space > 0.0 {
            children.push((
                DiffChild::Above,
                iced::widget::Space::new().height(visible.top_space).into(),
            ));
        }
        for row in visible.start..visible.end {
            let code = match mode {
                DiffMode::Inline => inline_diff_row_with_review(
                    model,
                    &model.inline_rows[row],
                    None,
                    &palette,
                    gutter,
                    drawn,
                    None,
                    typography,
                ),
                DiffMode::Split => split_diff_row_with_review(
                    model,
                    &model.split_rows[row],
                    None,
                    &palette,
                    gutter,
                    drawn,
                    None,
                    typography,
                ),
            };
            children.push((DiffChild::Code(mode, row), code));
        }
        if visible.bottom_space > 0.0 {
            children.push((
                DiffChild::Below,
                iced::widget::Space::new()
                    .height(visible.bottom_space)
                    .into(),
            ));
        }
        // The horizontal thumb's rail, as in `diff_model_view`.
        children.push((
            DiffChild::Rail,
            iced::widget::Space::new()
                .height(crate::design::SCROLLBAR_GUTTER)
                .into(),
        ));
        let canvas = Element::new(DiffHorizontalContent {
            content: crate::interaction::keyed_column(children, viewport_width),
            width: Length::Fixed(size.width + overflow),
            content_width: viewport_width,
            offset: -horizontal,
            accessible_text: None,
            viewport: Some(iced::Size::new(viewport_width, size.height)),
        });
        let scrollable = widget::scrollable(canvas)
            .direction(iced::widget::scrollable::Direction::Both {
                vertical: crate::design::scrollbar(),
                horizontal: crate::design::scrollbar(),
            })
            .id(comparison.scroll_id.clone())
            .height(Length::Fill)
            .width(Length::Fill)
            .into();
        Element::new(DiffScrollObserver {
            content: scrollable,
            policy: Some(DiffScrollPolicy::new(
                &comparison.scroll_seen,
                rows,
                &visible,
                viewport_height,
                typography.line_height,
                horizontal,
                overflow,
                None,
            )),
        })
    });
    widget::column::with_children([legend.into(), rows.into()]).into()
}

/// The line under a buffer the keyboard reached, saying how the keyboard
/// leaves it, as a list's footer of key hints does: Tab indents here, so
/// Escape comes first.
fn tab_exit_hint<'a>(tab: TabFocus<'_>) -> Element<'a, RepositoryAction> {
    use crate::interaction::{KeyChord, key_caps};
    let hint = |parts: Vec<Element<'a, RepositoryAction>>| -> Element<'a, RepositoryAction> {
        widget::row::with_children(parts)
            .spacing(space::XS)
            .align_y(Alignment::Center)
            .into()
    };
    let mut hints = vec![
        hint(vec![
            key_caps(&KeyChord::new("Tab")),
            crate::design::caption("indents").into(),
        ]),
        hint(vec![
            key_caps(&KeyChord::new("Escape")),
            crate::design::caption("then").into(),
            key_caps(&KeyChord::new("Tab")),
            crate::design::caption("leaves the editor").into(),
        ]),
    ];
    if let Some(chord) = tab.toggle {
        hints.push(hint(vec![
            key_caps(&KeyChord::new(chord).into_owned()),
            crate::design::caption("makes Tab move focus").into(),
        ]));
    }
    widget::container(
        iced::widget::Row::with_children(hints)
            .spacing(space::M)
            .align_y(Alignment::Center)
            .wrap()
            .vertical_spacing(space::XS),
    )
    .padding([space::XXS, space::M])
    .width(Length::Fill)
    .into()
}

pub(super) fn editable_document_view<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    document: &'a EditorDocument,
    tab: TabFocus<'_>,
) -> Element<'a, RepositoryAction> {
    // Tab indents here, so a reader who arrived by Tab learns how to go on.
    let hint = if runtime.keyboard_focus && !tab.moves && !runtime.retains_reload_buffer() {
        tab_exit_hint(tab)
    } else {
        iced::widget::Space::new().into()
    };
    // The notices are below the hint, whose place is kept while it is away: a
    // press on one of their buttons can bring or take the keyboard, and the
    // button must stay where it is, and stay pressed, until the release.
    let mut error_rows = vec![hint];
    error_rows.extend(disk_notice(card, runtime, document));
    error_rows.extend(refactor_notice(card, runtime));
    let tab_moves = tab.moves;
    let reading = runtime.retains_reload_buffer();
    let comparison = runtime.current_disk_comparison();
    let content: Element<'a, RepositoryAction> = if let Some(comparison) = comparison {
        disk_comparison_view(card, runtime, comparison)
    } else if runtime.source_surface == SourceSurface::Editor
        && runtime.markdown_mode == MarkdownMode::Preview
    {
        // The preview is the same document the editor shows, so it reads at
        // the editor's size: switching modes must not shrink the text, and a
        // reader who enlarged their editor gets the same from the rendering.
        let settings =
            crate::design::markdown_settings(&cosmic::theme::active(), runtime.editor_font_size);
        let find = runtime.find_open.then_some(&runtime.preview_find);
        // One selection across the whole rendered document, its margins
        // included, so a drag can start beside the text. The keyboard pages
        // through it, as there is no caret to move.
        let preview = widget::scrollable(crate::text_selection::scope(
            widget::container(if preview::standalone(&document.path) {
                preview::diagram_view(
                    document
                        .diagrams
                        .get(&blake3::hash(document.preview_text.as_bytes())),
                    &document.preview_text,
                    document.diagram_pending.is_some(),
                    settings.code_size,
                )
            } else if !document.markdown {
                crate::text_selection::rich::<(), RepositoryAction>([
                    iced::widget::text::Span::new(document.preview_text.as_str()),
                ])
                .font(Font::MONOSPACE)
                .size(settings.code_size)
                .marks(find.and_then(|find| {
                    find.marks(
                        document.preview_text.as_ptr().addr(),
                        &runtime.preview_find_target,
                    )
                }))
                .into()
            } else {
                crate::interaction::track_child_y_bounds(
                    widget::column::with_children(
                        document
                            .markdown_items
                            .iter()
                            .enumerate()
                            .map(|(index, item)| {
                                let content = markdown::item(
                                    &preview::Viewer {
                                        diagrams: &document.diagrams,
                                        loading: document.diagram_pending.is_some(),
                                        fences: &document.fences,
                                        find,
                                        find_target: &runtime.preview_find_target,
                                        fence_scroll: &runtime.preview_fence_scroll,
                                    },
                                    settings,
                                    item,
                                    index,
                                )
                                .map(move |uri| RepositoryAction::MarkdownLink { card, uri });
                                widget::container(content)
                                    .id(crate::markdown_links::heading_id(card, index))
                                    .into()
                            })
                            .collect::<Vec<_>>(),
                    )
                    .spacing(settings.spacing.0),
                    space::XL,
                    &runtime.preview_block_bounds,
                )
            })
            .padding(space::XL)
            .width(Length::Fill)
            .max_width(900),
        ))
        .id(runtime.preview_scroll_id.clone())
        .direction(iced::widget::scrollable::Direction::Vertical(
            crate::design::scrollbar(),
        ))
        .height(Length::Fill)
        .width(Length::Fill);
        crate::interaction::track_scroll_y_changes_with_user_scroll(
            crate::ui_controls::keyboard_scroll::keyboard_scroll(preview, preview_focus_id(card)),
            &runtime.preview_scroll_seen,
            &runtime.preview_user_scrolled,
        )
    } else {
        let has_completions = !runtime.language.completions.is_empty();
        let selected_fix = runtime.selected_fix();
        let has_choices = has_completions || selected_fix.is_some();
        let popup: Option<Element<'a, RepositoryAction>> = if has_completions {
            let selected = runtime.language.selected;
            let first = selected.saturating_sub(4);
            let choices = runtime
                .language
                .completions
                .iter()
                .enumerate()
                .skip(first)
                .take(10)
                .filter_map(|(index, _)| completion_row(card, runtime, index))
                .collect::<Vec<_>>();
            Some(editor_popup(
                widget::column::with_children(choices)
                    .spacing(space::XS)
                    .width(360),
            ))
        } else if let Some(refactor) = &runtime.language.refactor {
            Some(refactor_popup(card, refactor))
        } else if runtime.language.hover_diagnostic.is_some()
            || !runtime.language.hover_items().is_empty()
        {
            let settings = crate::design::markdown_settings(
                &cosmic::theme::active(),
                crate::design::TEXT_BODY,
            );
            let copy: Option<Element<'_, RepositoryAction>> = runtime
                .language
                .hover_diagnostic
                .as_ref()
                .map(|diagnostic| {
                    // Under the message, as in the inspector's diagnostics.
                    icon_button(Icon::Copy, "Copy full diagnostic")
                        .compact()
                        .on_press(RepositoryAction::CopyDiagnostic {
                            card,
                            diagnostic: diagnostic.clone(),
                        })
                        .into()
                });
            let rows: Vec<Element<'_, RepositoryAction>> =
                if let Some(diagnostic) = &runtime.language.hover_diagnostic {
                    vec![
                        crate::design::body(diagnostic.message_preview().into_owned())
                            .wrapping(iced::widget::text::Wrapping::Word)
                            .width(Length::Fill)
                            .into(),
                    ]
                } else {
                    runtime
                        .language
                        .hover_items()
                        .iter()
                        .enumerate()
                        .map(|(index, item)| {
                            markdown::item(
                                &crate::code_fence::Viewer(&runtime.language.hover_fences),
                                settings,
                                item,
                                index,
                            )
                            .map(move |uri| RepositoryAction::MarkdownLink { card, uri })
                        })
                        .collect()
                };
            // Escape and a caret move dismiss it too, but only a reader who
            // knows that would find them.
            let close =
                icon_button(Icon::Close, "Close")
                    .compact()
                    .on_press(RepositoryAction::Language {
                        card,
                        action: EditorLspAction::Dismiss,
                    });
            Some(
                widget::container(
                    widget::row::with_children([
                        widget::scrollable(crate::text_selection::scope(
                            widget::column::with_children(rows)
                                .push_maybe(copy)
                                .spacing(space::M),
                        ))
                        .height(Length::Shrink)
                        .into(),
                        close.into(),
                    ])
                    .spacing(space::XS)
                    .align_y(Alignment::Start),
                )
                .max_height(240)
                .max_width(420)
                .class(crate::design::surface(
                    Some(crate::design::raised),
                    [crate::design::RADIUS_S; 4],
                    true,
                ))
                .padding(space::M)
                .into(),
            )
        } else {
            None
        };
        let editor = text_editor::TextEditor::new(&document.content)
            // Before `highlight_with`: `id` is only offered by the
            // not-yet-highlighted builder.
            .id(editor_focus_id(card))
            .name(
                document
                    .path
                    .file_name()
                    .unwrap_or(document.path.as_os_str())
                    .to_string_lossy(),
            )
            .description(tab.description())
            .on_focus(move |change| RepositoryAction::EditorFocus { card, change })
            .assumed_focus(runtime.keyboard_focus)
            .highlight_with::<crate::editor_highlight::Highlighter>(
                crate::editor_highlight::Settings {
                    code: document.highlighter(runtime.syntax_theme, cosmic::theme::is_dark()),
                    markdown: document.markdown,
                    font: runtime.editor_font,
                },
                crate::editor_highlight::format,
            )
            .font(runtime.editor_font)
            .find_matches(
                runtime.find_open.then_some(&runtime.find_matches),
                runtime.find_index,
            )
            .size(runtime.editor_font_size)
            .line_height(iced::widget::text::LineHeight::Relative(
                runtime.line_height,
            ))
            .added_lines(if runtime.working_annotations_current() {
                &runtime.working_diff.additions
            } else {
                &[]
            })
            .diagnostics(&runtime.language.marks)
            .matched_brackets(document.matched_brackets())
            .popup(
                popup,
                if !has_completions && runtime.language.refactor.is_none() {
                    runtime.language.hover_at
                } else {
                    None
                },
            )
            .on_hover(move |at| RepositoryAction::Language {
                card,
                action: EditorLspAction::Hover(
                    at.and_then(|at| caret_position(&document.content, at)),
                ),
            })
            .on_definition(move |at| RepositoryAction::Language {
                card,
                action: EditorLspAction::Definition(caret_position(&document.content, at)),
            })
            .on_context_menu(move |at| RepositoryAction::ContextMenuAt {
                card,
                at: at.and_then(|at| caret_position(&document.content, at)),
            })
            .wrapping(if runtime.wrap.wraps(document.is_prose()) {
                iced::advanced::text::Wrapping::WordOrGlyph
            } else {
                iced::advanced::text::Wrapping::None
            })
            .padding(space::M)
            .height(Length::Fill)
            .style(|theme, status| {
                use iced::widget::text_editor::Catalog;
                let mut style = theme.style(&<cosmic::Theme as Catalog>::default(), status);
                style.border = iced::Border::default();
                style
            })
            .key_binding(move |press| {
                use iced::keyboard::{Key, key::Named};
                if let Some(delta) = crate::interaction::font_zoom_chord(
                    &press.key,
                    press.physical_key,
                    press.modifiers,
                ) {
                    return Some(text_editor::Binding::Custom(RepositoryAction::ZoomFont {
                        card,
                        delta,
                    }));
                }
                if let Some(command) = text_editor::history_command(&press) {
                    return Some(text_editor::Binding::Custom(match command {
                        text_editor::HistoryCommand::Undo => RepositoryAction::Undo { card },
                        text_editor::HistoryCommand::Redo => RepositoryAction::Redo { card },
                    }));
                }
                if !matches!(
                    press.status,
                    iced::widget::text_editor::Status::Focused { .. }
                ) {
                    return None;
                }
                if let Some(edit) = LineEdit::from_press(&press) {
                    return Some(text_editor::Binding::Custom(RepositoryAction::EditLines {
                        card,
                        edit,
                    }));
                }
                let action = match &press.key {
                    _ if crate::interaction::completion_chord(
                        &press.key,
                        press.physical_key,
                        press.modifiers,
                    ) =>
                    {
                        Some(EditorLspAction::Complete)
                    }
                    _ if press.modifiers.alt()
                        && press.modifiers.shift()
                        && !press.modifiers.control()
                        && !press.modifiers.logo()
                        && press.physical_key
                            == iced::keyboard::key::Physical::Code(
                                iced::keyboard::key::Code::KeyF,
                            ) =>
                    {
                        Some(EditorLspAction::Format)
                    }
                    // For whoever switches input sources with Control+Space.
                    Key::Named(Named::Escape)
                        if cfg!(target_os = "macos")
                            && press.modifiers.alt()
                            && !press.modifiers.control()
                            && !press.modifiers.logo() =>
                    {
                        Some(EditorLspAction::Complete)
                    }
                    Key::Named(Named::F8)
                        if !press.modifiers.control()
                            && !press.modifiers.alt()
                            && !press.modifiers.logo() =>
                    {
                        Some(EditorLspAction::Diagnostic(!press.modifiers.shift()))
                    }
                    Key::Named(Named::F2) if press.modifiers.is_empty() => {
                        Some(EditorLspAction::Refactor(RefactorAction::StartRename(None)))
                    }
                    Key::Named(Named::F6)
                        if press.modifiers == iced::keyboard::Modifiers::SHIFT =>
                    {
                        Some(EditorLspAction::Refactor(RefactorAction::StartRename(None)))
                    }
                    _ if quick_fix_chord(&press) => {
                        Some(EditorLspAction::Refactor(RefactorAction::ListFixes(None)))
                    }
                    Key::Named(Named::F12) => Some(if press.modifiers.shift() {
                        EditorLspAction::References(None)
                    } else {
                        EditorLspAction::Definition(None)
                    }),
                    Key::Named(Named::Escape) if runtime.has_editor_results() => {
                        Some(EditorLspAction::Dismiss)
                    }
                    Key::Named(Named::ArrowDown) if has_choices => {
                        Some(EditorLspAction::Next(true))
                    }
                    Key::Named(Named::ArrowUp) if has_choices => Some(EditorLspAction::Next(false)),
                    Key::Named(Named::Tab | Named::Enter) if selected_fix.is_some() => selected_fix
                        .map(|(index, list)| {
                            EditorLspAction::Refactor(RefactorAction::TakeFix { index, list })
                        }),
                    Key::Named(Named::Tab | Named::Enter) if has_completions => {
                        let index = runtime.language.selected;
                        runtime
                            .completion_target(card, index)
                            .map(|target| EditorLspAction::Choose { index, target })
                    }
                    _ => None,
                };
                action
                    .map(|action| {
                        text_editor::Binding::Custom(RepositoryAction::Language { card, action })
                    })
                    // Tab indents rather than moving focus out of the
                    // buffer, once a completion has not claimed it, unless
                    // the reader asked for Tab to move focus.
                    .or_else(|| {
                        text_editor::indentation_edit(&press)
                            .filter(|_| !tab_moves)
                            .map(|edit| {
                                text_editor::Binding::Custom(RepositoryAction::EditorAction {
                                    card,
                                    action: text_editor::Action::Edit(edit),
                                })
                            })
                    })
                    .or_else(|| {
                        let selected = document.content.selected_cursor().selection.is_some();
                        text_editor::default_bindings(press, selected)
                    })
                    // The edit half of a Cut is refused during a Reload's
                    // read, so the chord only copies rather than taking text
                    // to the clipboard while leaving it in place.
                    .map(|binding| match binding {
                        text_editor::Binding::Cut if reading => text_editor::Binding::Copy,
                        binding => binding,
                    })
            });
        let editor =
            editor.on_action(move |action| RepositoryAction::EditorAction { card, action });
        crate::interaction::context_menu(
            editor,
            editor_context_menu(
                card,
                document,
                reading,
                runtime.lsp_document.is_some(),
                runtime.language.context_menu_at,
            ),
        )
    };
    // While a Reload reads the file, the buffer stays on screen and takes no
    // typing; a label over its corner says why, without moving the text.
    let content = if reading && runtime.reading_shown {
        let label = widget::container(crate::design::caption("Reading the file\u{2026}"))
            .padding([space::XXS, space::S])
            .class(cosmic::theme::Container::custom(|theme| {
                iced::widget::container::Style {
                    background: Some(iced::Background::Color(crate::design::raised(theme))),
                    border: iced::Border {
                        radius: theme.cosmic().corner_radii.radius_s.into(),
                        width: 1.0,
                        color: crate::design::hairline(theme),
                    },
                    ..Default::default()
                }
            }));
        let overlay = widget::container(label)
            .width(Length::Fill)
            .align_x(Alignment::End)
            .padding(space::S);
        iced::widget::Stack::with_children([content, overlay.into()]).into()
    } else {
        content
    };
    // Below the editor, in a slot of its own: a notice that comes and goes
    // takes room from the bottom of the view, and the text the reader is
    // looking at stays where it is rather than moving down and back.
    let error_slot = widget::column::with_children(error_rows).width(Length::Fill);
    widget::column::with_children([content, error_slot.into()])
        .height(Length::Fill)
        .into()
}

fn diff_toolbar_button_style(selected: bool) -> cosmic::theme::Button {
    let appearance = move |focused: bool, hovered: bool, pressed: bool, theme: &cosmic::Theme| {
        let on: iced::Color = theme.current_container().component.on.into();
        let (background, ink) = if pressed {
            (
                Some(iced::Background::Color(crate::ui_controls::pressed_fill(
                    theme,
                ))),
                on,
            )
        } else if selected {
            (
                Some(iced::Background::Color(crate::ui_controls::selected_fill(
                    theme,
                ))),
                on,
            )
        } else if hovered {
            (
                Some(iced::Background::Color(crate::ui_controls::hover_fill(
                    theme,
                ))),
                on,
            )
        } else if focused {
            (None, on)
        } else {
            (None, crate::design::muted_icon_color(theme))
        };
        crate::ui_controls::focus_ring(
            widget::button::Style {
                background,
                text_color: Some(ink),
                icon_color: Some(ink),
                ..crate::design::button_style()
            },
            focused,
            theme,
        )
    };
    cosmic::theme::Button::Custom {
        active: Box::new(move |focused, theme| appearance(focused, false, false, theme)),
        disabled: Box::new(move |theme| widget::button::Style {
            text_color: Some(crate::design::disabled_color(theme)),
            icon_color: Some(crate::design::disabled_icon_color(theme)),
            background: selected
                .then(|| iced::Background::Color(crate::ui_controls::hover_fill(theme))),
            ..appearance(false, false, false, theme)
        }),
        hovered: Box::new(move |focused, theme| appearance(focused, true, false, theme)),
        pressed: Box::new(move |focused, theme| appearance(focused, true, true, theme)),
    }
}

fn diff_toolbar_label(label: &'static str, active: bool) -> Element<'static, RepositoryAction> {
    widget::text(label)
        .size(11.5)
        .line_height(iced::widget::text::LineHeight::Absolute(16.0.into()))
        .font(if active {
            crate::design::heading_font()
        } else {
            cosmic::font::default()
        })
        .wrapping(iced::widget::text::Wrapping::None)
        .into()
}

fn diff_toggle_button<'a>(
    icon: Icon,
    label: &'static str,
    name: &'static str,
    pressed: bool,
    id: Option<widget::Id>,
    on_press: Option<RepositoryAction>,
) -> Element<'a, RepositoryAction> {
    let content = widget::row::with_children(vec![
        widget::icon(icon.handle())
            .size(crate::design::LEADING_ICON_SIZE)
            .into(),
        diff_toolbar_label(label, pressed),
    ])
    .spacing(space::XS)
    .align_y(Alignment::Center);
    let mut button = widget::button::custom(
        widget::container(content)
            .class(crate::design::transparent())
            .center_y(Length::Fill),
    )
    .padding([0.0, space::S])
    .height(crate::design::DENSE_ROW_HEIGHT)
    .name(name)
    .class(diff_toolbar_button_style(pressed))
    .on_press_maybe(on_press);
    if let Some(id) = id {
        button = button.id(id);
    }
    crate::interaction::pressed(crate::interaction::tooltip(button, name), pressed)
}

fn diff_step_button<'a>(
    icon: Icon,
    label: &'static str,
    leading_icon: bool,
    name: &'static str,
    chord: Option<String>,
    on_press: Option<RepositoryAction>,
) -> Element<'a, RepositoryAction> {
    let glyph: Element<'a, RepositoryAction> = widget::icon(icon.handle())
        .size(crate::design::LEADING_ICON_SIZE)
        .into();
    let text = diff_toolbar_label(label, false);
    let children = if leading_icon {
        vec![glyph, text]
    } else {
        vec![text, glyph]
    };
    let content = widget::row::with_children(children)
        .spacing(space::XS)
        .align_y(Alignment::Center);
    let button = widget::button::custom(
        widget::container(content)
            .class(crate::design::transparent())
            .center_y(Length::Fill),
    )
    .padding([0.0, space::S])
    .height(crate::design::DENSE_ROW_HEIGHT)
    .name(name)
    .class(diff_toolbar_button_style(false))
    .on_press_maybe(on_press);
    match chord {
        Some(chord) => crate::interaction::tooltip(
            button,
            crate::interaction::RichTip::new(name).shortcut(chord),
        ),
        None => crate::interaction::tooltip(button, name),
    }
}

fn diff_basis_controls(
    card: CardId,
    runtime: &RepositoryRuntime,
    labelled: bool,
) -> Element<'_, RepositoryAction> {
    let selected = match &runtime.basis_resolution {
        Some(BasisResolution::Resolving(choice)) => Some(BasisChoice::Committed(*choice)),
        Some(BasisResolution::NeedsBase(_)) => {
            Some(BasisChoice::Committed(CommittedChoice::Branch))
        }
        Some(BasisResolution::NoCommits | BasisResolution::Unavailable(_)) => None,
        None => basis_choice(&runtime.diff_basis),
    };
    let unstaged = runtime.can_select_diff_basis(&DiffBasis::IndexToWorktree);
    let staged = runtime.can_select_diff_basis(&DiffBasis::HeadToIndex);
    let branch = runtime.can_select_committed_basis(CommittedChoice::Branch);
    let last_commit = runtime.can_select_committed_basis(CommittedChoice::LastCommit);
    if labelled {
        return crate::ui_controls::segmented_compact(vec![
            crate::ui_controls::Segment::new(
                "Unstaged",
                unstaged && selected == Some(BasisChoice::Unstaged),
            )
            .name("Unstaged changes")
            .tooltip("Unstaged changes")
            .on_press_maybe(unstaged.then(|| RepositoryAction::ApplyDiffBasis {
                card,
                basis: DiffBasis::IndexToWorktree,
            })),
            crate::ui_controls::Segment::new(
                "Staged",
                staged && selected == Some(BasisChoice::Staged),
            )
            .name("Staged changes")
            .tooltip("Staged changes")
            .on_press_maybe(staged.then(|| RepositoryAction::ApplyDiffBasis {
                card,
                basis: DiffBasis::HeadToIndex,
            })),
            crate::ui_controls::Segment::new(
                "Branch",
                branch && selected == Some(BasisChoice::Committed(CommittedChoice::Branch)),
            )
            .name("Compare branch with base")
            .tooltip("Compare branch with base")
            .on_press_maybe(branch.then(|| RepositoryAction::SelectCommittedBasis {
                card,
                choice: CommittedChoice::Branch,
            })),
            crate::ui_controls::Segment::new(
                "Commit",
                last_commit
                    && selected == Some(BasisChoice::Committed(CommittedChoice::LastCommit)),
            )
            .name("Last commit changes")
            .tooltip("Last commit changes")
            .on_press_maybe(last_commit.then(|| {
                RepositoryAction::SelectCommittedBasis {
                    card,
                    choice: CommittedChoice::LastCommit,
                }
            })),
        ]);
    }
    crate::ui_controls::segmented_controls(vec![
        icon_button(Icon::Changes, "Unstaged changes")
            .selected(unstaged && selected == Some(BasisChoice::Unstaged))
            .on_press_maybe(unstaged.then(|| RepositoryAction::ApplyDiffBasis {
                card,
                basis: DiffBasis::IndexToWorktree,
            }))
            .into(),
        icon_button(Icon::Check, "Staged changes")
            .selected(staged && selected == Some(BasisChoice::Staged))
            .on_press_maybe(staged.then(|| RepositoryAction::ApplyDiffBasis {
                card,
                basis: DiffBasis::HeadToIndex,
            }))
            .into(),
        icon_button(branch_comparison_icon(), "Compare branch with base")
            .selected(branch && selected == Some(BasisChoice::Committed(CommittedChoice::Branch)))
            .on_press_maybe(branch.then(|| RepositoryAction::SelectCommittedBasis {
                card,
                choice: CommittedChoice::Branch,
            }))
            .into(),
        icon_button(Icon::History, "Last commit changes")
            .selected(
                last_commit
                    && selected == Some(BasisChoice::Committed(CommittedChoice::LastCommit)),
            )
            .on_press_maybe(last_commit.then(|| RepositoryAction::SelectCommittedBasis {
                card,
                choice: CommittedChoice::LastCommit,
            }))
            .into(),
    ])
}

fn diff_review_controls<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    chords: &crate::shortcut_hints::EditorChords,
    [previous_file, next_file]: [bool; 2],
    labelled: bool,
) -> Vec<Element<'a, RepositoryAction>> {
    let steps = |forward: bool, file: bool| {
        (runtime.can_navigate_diff() && runtime.change_target(forward).is_some())
            || (file && runtime.ends_changes(forward))
    };
    let model = match runtime.displayed_diff_state() {
        Some(DiffState::Ready(RenderedDiff::Text { model, .. }, _)) => Some(model),
        _ => None,
    };
    let change_count = model.map_or(0, |model| model.change_starts(runtime.diff_mode).len());
    let can_layout = runtime.can_change_diff_layout();
    let mode = if labelled {
        crate::ui_controls::segmented_compact(vec![
            crate::ui_controls::Segment::new(
                "Unified",
                can_layout && runtime.diff_mode == DiffMode::Inline,
            )
            .name("Unified diff")
            .tooltip("Unified diff")
            .on_press_maybe(
                can_layout.then(|| RepositoryAction::ApplyDiffMode { card, split: false }),
            ),
            crate::ui_controls::Segment::new(
                "Split",
                can_layout && runtime.diff_mode == DiffMode::Split,
            )
            .name("Side-by-side diff")
            .tooltip("Side-by-side diff")
            .on_press_maybe(
                can_layout.then(|| RepositoryAction::ApplyDiffMode { card, split: true }),
            ),
        ])
    } else {
        crate::ui_controls::segmented_controls(vec![
            icon_button(Icon::List, "Unified diff")
                .selected(can_layout && runtime.diff_mode == DiffMode::Inline)
                .on_press_maybe(
                    can_layout.then(|| RepositoryAction::ApplyDiffMode { card, split: false }),
                )
                .into(),
            icon_button(Icon::Diff, "Side-by-side diff")
                .selected(can_layout && runtime.diff_mode == DiffMode::Split)
                .on_press_maybe(
                    can_layout.then(|| RepositoryAction::ApplyDiffMode { card, split: true }),
                )
                .into(),
        ])
    };
    let options = if labelled {
        widget::row::with_children(vec![
            diff_toggle_button(
                Icon::Wrap,
                "Wrap",
                "Wrap long lines",
                runtime.wraps_diff(),
                None,
                can_layout.then_some(RepositoryAction::ToggleDiffWrap { card }),
            ),
            diff_toggle_button(
                Icon::Whitespace,
                "Ignore whitespace",
                "Ignore whitespace",
                runtime.diff_ignore_whitespace,
                Some(whitespace_toggle_id(card)),
                can_layout.then_some(RepositoryAction::SetDiffIgnoreWhitespace {
                    card,
                    ignore: !runtime.diff_ignore_whitespace,
                }),
            ),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .into()
    } else {
        toolbar_group(vec![
            icon_button(Icon::Wrap, "Wrap long lines")
                .pressed(runtime.wraps_diff())
                .on_press_maybe(can_layout.then_some(RepositoryAction::ToggleDiffWrap { card }))
                .into(),
            icon_button(Icon::Whitespace, "Ignore whitespace")
                .id(whitespace_toggle_id(card))
                .pressed(runtime.diff_ignore_whitespace)
                .on_press_maybe(
                    can_layout.then_some(RepositoryAction::SetDiffIgnoreWhitespace {
                        card,
                        ignore: !runtime.diff_ignore_whitespace,
                    }),
                )
                .into(),
        ])
    };
    let previous_action =
        steps(false, previous_file).then(|| RepositoryAction::PreviousChange { card });
    let next_action = steps(true, next_file).then(|| RepositoryAction::NextChange { card });
    let counter = crate::interaction::tooltip(
        // A fixed width, because this label sits between the two
        // controls a reader presses repeatedly and "1/4" and "12/128"
        // are different widths. The text fills that width so the
        // label, not its box, is what is centred.
        widget::container(
            crate::design::caption(if change_count == 0 {
                "—".into()
            } else {
                format!("{}/{change_count}", runtime.diff_change + 1)
            })
            .width(Length::Fill)
            .center(),
        )
        .width(Length::Fixed(crate::design::STEPPER_LABEL_WIDTH)),
        if change_count == 0 {
            "No changes".to_owned()
        } else {
            format!("Change {} of {change_count}", runtime.diff_change + 1)
        },
    );
    let navigation = if labelled {
        toolbar_group(vec![
            diff_step_button(
                Icon::ChevronUp,
                "Prev",
                true,
                "Previous change",
                chords.previous_change.clone(),
                previous_action,
            ),
            counter,
            diff_step_button(
                Icon::ChevronDown,
                "Next",
                false,
                "Next change",
                chords.next_change.clone(),
                next_action,
            ),
        ])
    } else {
        toolbar_group(vec![
            icon_button(Icon::ChevronUp, "Previous change")
                .chord(chords.previous_change.clone())
                .on_press_maybe(previous_action)
                .into(),
            counter,
            icon_button(Icon::ChevronDown, "Next change")
                .chord(chords.next_change.clone())
                .on_press_maybe(next_action)
                .into(),
        ])
    };
    let mut controls = vec![
        crate::interaction::tooltip(
            widget::container(
                if runtime.mutation_refresh_pending
                    || runtime.finds_change()
                    || (runtime.stale_diff.is_some()
                        && matches!(
                            runtime.diff_state(&runtime.diff_basis),
                            Some(DiffState::Loading { .. })
                        ))
                {
                    crate::ui_controls::activity_spinner(
                        f32::from(crate::design::ROW_ICON_SIZE),
                        crate::design::muted_icon_color,
                    )
                } else {
                    iced::widget::Space::new().into()
                },
            )
            .width(crate::design::ROW_ICON_SIZE)
            .height(crate::design::ROW_ICON_SIZE),
            "Refreshing diff",
        ),
        mode,
        options,
        // Navigation commands are a plain cluster, distinct from mode choices.
        navigation,
    ];
    if runtime.can_retry_diff() {
        controls.push(toolbar_group(vec![
            icon_button(Icon::Refresh, "Retry diff")
                .on_press(RepositoryAction::RetryDiff { card })
                .into(),
        ]));
    }
    if let Some(model) = model
        && let counts = crate::repository::line_change_counts(
            Some(u64::from(model.additions)),
            Some(u64::from(model.deletions)),
        )
        && !counts.is_empty()
    {
        controls.push(crate::interaction::tooltip(
            crate::ui_controls::change_counts(&counts),
            match runtime.diff_state(&runtime.diff_basis) {
                Some(DiffState::Ready(
                    RenderedDiff::Text {
                        old_label,
                        new_label,
                        ..
                    },
                    _,
                )) => format!(
                    "{}: {old_label} → {new_label}",
                    basis_label(&runtime.diff_basis)
                ),
                _ => basis_label(&runtime.diff_basis),
            },
        ));
    }
    controls
}

pub(super) fn diff_surface<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    review: Option<&'a crate::pull_request_review::State>,
) -> Element<'a, RepositoryAction> {
    if runtime.mutation_refresh_pending
        && runtime.displayed_diff_state().is_none()
        && !runtime.diff_basis.is_immutable()
    {
        return match &runtime.files {
            FileListState::Failed(error) => comparison_failed(
                (!runtime.file_list_loading).then_some(RepositoryAction::RefreshFiles { card }),
                "Could not refresh file status",
                error,
            ),
            _ => loading(),
        };
    }
    // A failed live-buffer comparison has to be said rather than papered over
    // with the model it superseded, which describes text the buffer no longer
    // holds.
    if let Some(error) = runtime.working_diff_failure() {
        return comparison_failed(
            runtime
                .can_retry_diff()
                .then_some(RepositoryAction::RetryDiff { card }),
            "Could not compare the working buffer",
            error,
        );
    }
    match &runtime.basis_resolution {
        Some(BasisResolution::Resolving(_)) => loading(),
        Some(BasisResolution::NeedsBase(candidates)) => base_choice_view(card, candidates),
        Some(BasisResolution::NoCommits) => information_state(
            "Comparison unavailable",
            "This branch has no commits yet, so there is nothing to compare.",
        ),
        Some(BasisResolution::Unavailable(message)) => {
            information_state("Comparison unavailable", message.clone())
        }
        None => match runtime.displayed_diff_state() {
            None if runtime.lost_change() => information_state(
                "No changes left",
                "This file has no uncommitted changes any more.",
            ),
            None if runtime.diff_basis == DiffBasis::IndexToWorktree
                && runtime.subject_has_changes(true)
                && !runtime.subject_has_changes(false) =>
            {
                let mut state = crate::ui_controls::placeholder("Nothing unstaged")
                    .icon(Icon::Info)
                    .detail(match runtime.others_unstaged() {
                        0 => "Every change in this worktree is staged.".to_owned(),
                        1 => "All of this file’s changes are staged. One other file has changes that aren’t."
                            .to_owned(),
                        others => format!(
                            "All of this file’s changes are staged. {others} other files have changes that aren’t."
                        ),
                    });
                if runtime.can_select_diff_basis(&DiffBasis::HeadToIndex) {
                    state = state.action(
                        crate::ui_controls::button::secondary("View staged changes").on_press(
                            RepositoryAction::ApplyDiffBasis {
                                card,
                                basis: DiffBasis::HeadToIndex,
                            },
                        ),
                    );
                }
                state.into()
            }
            None if runtime.diff_basis == DiffBasis::HeadToIndex
                && runtime.subject_has_changes(false)
                && !runtime.subject_has_changes(true) =>
            {
                let mut state = crate::ui_controls::placeholder("Nothing staged")
                    .icon(Icon::Info)
                    .detail("None of this file’s changes are staged.");
                if runtime.can_select_diff_basis(&DiffBasis::IndexToWorktree) {
                    state = state.action(
                        crate::ui_controls::button::secondary("View unstaged changes").on_press(
                            RepositoryAction::ApplyDiffBasis {
                                card,
                                basis: DiffBasis::IndexToWorktree,
                            },
                        ),
                    );
                }
                state.into()
            }
            None => information_state(
                "Nothing to compare",
                "This file has nothing to show for the selected comparison.",
            ),
            Some(DiffState::Loading { .. }) => loading(),
            Some(DiffState::Ready(
                RenderedDiff::Text {
                    model,
                    old_label,
                    new_label,
                },
                _,
            )) => {
                if model.line_counts == [0; 2] {
                    // An empty file has no line a review could keep on screen.
                    let (title, detail) = same_text_summary(runtime, model, old_label, new_label);
                    under_discussion(card, runtime, review, |height| {
                        information_state_height(title, detail, height)
                    })
                } else {
                    diff_model_view(card, runtime, model, old_label, new_label, review)
                }
            }
            Some(DiffState::Ready(RenderedDiff::NoText(content), _)) => {
                under_discussion(card, runtime, review, |height| {
                    conflict_view(card, runtime, content, height)
                        .unwrap_or_else(|| no_text_view_height(content, height))
                })
            }
            Some(DiffState::Ready(RenderedDiff::Error(error), _)) => comparison_failed(
                runtime
                    .can_retry_diff()
                    .then_some(RepositoryAction::RetryDiff { card }),
                "Could not compute diff",
                error,
            ),
        },
    }
}

/// What stands in for the lines of a file that has none, under the discussion
/// or the open draft about the whole file if there is one. `page` is given the
/// height it takes.
fn under_discussion<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    review: Option<&'a crate::pull_request_review::State>,
    page: impl FnOnce(Length) -> Element<'a, RepositoryAction>,
) -> Element<'a, RepositoryAction> {
    let discussed = review.and_then(|review| {
        let path = runtime.selected.as_ref()?.path.to_str()?;
        review
            .has_leading_annotation(path, [0; 2])
            .then_some((review, path))
    });
    let Some((review, path)) = discussed else {
        return page(Length::Fill);
    };
    widget::scrollable(
        widget::column::with_children([
            review
                .leading_annotation(path, [0; 2])
                .map(move |action| RepositoryAction::Review { card, action }),
            page(Length::Shrink),
        ])
        .width(Length::Fill),
    )
    .height(Length::Fill)
    .width(Length::Fill)
    .into()
}

/// A comparison with no text rows, reported as the fact it is.
///
/// A conflicted path is drawn as its stages, never as a two-sided diff: it has
/// no single old side, and pretending otherwise would claim the file had been
/// added.
fn no_text_view(content: &DiffContent) -> Element<'static, RepositoryAction> {
    no_text_view_height(content, Length::Fill)
}

fn no_text_view_height(
    content: &DiffContent,
    height: Length,
) -> Element<'static, RepositoryAction> {
    let (title, detail) = no_text_summary(content);
    information_state_height(title, detail, height)
}

/// What a comparison with no text rows is, as a heading and what each side
/// is, one per line: a side that is text or missing says what became of it.
pub fn no_text_summary(content: &DiffContent) -> (String, String) {
    match content {
        DiffContent::Comparison {
            old,
            new,
            old_label,
            new_label,
        } => (
            format!("No text diff between {old_label} and {new_label}"),
            [(old_label, old), (new_label, new)]
                .into_iter()
                .map(|(label, side)| format!("{label}: {}", side_detail(side)))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        DiffContent::Unmerged {
            base,
            ours,
            theirs,
            worktree,
            conflict: _,
        } => (
            "This path is conflicted".into(),
            [
                ("Common ancestor", base),
                ("Ours", ours),
                ("Theirs", theirs),
                ("Working tree", worktree),
            ]
            .into_iter()
            .map(|(label, side)| format!("{label}: {}", side_detail(side)))
            .collect::<Vec<_>>()
            .join("\n"),
        ),
    }
}

/// The two sides of a conflict and a way to keep either. `None` for one that
/// can't be resolved from here, such as one an older device sent.
fn conflict_view(
    card: CardId,
    runtime: &RepositoryRuntime,
    content: &DiffContent,
    height: Length,
) -> Option<Element<'static, RepositoryAction>> {
    let DiffContent::Unmerged {
        ours,
        theirs,
        worktree,
        conflict: Some(conflict),
        ..
    } = content
    else {
        return None;
    };
    let offered = runtime.can_resolve_conflict();
    let gone = *ours == DiffSide::Absent && *theirs == DiffSide::Absent;
    let choice = |keep, name: &str, side: &DiffSide| -> Element<'static, RepositoryAction> {
        let (label, detail, spoken) = match side {
            DiffSide::Absent if gone => (
                "Delete the file",
                "Neither side has a file here.".to_owned(),
                "Delete the file, as both sides did".to_owned(),
            ),
            DiffSide::Absent if *worktree == DiffSide::Absent => (
                "Keep it deleted",
                "has no such file".to_owned(),
                format!("Keep the file deleted, as in {name}"),
            ),
            DiffSide::Absent => (
                "Delete the file",
                "has no such file".to_owned(),
                format!("Delete the file, as in {name}"),
            ),
            side => (
                "Keep this version",
                side_detail(side),
                format!("Keep the version of {name}"),
            ),
        };
        widget::row::with_children([
            widget::column::with_children([
                crate::design::body(name.to_owned())
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
                crate::design::caption(detail)
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
            ])
            .width(Length::Fill)
            .into(),
            crate::ui_controls::button::secondary(label)
                .name(spoken)
                .on_press_maybe(offered.then(|| RepositoryAction::ResolveConflict {
                    card,
                    shown: Box::new(conflict.shown.clone()),
                    keep,
                }))
                .into(),
        ])
        .align_y(Alignment::Center)
        .spacing(space::M)
        .into()
    };
    let mut rows: Vec<Element<'static, RepositoryAction>> = vec![
        crate::design::title("This file is in conflict").into(),
        crate::design::body(match worktree {
            _ if gone => "Both sides deleted or renamed it.",
            DiffSide::Text { .. } => {
                "Keep one version, or edit the file, which has both, and then mark it resolved."
            }
            _ => "Choose the version to keep.",
        })
        .wrapping(iced::widget::text::Wrapping::Word)
        .into(),
    ];
    if gone {
        rows.push(choice(ConflictSide::Ours, "Deleted on both sides", ours));
    } else {
        rows.push(choice(ConflictSide::Ours, &conflict.ours, ours));
        rows.push(choice(ConflictSide::Theirs, &conflict.theirs, theirs));
    }
    if [ours, theirs]
        .iter()
        .any(|side| matches!(side, DiffSide::Submodule { .. }))
    {
        rows.push(
            crate::design::caption(
                "Choosing a submodule's commit records it and leaves the submodule's folder as it is.",
            )
            .wrapping(iced::widget::text::Wrapping::Word)
            .into(),
        );
    }
    if runtime.can_edit_conflicts() {
        rows.push(
            crate::ui_controls::button::secondary("Resolve in the file")
                .description("Choose for each conflict in the text by itself")
                .on_press(RepositoryAction::EditConflicts { card })
                .into(),
        );
    }
    if runtime.blocks_navigation() {
        rows.push(
            crate::design::caption("Save or discard your edits to choose a version.")
                .wrapping(iced::widget::text::Wrapping::Word)
                .into(),
        );
    }
    let card = widget::container(widget::column::with_children(rows).spacing(space::M))
        .class(cosmic::theme::Container::Card)
        .padding(space::XL)
        .max_width(620);
    // A short pane still reaches the buttons.
    let card = widget::container(card)
        .center_x(Length::Fill)
        .padding(space::M);
    Some(match height {
        Length::Fill => widget::container(widget::scrollable(card).width(Length::Fill))
            .center_y(Length::Fill)
            .into(),
        _ => card.into(),
    })
}

/// The base-ref picker a branch comparison falls back to.
///
/// Reached exactly when this repository has no `refs/remotes/<remote>/HEAD`,
/// which is what a remote added by hand rather than by cloning never gets. A
/// name is never guessed: the refs that could serve are offered instead.
fn base_choice_view(
    card: CardId,
    candidates: &[ValidatedRefName],
) -> Element<'static, RepositoryAction> {
    let mut rows: Vec<Element<'static, RepositoryAction>> = vec![
        crate::design::title("Choose a branch comparison base").into(),
        crate::design::body(
            "This repository has no remote HEAD to take a default base from, so there is no branch to compare against yet.",
        )
        .wrapping(iced::widget::text::Wrapping::Word)
        .into(),
    ];
    if candidates.is_empty() {
        rows.push(
            crate::design::body(
                "It also has no other ref to offer. Fetch a remote, or point refs/remotes/<remote>/HEAD at its default branch.",
            )
            .wrapping(iced::widget::text::Wrapping::Word)
            .into(),
        );
    } else {
        let labels: Vec<String> = candidates
            .iter()
            .map(|base_ref| base_ref.short_name().to_owned())
            .collect();
        let refs = candidates.to_vec();
        rows.push(
            crate::ui_controls::field::select(labels, None, move |index| {
                // The dropdown reports an index into the very list it was given.
                RepositoryAction::SelectBranchBase {
                    card,
                    base_ref: refs[index].clone(),
                }
            })
            .name("Base branch")
            .into(),
        );
    }
    widget::container(
        widget::container(
            widget::column::with_children(rows)
                .align_x(Alignment::Center)
                .spacing(space::M),
        )
        .class(cosmic::theme::Container::Card)
        .padding(space::XL)
        .max_width(620),
    )
    .center(Length::Fill)
    .into()
}

/// What became of a file whose text is the same on both sides, as a heading
/// and a sentence.
fn same_text_summary(
    runtime: &RepositoryRuntime,
    model: &DiffModel,
    old_label: &str,
    new_label: &str,
) -> (&'static str, String) {
    match model.absent {
        [true, false] => {
            return (
                "Empty file added",
                format!("The file is empty in {new_label}."),
            );
        }
        [false, true] => {
            return (
                "Empty file deleted",
                format!("The file was empty in {old_label}."),
            );
        }
        _ => {}
    }
    let mode = mode_change(model);
    let Some(source) = runtime.comparison_old_path() else {
        return (
            mode.unwrap_or("No content changes"),
            format!("{old_label} and {new_label} hold identical text."),
        );
    };
    let same = format!("Same text as {}.", source.display());
    // Committed changes are listed without looking for copies.
    let renamed = runtime.diff_basis.is_immutable()
        || runtime.subject_file().is_some_and(|file| {
            matches!(
                file.old_path(&runtime.diff_basis),
                Some(OldPath::Renamed(_))
            )
        });
    match (renamed, mode) {
        (true, None) => ("Renamed", same),
        (true, Some(mode)) => ("Renamed", format!("{same} {mode}.")),
        (false, mode) => (mode.unwrap_or("No content changes"), same),
    }
}

/// A comparison without a changed line, which still has something to say when
/// the reader chose not to see what changed.
fn no_changes_view<'a>(
    card: CardId,
    runtime: &RepositoryRuntime,
    model: &DiffModel,
    old_label: &str,
    new_label: &str,
) -> Element<'a, RepositoryAction> {
    if model.hidden_whitespace() == 0 {
        let (title, detail) = same_text_summary(runtime, model, old_label, new_label);
        return information_state(title, detail);
    }
    let (title, detail) = match mode_change(model) {
        Some(mode) => (
            mode,
            format!(
                "The text of {old_label} and {new_label} differs only in spaces, tabs or line endings."
            ),
        ),
        None => (
            "Only whitespace changed",
            format!("{old_label} and {new_label} differ only in spaces, tabs or line endings."),
        ),
    };
    crate::ui_controls::placeholder(title)
        .icon(Icon::Info)
        .detail(detail)
        .action(
            crate::ui_controls::button::secondary("Show whitespace").on_press_maybe(
                runtime.can_change_diff_layout().then_some(
                    RepositoryAction::SetDiffIgnoreWhitespace {
                        card,
                        ignore: false,
                    },
                ),
            ),
        )
        .into()
}

pub(super) fn diff_model_view<'a>(
    card: CardId,
    runtime: &'a RepositoryRuntime,
    model: &'a DiffModel,
    old_label: &'a str,
    new_label: &'a str,
    review: Option<&'a crate::pull_request_review::State>,
) -> Element<'a, RepositoryAction> {
    // A review's discussions are on the lines, which then stay on screen.
    let unchanged = model.is_empty()
        && review
            .is_none_or(|_| model.hidden_whitespace() > 0 && !runtime.shows_unchanged_lines(model));
    let rows: Element<'a, RepositoryAction> = if unchanged {
        no_changes_view(card, runtime, model, old_label, new_label)
    } else {
        let mode = runtime.diff_mode;
        let typography = runtime.diff_typography();
        let gutter = typography.gutter_width(model.row_count(DiffMode::Inline));
        let layout = runtime
            .diff_layout()
            .expect("rendered comparison owns its row layout");
        // Until the lines are measured they are drawn whole.
        let wrapped = layout.wrapped(mode);
        let rows = layout.rows(mode);
        let folded = layout.folded(mode);
        let context = review.and_then(|review| {
            let path = runtime.selected.as_ref()?.path.to_str()?;
            Some(DiffReviewContext::new(card, runtime, review, path, model))
        });
        let read = move |size: iced::Size| {
            let mut mount = DiffMount::read(
                size,
                DiffScrollGeometry::new(size.width, gutter, mode),
                wrapped.map_or_else(|| typography.code_width(model), |wrapped| wrapped.width),
                rows,
                runtime.live_diff_viewport(),
                runtime.live_diff_horizontal(),
            );
            if size.height.is_finite() && size.height > 0.0 {
                runtime.diff_viewport_height.set(size.height);
            }
            let shows_cards = context.is_some_and(|ctx| {
                ctx.has_leading_annotation()
                    || (mount.visible.start..mount.visible.end).any(|index| {
                        let DisplayRow::Code(row) = folded.row(index) else {
                            return false;
                        };
                        let (old, new) = diff_row_lines(model, mode, row);
                        ctx.has_annotation(old, new)
                    })
            });
            mount.cards = shows_cards.then_some(Unsettled);
            mount
        };
        crate::ui_controls::responsive_reading(read, move |size, mount| {
            #[cfg(test)]
            DIFF_PAGES_BUILT.set(DIFF_PAGES_BUILT.get() + 1);
            // One native two-axis scrollable owns both coordinates. The canvas
            // counter-translates the fixed gutters/center; only code moves in X.
            let &DiffMount {
                code_width,
                horizontal,
                viewport_height,
                visible,
                ..
            } = mount;
            let geometry = DiffScrollGeometry::new(size.width, gutter, mode);
            // A hunk's buttons lie over the end of its first row, and a
            // wrapped line can't be scrolled out from under them.
            let available = geometry.code_viewport
                - 2.0 * DIFF_ROW_PADDING
                - hunk_controls_width(runtime.hunk_offers());
            let viewport_width = geometry.viewport_width;
            let overflow = geometry.overflow(code_width);
            let palette = DiffPalette::new(&mount.theme);
            // Only mounted rows and the sparse set of previously measured
            // annotations are inspected; large unchanged files stay virtual.
            let retained: BTreeMap<usize, f32> = rows
                .annotations()
                .iter()
                .filter(|(index, _)| {
                    let DisplayRow::Code(row) = folded.row(**index) else {
                        return false;
                    };
                    context.is_some_and(|ctx| {
                        let (old, new) = diff_row_lines(model, mode, row);
                        ctx.has_annotation(old, new)
                    })
                })
                .map(|(row, height)| (*row, *height))
                .collect();
            let mut children: Vec<(DiffChild, Element<'a, RepositoryAction>)> =
                Vec::with_capacity(visible.end - visible.start + 4);
            let mut slots = Vec::new();
            if let Some(ctx) = context.filter(|ctx| ctx.has_leading_annotation()) {
                slots.push((children.len(), None));
                children.push((DiffChild::Leading, ctx.annotation(None, None, true)));
            }
            if visible.top_space > 0.0 {
                children.push((
                    DiffChild::Above,
                    iced::widget::Space::new().height(visible.top_space).into(),
                ));
            }
            for index in visible.start..visible.end {
                let row = match folded.row(index) {
                    DisplayRow::Code(row) => row,
                    DisplayRow::Fold { fold, rows: hidden } => {
                        let discussions = context.map_or(0, |ctx| {
                            let (first, last) = (
                                diff_row_lines(model, mode, hidden.start),
                                diff_row_lines(model, mode, hidden.end - 1),
                            );
                            let [first_old, first_new] = ctx.lines(first.0, first.1);
                            let [last_old, last_new] = ctx.lines(last.0, last.1);
                            ctx.review.discussions_within(
                                ctx.path,
                                first_old.unwrap_or(0)..=last_old.unwrap_or(0),
                                first_new.unwrap_or(0)..=last_new.unwrap_or(0),
                            )
                        });
                        let wash = crate::text_selection::document::wash(
                            std::rc::Rc::new(runtime),
                            hidden.clone(),
                        );
                        let row = diff_fold_row(
                            card,
                            runtime,
                            model,
                            DiffFold {
                                fold,
                                matches: runtime.matches_in_fold(fold, &hidden),
                                hidden,
                                discussions,
                            },
                            gutter,
                            viewport_width,
                        );
                        children.push((
                            DiffChild::Fold(fold),
                            iced::widget::stack([row, wash]).into(),
                        ));
                        continue;
                    }
                };
                let (old, new) = diff_row_lines(model, mode, row);
                let drawn = DrawnCode {
                    width: code_width,
                    horizontal,
                    wrapped: wrapped.map(|_| rows.lines(index)),
                };
                let code = match mode {
                    DiffMode::Inline => inline_diff_row_with_review(
                        model,
                        &model.inline_rows[row],
                        Some((runtime, row)),
                        &palette,
                        gutter,
                        drawn,
                        context.and_then(|ctx| ctx.line_action(old, new)),
                        typography,
                    ),
                    DiffMode::Split => split_diff_row_with_review(
                        model,
                        &model.split_rows[row],
                        Some((runtime, row)),
                        &palette,
                        gutter,
                        drawn,
                        context.map(|ctx| (ctx.line_action(old, None), ctx.line_action(None, new))),
                        typography,
                    ),
                };
                let hunk = model
                    .change_starts(mode)
                    .binary_search(&row)
                    .ok()
                    .and_then(|hunk| model.hunk_ref(hunk));
                let code = match hunk {
                    Some(hunk) => hunk_controls(card, runtime, hunk, code, typography),
                    None => code,
                };
                let code: Element<'a, RepositoryAction> =
                    if let Some(ctx) = context.filter(|ctx| ctx.has_annotation(old, new)) {
                        slots.push((children.len(), Some((index, rows.code_height(index)))));
                        // A comment being written comes with the line it is about.
                        crate::interaction::focus_group(
                            widget::column::with_children([code, ctx.annotation(old, new, false)])
                                .width(Length::Fill),
                        )
                    } else {
                        code
                    };
                children.push((DiffChild::Code(mode, row), code));
            }
            if visible.bottom_space > 0.0 {
                children.push((
                    DiffChild::Below,
                    iced::widget::Space::new()
                        .height(visible.bottom_space)
                        .into(),
                ));
            }
            // Both thumbs float over this content, so each axis reserves its
            // own rail: the bottom one here, the right one in
            // `DiffScrollGeometry`. The padding helpers in `design` would
            // reserve the same space, but the canvas's own coordinates are
            // derived from `viewport_width`, so the reservation has to be
            // visible to that arithmetic rather than applied above it.
            children.push((
                DiffChild::Rail,
                iced::widget::Space::new()
                    .height(crate::design::SCROLLBAR_GUTTER)
                    .into(),
            ));
            let column = crate::interaction::keyed_column(children, viewport_width);
            let content = if let Some(ctx) = context {
                Element::new(DiffAnnotationMeasure {
                    content: column,
                    identity: runtime.current_identity(card, PathBuf::from(ctx.path)),
                    basis: runtime.diff_basis.clone(),
                    mode,
                    layout_revision: runtime.diff_layout_revision,
                    review_revision: ctx.review.annotation_revision(),
                    expected_leading: rows.leading_height(),
                    expected: rows.annotations().clone(),
                    retained,
                    slots,
                    pending_anchor: runtime.pending_diff_anchor.is_some(),
                })
            } else {
                column
            };
            let canvas = Element::new(DiffHorizontalContent {
                content,
                width: Length::Fixed(size.width + overflow),
                content_width: viewport_width,
                offset: -horizontal,
                accessible_text: None,
                viewport: Some(iced::Size::new(viewport_width, size.height)),
            });
            let scrollable = widget::scrollable(canvas)
                .direction(iced::widget::scrollable::Direction::Both {
                    vertical: crate::design::scrollbar(),
                    horizontal: crate::design::scrollbar(),
                })
                .id(runtime.diff_scroll_id.clone())
                .height(Length::Fill)
                .width(Length::Fill)
                .into();
            let change_offsets: Vec<f32> = model
                .change_starts(mode)
                .iter()
                .map(|row| rows.offset(folded.display(*row)))
                .collect();
            let observed = Element::new(DiffScrollObserver {
                content: scrollable,
                policy: Some(
                    DiffScrollPolicy::new(
                        &runtime.diff_scroll_seen,
                        rows,
                        &visible,
                        viewport_height,
                        typography.line_height,
                        horizontal,
                        overflow,
                        Some(DiffViewportReport {
                            card,
                            pending_anchor: runtime.pending_diff_anchor.is_some()
                                || runtime.pending_diff_source.is_some()
                                || runtime.pending_reviewed_line.is_some(),
                            current_change: runtime.diff_change,
                            change_offsets,
                        }),
                    )
                    .counting(&runtime.diff_scrolls)
                    .measuring_wrap(
                        runtime
                            .needs_diff_wrap(available)
                            .then_some((card, available)),
                    ),
                ),
            });
            let body = crate::text_selection::document::document_with_keys(
                observed,
                std::rc::Rc::new(runtime),
                diff_focus_id(card),
                format!("Changes from {old_label} to {new_label}"),
                diff_selection::columns(mode, viewport_width, gutter, geometry.code_viewport),
                move |key| runtime.diff_text_key(card, key),
            );
            crate::interaction::context_menu_lazy(body, move || {
                runtime.diff_text_menu(card, context)
            })
        })
        .into()
    };
    rows
}

/// How much of a hunk's first row [`hunk_controls`] covers.
pub(super) fn hunk_controls_width(offers: HunkOffers) -> f32 {
    let buttons = usize::from(offers.revert) + usize::from(offers.stage.is_some());
    if buttons == 0 {
        return 0.0;
    }
    buttons as f32 * crate::design::COMPACT_CONTROL_SIZE
        + space::XXS * (buttons + 1) as f32
        + space::S
}

/// The first row of a hunk, with the hunk's own actions at the viewport's
/// trailing edge, where they stay as the code scrolls beneath them.
fn hunk_controls<'a>(
    card: CardId,
    runtime: &RepositoryRuntime,
    hunk: HunkRef,
    code: Element<'a, RepositoryAction>,
    typography: DiffTypography,
) -> Element<'a, RepositoryAction> {
    let offers = runtime.hunk_offers();
    let explained = |button: crate::ui_controls::IconButton<'a, RepositoryAction>,
                     refusal: Option<&'static str>| match refusal {
        Some(reason) => button.disabled_reason(reason),
        None => button,
    };
    let lines = hunk_lines(&hunk.hunk);
    let mut actions: Vec<Element<'a, RepositoryAction>> = Vec::new();
    if offers.revert {
        actions.push(
            explained(
                icon_button(
                    Icon::Undo,
                    format!("Revert this change in the file · {lines} · Undo restores it"),
                ),
                runtime.hunk_revert_refusal(),
            )
            .compact()
            .on_press_maybe(
                runtime
                    .can_revert_hunks()
                    .then(|| RepositoryAction::RevertHunk {
                        card,
                        hunk: hunk.clone(),
                    }),
            )
            .into(),
        );
    }
    if let Some(stage) = offers.stage {
        let (icon, label) = if stage {
            (Icon::Plus, "Stage this change")
        } else {
            (Icon::Minus, "Unstage this change")
        };
        let refusal = runtime.hunk_stage_refusal(stage);
        actions.push(
            explained(icon_button(icon, format!("{label} · {lines}")), refusal)
                .compact()
                .on_press_maybe(
                    runtime
                        .can_stage_hunks()
                        .then(|| RepositoryAction::StageHunk {
                            card,
                            hunk: hunk.clone(),
                            stage,
                        }),
                )
                .into(),
        );
    }
    if actions.is_empty() {
        return code;
    }
    let pill = widget::container(widget::row::with_children(actions).spacing(space::XXS))
        .padding([0.0, space::XXS])
        .class(cosmic::theme::Container::custom(|theme| {
            iced::widget::container::Style {
                background: Some(iced::Background::Color(crate::design::raised(theme))),
                border: iced::Border {
                    radius: theme.cosmic().corner_radii.radius_s.into(),
                    width: 1.0,
                    color: crate::design::hairline(theme),
                },
                ..Default::default()
            }
        }));
    let overlay = widget::container(pill)
        .width(Length::Fill)
        .height(typography.line_height)
        .align_x(Alignment::End)
        .align_y(Alignment::Center)
        .padding([0.0, space::S]);
    iced::widget::Stack::with_children([code, overlay.into()]).into()
}

/// Where a hunk is, to tell its buttons from another hunk's: its new lines, or
/// the ones it removed when it has none.
pub(super) fn hunk_lines(hunk: &crate::diff_view::DiffHunk) -> String {
    let (removed, lines) = if hunk.after.is_empty() {
        ("removed ", &hunk.before)
    } else {
        ("", &hunk.after)
    };
    if lines.len() > 1 {
        format!("{removed}lines {}–{}", lines.start + 1, lines.end)
    } else {
        format!("{removed}line {}", lines.start + 1)
    }
}

#[derive(Clone, Copy)]
pub(super) struct DiffReviewContext<'a> {
    card: CardId,
    runtime: &'a RepositoryRuntime,
    review: &'a crate::pull_request_review::State,
    path: &'a str,
    line_counts: [usize; 2],
    /// Not while a review read offline waits for GitHub to verify it, nor
    /// where the lines are an earlier version's or another comparison's.
    takes_comments: bool,
}

impl<'a> DiffReviewContext<'a> {
    pub(super) fn new(
        card: CardId,
        runtime: &'a RepositoryRuntime,
        review: &'a crate::pull_request_review::State,
        path: &'a str,
        model: &DiffModel,
    ) -> Self {
        Self {
            card,
            runtime,
            review,
            path,
            line_counts: Self::line_counts(runtime, review, model),
            takes_comments: review.has_discussion_authority()
                && review.is_current(&runtime.diff_basis)
                && !runtime.shows_earlier_rows(),
        }
    }

    /// How many lines of each side can hold a comment. GitHub knows a file's
    /// old lines as the base has them, which a comparison with the version
    /// viewed before doesn't show, and an earlier version has other lines
    /// altogether: their discussions go above the diff.
    fn line_counts(
        runtime: &RepositoryRuntime,
        review: &crate::pull_request_review::State,
        model: &DiffModel,
    ) -> [usize; 2] {
        let [old, new] = model.line_counts;
        if !review.is_current(&runtime.diff_basis) {
            return [0, 0];
        }
        match runtime.diff_basis {
            DiffBasis::PullRequestSince { .. } => [0, new],
            _ => [old, new],
        }
    }

    /// The lines of a row, old and new, that can hold a comment.
    fn lines(self, old: Option<u32>, new: Option<u32>) -> [Option<u32>; 2] {
        let [olds, news] = self.line_counts;
        [old.filter(|_| olds > 0), new.filter(|_| news > 0)]
    }

    pub(super) fn has_annotation(self, old: Option<u32>, new: Option<u32>) -> bool {
        let [old, new] = self.lines(old, new);
        self.review.has_annotation(self.path, old, new, false)
    }

    pub(super) fn has_leading_annotation(self) -> bool {
        self.review
            .has_leading_annotation(self.path, self.line_counts)
    }

    pub(super) fn annotation(
        self,
        old: Option<u32>,
        new: Option<u32>,
        leading: bool,
    ) -> Element<'a, RepositoryAction> {
        let annotation = if leading {
            self.review.leading_annotation(self.path, self.line_counts)
        } else {
            let [old, new] = self.lines(old, new);
            self.review.annotation(self.path, old, new, false)
        };
        annotation.map(move |action| RepositoryAction::Review {
            card: self.card,
            action,
        })
    }

    pub(super) fn line_action(
        self,
        old: Option<u32>,
        new: Option<u32>,
    ) -> Option<RepositoryAction> {
        use crate::github::ReviewDiffSide;
        let (side, line) = match self.lines(old, new) {
            [_, Some(line)] => (ReviewDiffSide::Right, line),
            [old, None] => (ReviewDiffSide::Left, old?),
        };
        self.comment_action(side, line, line)
    }

    /// Why the lines of `side` take no comment, if they don't.
    pub(super) fn comment_refusal(
        self,
        side: crate::github::ReviewDiffSide,
    ) -> Option<&'static str> {
        let [olds, _] = self.line_counts;
        if !self.review.has_discussion_authority() {
            Some(crate::pull_request_review::discussion_ui::READ_ONLY_UNTIL_ANSWERED)
        } else if !self.takes_comments {
            Some("These lines are from an earlier version")
        } else if side == crate::github::ReviewDiffSide::Left && olds == 0 {
            Some("Show all changes to comment on a removed line")
        } else {
            None
        }
    }

    /// Begins a comment on the lines of `side` from `first` to `last`.
    pub(super) fn comment_action(
        self,
        side: crate::github::ReviewDiffSide,
        first: u32,
        last: u32,
    ) -> Option<RepositoryAction> {
        if self.comment_refusal(side).is_some() {
            return None;
        }
        let anchor = crate::pull_request_review::discussion::Anchor {
            path: self.path.to_owned(),
            side,
            start_line: u64::from(first),
            line: u64::from(last),
        };
        Some(RepositoryAction::ReviewLine {
            identity: self
                .runtime
                .current_identity(self.card, PathBuf::from(self.path)),
            basis: self.runtime.diff_basis.clone(),
            action: Box::new(self.review.review_action(
                crate::pull_request_review::discussion_ui::Action::Begin(anchor),
            )),
            extend: false,
        })
    }
}

/// The row of `to` showing the line `row` of `from` shows, or the first row
/// after it when that line is gone. Lines, unlike rows, mean the same thing in
/// both layouts and across a rebuild. A linear scan, run once per rebuild or
/// layout switch, never per frame.
pub(super) fn corresponding_row(
    (from, from_mode): (&DiffModel, DiffMode),
    row: usize,
    (to, to_mode): (&DiffModel, DiffMode),
) -> usize {
    let (from_rows, to_rows) = (from.row_count(from_mode), to.row_count(to_mode));
    if row >= from_rows {
        return to_rows + (row - from_rows);
    }
    let (old, new) = diff_row_lines(from, from_mode, row);
    (0..to_rows)
        .position(|candidate| {
            let (candidate_old, candidate_new) = diff_row_lines(to, to_mode, candidate);
            // The old side is the comparison's baseline, which an edit to
            // the working file does not renumber; an added line has only
            // its new number.
            match (old, new) {
                (Some(line), _) => candidate_old.is_some_and(|candidate| candidate >= line),
                (None, Some(line)) => candidate_new.is_some_and(|candidate| candidate >= line),
                (None, None) => false,
            }
        })
        .unwrap_or(to_rows)
}

/// The change of `to` where change `change` of `from` is, when one of them
/// ignores whitespace: that drops changes, and shortens those it leaves.
pub(super) fn corresponding_change(
    from: &DiffModel,
    change: usize,
    to: &DiffModel,
    mode: DiffMode,
) -> usize {
    let Some(&start) = from.change_starts(mode).get(change) else {
        return change;
    };
    let row = corresponding_row((from, mode), start, (to, mode));
    let starts = to.change_starts(mode);
    if to.ignored_whitespace.is_some() {
        starts.partition_point(|start| *start < row)
    } else {
        starts
            .partition_point(|start| *start <= row)
            .saturating_sub(1)
    }
}

pub(super) fn diff_row_lines(
    model: &DiffModel,
    mode: DiffMode,
    index: usize,
) -> (Option<u32>, Option<u32>) {
    match mode {
        DiffMode::Inline => model
            .inline_rows
            .get(index)
            .map(|row| (row.old_line, row.new_line)),
        DiffMode::Split => model
            .split_rows
            .get(index)
            .map(|row| (row.old_line, row.new_line)),
    }
    .unwrap_or_default()
}

/// One folded run of unchanged rows, as drawn.
pub(super) struct DiffFold {
    /// Which unchanged run of the model this fold belongs to.
    pub(super) fold: usize,
    /// The model rows the fold stands in for.
    pub(super) hidden: Range<usize>,
    /// Review discussions anchored to hidden lines.
    pub(super) discussions: usize,
    /// Find's matches in them.
    pub(super) matches: usize,
}

/// What a fold says of the `count` lines it stands in for, `hidden` of which
/// have changes in whitespace that aren't shown.
pub(super) fn folded_lines(count: usize, hidden: usize) -> String {
    match hidden {
        0 => format!("{count} unchanged lines"),
        1 => format!("{count} lines, 1 with a whitespace change hidden"),
        _ => format!("{count} lines, {hidden} with whitespace changes hidden"),
    }
}

/// The row that stands in for folded unchanged lines.
///
/// Its gutter holds the directional reveals, beside the line numbers they
/// continue; the label reveals the whole run. A run that opens the file has
/// nothing above it to continue, and one that ends the file nothing below.
pub(super) fn diff_fold_row<'a>(
    card: CardId,
    runtime: &RepositoryRuntime,
    model: &DiffModel,
    fold: DiffFold,
    gutter: f32,
    width: f32,
) -> Element<'a, RepositoryAction> {
    let mode = runtime.diff_mode;
    let run = &model.unchanged_runs(mode)[fold.fold];
    let count = fold.hidden.len();
    let hidden = model.hidden_whitespace_in(mode, fold.fold, &fold.hidden);
    let lines = folded_lines(count, hidden);
    let identity = runtime
        .selected
        .as_ref()
        .map(|file| runtime.current_identity(card, file.path.clone()));
    let action = |expansion| {
        identity
            .clone()
            .map(|identity| RepositoryAction::ExpandDiffFold {
                identity,
                basis: runtime.diff_basis.clone(),
                mode,
                fold: fold.fold,
                run: run.clone(),
                expansion,
            })
    };
    let step = diff_layout::FOLD_STEP;
    let reveal = |icon: Icon, label: String, expansion| -> Element<'a, RepositoryAction> {
        crate::ui_controls::icon_button(icon, label)
            .compact()
            .on_press_maybe(action(expansion))
            .into()
    };
    let mut controls = Vec::with_capacity(2);
    // A step that would leave too few rows to fold opens the whole run, so
    // offer that honestly instead of a step that reveals more than it says.
    if count >= step + diff_layout::FOLD_MIN_HIDDEN {
        if run.start > 0 {
            controls.push(reveal(
                Icon::ExpandDown,
                format!("Expand down {step} lines"),
                FoldExpansion::Down,
            ));
        }
        if run.end < model.row_count(mode) {
            controls.push(reveal(
                Icon::ExpandUp,
                format!("Expand up {step} lines"),
                FoldExpansion::Up,
            ));
        }
    } else {
        controls.push(reveal(
            Icon::ExpandAll,
            format!("Show {lines}"),
            FoldExpansion::All,
        ));
    }
    // Room for both reveals in either layout; a split half has no marker
    // column, but the fold row spans both halves and needs no alignment.
    let gutter_width = gutter + DIFF_MARKER_WIDTH;
    // The label sits in the row's line box, as the code does, with no padding
    // above or below: a line box and padding that only fit the default row
    // were squeezed in a shorter one and drawn from its top, low and clipped.
    let typography = runtime.diff_typography();
    let line = |text: String| {
        widget::text::body(text)
            .size(crate::design::TEXT_DESCRIPTION)
            .line_height(typography.line_box())
            .wrapping(iced::widget::text::Wrapping::None)
    };
    // A narrow pane cuts the row's end off, which must not be what brings a
    // reader into the fold.
    let split = hidden > 0 && (fold.discussions > 0 || fold.matches > 0);
    let muted = |text| line(text).class(cosmic::theme::Text::Custom(crate::design::muted_text));
    let mut label = vec![
        muted(if split {
            format!("{count} lines")
        } else {
            lines.clone()
        })
        .into(),
    ];
    let accent = |theme: &cosmic::Theme| iced::widget::text::Style {
        color: Some(crate::design::accent_color(theme)),
        ..Default::default()
    };
    if fold.discussions > 0 {
        label.push(
            line(if fold.discussions == 1 {
                "· 1 comment".to_owned()
            } else {
                format!("· {} comments", fold.discussions)
            })
            .class(cosmic::theme::Text::Custom(accent))
            .into(),
        );
    }
    if fold.matches > 0 {
        label.push(
            line(if fold.matches == 1 {
                "· 1 match".to_owned()
            } else {
                format!("· {} matches", fold.matches)
            })
            .class(cosmic::theme::Text::Custom(accent))
            .into(),
        );
    }
    if split {
        label.push(muted(format!("· {hidden} with whitespace changes hidden")).into());
    }
    let expand_all = crate::interaction::tooltip(
        widget::button::custom(
            widget::row::with_children(label)
                .spacing(6)
                .align_y(Alignment::Center),
        )
        .name(format!("Show all {lines}"))
        .class(crate::ui_controls::control_style(false, None))
        .padding([0.0, space::S])
        .on_press_maybe(action(FoldExpansion::All)),
        format!("Show all {count} lines"),
    );
    widget::container(
        widget::row::with_children([
            widget::container(
                widget::row::with_children(controls)
                    .spacing(space::XXS)
                    .align_y(Alignment::Center),
            )
            .align_x(Alignment::End)
            .padding([0.0, space::XS])
            .width(gutter_width)
            .into(),
            expand_all,
        ])
        .spacing(DIFF_ROW_PADDING)
        .align_y(Alignment::Center),
    )
    .class(cosmic::theme::Container::custom(|theme| {
        iced::widget::container::Style {
            background: Some(iced::Background::Color(diff_fold_background(theme))),
            ..Default::default()
        }
    }))
    .padding([0.0, DIFF_ROW_PADDING])
    .height(typography.line_height)
    .width(width)
    .align_y(Alignment::Center)
    .clip(true)
    .into()
}

pub(super) fn review_begin_anchor(
    action: &mut crate::pull_request_review::Action,
) -> Option<&mut crate::pull_request_review::discussion::Anchor> {
    use crate::pull_request_review::{Action, discussion_ui};
    let Action::Discussion(discussion_ui::Action::Fenced { action, .. }) = action else {
        return None;
    };
    if let discussion_ui::Action::Begin(anchor) = action.as_mut() {
        Some(anchor)
    } else {
        None
    }
}

/// The editor's family, size and line height, which every diff row uses.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct DiffTypography {
    pub(super) font: Font,
    pub(super) size: f32,
    pub(super) line_height: f32,
}

impl Default for DiffTypography {
    fn default() -> Self {
        Self {
            font: Font::MONOSPACE,
            size: DIFF_FONT_SIZE,
            line_height: DIFF_LINE_HEIGHT,
        }
    }
}

impl DiffTypography {
    /// The widest line at this size. The model measured its own family at
    /// [`DIFF_FONT_SIZE`], and advances scale linearly with the size.
    pub(super) fn code_width(self, model: &DiffModel) -> f32 {
        (model.max_line_width[usize::from(cosmic::theme::is_dark())] as f32 * self.size
            / DIFF_FONT_SIZE)
            .max(1.0)
    }

    /// The line box every text in a diff row sits in: the row's own height,
    /// so a line number, a marker and the code are centred alike at any
    /// editor size and line height, and none of them is taller than its row.
    pub(super) fn line_box(self) -> iced::widget::text::LineHeight {
        iced::widget::text::LineHeight::Absolute(iced::Pixels(self.line_height))
    }

    /// Line numbers keep their proportion to the code: 12 px beside the
    /// default 14 px editor font.
    pub(super) fn gutter_size(self) -> f32 {
        self.size * 12.0 / DIFF_FONT_SIZE
    }

    /// A line-number column wide enough for `rows`' numbers at
    /// [`Self::gutter_size`], and never fewer than four digits.
    pub(super) fn gutter_width(self, rows: usize) -> f32 {
        let digits = (rows.max(1).ilog10() + 1).max(4) as f32;
        digits * self.gutter_size() * 2.0 / 3.0 + 12.0
    }
}

pub(super) const DIFF_ROW_PADDING: f32 = 4.0;
pub(super) const DIFF_MARKER_WIDTH: f32 = 16.0;
const DIFF_SPLIT_DIVIDER: f32 = 1.0;

#[derive(Debug, Clone, Copy)]
pub(super) struct DiffScrollGeometry {
    pub(super) viewport_width: f32,
    pub(super) code_viewport: f32,
}

impl DiffScrollGeometry {
    pub(super) fn new(width: f32, gutter: f32, mode: DiffMode) -> Self {
        // The vertical thumb's rail, taken off the width every coordinate
        // downstream is measured in, so a code column never ends underneath it.
        let viewport_width = (width - crate::design::SCROLLBAR_GUTTER).max(0.0);
        let code_viewport = match mode {
            DiffMode::Inline => viewport_width - 2.0 * gutter - DIFF_MARKER_WIDTH,
            DiffMode::Split => (viewport_width - DIFF_SPLIT_DIVIDER) / 2.0 - gutter,
        }
        .max(0.0);
        Self {
            viewport_width,
            code_viewport,
        }
    }

    pub(super) fn overflow(self, code_width: f32) -> f32 {
        (code_width + 2.0 * DIFF_ROW_PADDING - self.code_viewport).max(0.0)
    }
}

#[cfg(test)]
pub(super) fn inline_diff_row<'a>(
    model: &'a DiffModel,
    row: &'a InlineDiffRow,
    gutter: f32,
    code_width: f32,
    horizontal: f32,
) -> Element<'a, RepositoryAction> {
    let palette = DiffPalette::new(&cosmic::theme::active());
    inline_diff_row_with_review(
        model,
        row,
        None,
        &palette,
        gutter,
        DrawnCode::one_line(code_width, horizontal),
        None,
        DiffTypography::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn inline_diff_row_with_review<'a>(
    model: &'a DiffModel,
    row: &'a InlineDiffRow,
    document: Option<(&'a RepositoryRuntime, usize)>,
    palette: &DiffPalette,
    gutter: f32,
    drawn: DrawnCode,
    action: Option<RepositoryAction>,
    typography: DiffTypography,
) -> Element<'a, RepositoryAction> {
    let marker = match row.kind {
        DiffRowKind::Addition => "+",
        DiffRowKind::Deletion => "−",
        _ => " ",
    };
    diff_container(
        widget::row::with_children(vec![
            diff_review_gutter(
                row.old_line,
                gutter,
                if row.new_line.is_none() {
                    action.clone()
                } else {
                    None
                },
                typography,
            ),
            diff_review_gutter(
                row.new_line,
                gutter,
                if row.new_line.is_some() { action } else { None },
                typography,
            ),
            widget::text::body(marker)
                .size(typography.size)
                .font(typography.font)
                .line_height(typography.line_box())
                .width(DIFF_MARKER_WIDTH)
                .into(),
            diff_text(
                model.inline_text(row),
                &row.changed,
                model.syntax.line(
                    row.new_line.is_none(),
                    row.new_line.or(row.old_line),
                    palette.dark,
                ),
                row.kind,
                palette,
                drawn,
                (row.old_line, row.new_line),
                document.map(|(document, row)| (document, diff_selection::UNIFIED, row)),
                typography,
            ),
        ])
        // Numbers and markers stay beside a wrapped line's first.
        .align_y(Alignment::Start),
        palette.row_background(row.kind),
        Length::FillPortion(1),
        drawn.height(typography),
    )
}

#[cfg(test)]
pub(super) fn split_diff_row<'a>(
    model: &'a DiffModel,
    row: &'a SplitDiffRow,
    gutter: f32,
    code_width: f32,
    horizontal: f32,
) -> Element<'a, RepositoryAction> {
    let palette = DiffPalette::new(&cosmic::theme::active());
    split_diff_row_with_review(
        model,
        row,
        None,
        &palette,
        gutter,
        DrawnCode::one_line(code_width, horizontal),
        None,
        DiffTypography::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn split_diff_row_with_review<'a>(
    model: &'a DiffModel,
    row: &'a SplitDiffRow,
    document: Option<(&'a RepositoryRuntime, usize)>,
    palette: &DiffPalette,
    gutter: f32,
    drawn: DrawnCode,
    actions: Option<(Option<RepositoryAction>, Option<RepositoryAction>)>,
    typography: DiffTypography,
) -> Element<'a, RepositoryAction> {
    let (old_action, new_action) = actions.unwrap_or_default();
    let old_kind = if row.kind != DiffRowKind::Context && row.old_text.is_some() {
        DiffRowKind::Deletion
    } else {
        DiffRowKind::Context
    };
    let new_kind = if row.kind != DiffRowKind::Context && row.new_text.is_some() {
        DiffRowKind::Addition
    } else {
        DiffRowKind::Context
    };
    widget::row::with_children(vec![
        diff_half(
            (row.old_line, None),
            model.split_old_text(row).unwrap_or(""),
            &row.old_changed,
            model.syntax.line(true, row.old_line, palette.dark),
            old_kind,
            palette,
            gutter,
            drawn,
            old_action,
            document
                .filter(|_| row.old_text.is_some())
                .map(|(document, row)| (document, diff_selection::OLD, row)),
            typography,
        ),
        widget::container(iced::widget::Space::new())
            .width(DIFF_SPLIT_DIVIDER)
            .height(drawn.height(typography))
            .class(cosmic::theme::Container::custom(|theme| {
                let mut color: iced::Color = theme.current_container().on.into();
                color.a = crate::design::DIFF_DIVIDER_ALPHA;
                iced::widget::container::Style {
                    background: Some(iced::Background::Color(color)),
                    ..Default::default()
                }
            }))
            .into(),
        diff_half(
            (None, row.new_line),
            model.split_new_text(row).unwrap_or(""),
            &row.new_changed,
            model.syntax.line(false, row.new_line, palette.dark),
            new_kind,
            palette,
            gutter,
            drawn,
            new_action,
            document
                .filter(|_| row.new_text.is_some())
                .map(|(document, row)| (document, diff_selection::NEW, row)),
            typography,
        ),
    ])
    .height(drawn.height(typography))
    .into()
}

#[allow(clippy::too_many_arguments)]
fn diff_half<'a>(
    lines: (Option<u32>, Option<u32>),
    text: &'a str,
    changed: &'a [Range<usize>],
    syntax: &[SyntaxSpan],
    kind: DiffRowKind,
    palette: &DiffPalette,
    gutter: f32,
    drawn: DrawnCode,
    action: Option<RepositoryAction>,
    document: DiffRowPlace<'a>,
    typography: DiffTypography,
) -> Element<'a, RepositoryAction> {
    diff_container(
        widget::row::with_children(vec![
            diff_review_gutter(lines.0.or(lines.1), gutter, action, typography),
            diff_text(
                text, changed, syntax, kind, palette, drawn, lines, document, typography,
            ),
        ])
        .align_y(Alignment::Start),
        palette.row_background(kind),
        Length::FillPortion(1),
        drawn.height(typography),
    )
}

fn diff_review_gutter(
    line: Option<u32>,
    width: f32,
    action: Option<RepositoryAction>,
    typography: DiffTypography,
) -> Element<'static, RepositoryAction> {
    let label = diff_gutter(line, width, typography);
    match action.zip(line) {
        // One for every line, so the keyboard takes the menu of the lines
        // instead.
        Some((action, line)) => {
            crate::ui_controls::listbox::passed_by_tab(crate::interaction::tooltip(
                widget::button::custom(label)
                    .name(format!("Comment on line {line}"))
                    .on_press(action)
                    .padding(0)
                    .width(width)
                    .height(typography.line_height)
                    .class(cosmic::theme::Button::Text),
                "Comment on this line · Shift-click to select a range",
            ))
        }
        None => label,
    }
}

fn diff_gutter(
    line: Option<u32>,
    width: f32,
    typography: DiffTypography,
) -> Element<'static, RepositoryAction> {
    widget::container(
        crate::design::caption(line.map_or_else(String::new, |line| line.to_string()))
            .font(typography.font)
            .size(typography.gutter_size())
            .line_height(typography.line_box())
            .align_x(Alignment::End)
            .width(Length::Fill)
            .class(cosmic::theme::Text::Custom(diff_gutter_text)),
    )
    .padding([0.0, space::S])
    .width(width)
    .into()
}

/// How a row's code is drawn: `width` of it, shifted by `horizontal`.
#[derive(Debug, Clone, Copy)]
pub(super) struct DrawnCode {
    width: f32,
    horizontal: f32,
    /// The lines it takes, where long lines wrap at `width`.
    wrapped: Option<u16>,
}

impl DrawnCode {
    pub(super) fn one_line(width: f32, horizontal: f32) -> Self {
        Self {
            width,
            horizontal,
            wrapped: None,
        }
    }

    fn height(self, typography: DiffTypography) -> f32 {
        typography.line_height * f32::from(self.wrapped.unwrap_or(1))
    }
}

/// The comparison a drawn text belongs to, with its side and row there.
type DiffRowPlace<'a> = Option<(
    &'a RepositoryRuntime,
    crate::text_selection::document::Side,
    usize,
)>;

#[allow(clippy::too_many_arguments)]
fn diff_text<'a>(
    text: &'a str,
    changed: &[Range<usize>],
    syntax: &[SyntaxSpan],
    kind: DiffRowKind,
    palette: &DiffPalette,
    drawn: DrawnCode,
    lines: (Option<u32>, Option<u32>),
    document: DiffRowPlace<'a>,
    typography: DiffTypography,
) -> Element<'a, RepositoryAction> {
    let spans = styled_line_spans::<()>(
        text,
        changed,
        syntax,
        kind,
        palette,
        Some(typography.font.family),
    );
    let mut code = crate::text_selection::rich(spans)
        .size(typography.size)
        .font(typography.font)
        .line_height(typography.line_box())
        .wrapping(if drawn.wrapped.is_some() {
            iced::widget::text::Wrapping::WordOrGlyph
        } else {
            iced::widget::text::Wrapping::None
        });
    if let Some((document, side, row)) = document {
        code = code
            .row(std::rc::Rc::new(document), side, row)
            .marks(document.diff_marks(side, row));
    }
    Element::new(DiffHorizontalContent {
        content: widget::container(code)
            .width(drawn.width + 2.0 * DIFF_ROW_PADDING)
            .padding([0.0, DIFF_ROW_PADDING])
            .into(),
        width: Length::Fill,
        content_width: drawn.width + 2.0 * DIFF_ROW_PADDING,
        offset: drawn.horizontal,
        accessible_text: Some(DiffAccessibleText {
            text,
            lines,
            place: document,
        }),
        viewport: None,
    })
}

/// `width` is the row's cross-axis extent, which the caller must state because
/// a `Direction::Both` scrollable compresses its content's cross axis: a column
/// of width-fluid rows there takes its width from nothing and collapses.
fn diff_container<'a>(
    content: impl Into<Element<'a, RepositoryAction>>,
    background: iced::Color,
    width: Length,
    height: f32,
) -> Element<'a, RepositoryAction> {
    widget::container(content)
        .class(cosmic::theme::Container::custom(move |_| {
            iced::widget::container::Style {
                background: Some(iced::Background::Color(background)),
                ..Default::default()
            }
        }))
        .height(height)
        .width(width)
        .clip(true)
        .into()
}

/// Borrow the model's exact text; only AccessKit's owned node copies it, when
/// accessibility is queried, not when the view or rich-text spans are rebuilt.
pub(super) struct DiffAccessibleText<'a> {
    text: &'a str,
    lines: (Option<u32>, Option<u32>),
    place: DiffRowPlace<'a>,
}

/// Controls when [`DiffScrollObserver`] triggers a local relayout or emits a
/// viewport message instead of rebuilding the whole window on every scroll step.
pub(super) struct DiffScrollPolicy<'a> {
    pub(super) seen: &'a Cell<Option<DiffScrollSeen>>,
    pub(super) mounted_height: f32,
    pub(super) safe_min_y: f32,
    pub(super) safe_max_y: f32,
    pub(super) all_mounted: bool,
    pub(super) mounted_horizontal: f32,
    pub(super) max_horizontal: f32,
    pub(super) diff_report: Option<DiffViewportReport>,
    /// Counts how often the person scrolls up or down.
    by_hand: Option<&'a Cell<u64>>,
    /// The width the comparison's lines have yet to be wrapped for.
    measure_wrap: Option<(CardId, f32)>,
}

pub(super) struct DiffViewportReport {
    pub(super) card: CardId,
    pub(super) pending_anchor: bool,
    pub(super) current_change: usize,
    pub(super) change_offsets: Vec<f32>,
}

impl<'a> DiffScrollPolicy<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        seen: &'a Cell<Option<DiffScrollSeen>>,
        rows: &RowOffsets,
        visible: &VisibleRows,
        viewport_height: f32,
        line_height: f32,
        mounted_horizontal: f32,
        max_horizontal: f32,
        diff_report: Option<DiffViewportReport>,
    ) -> Self {
        let total_rows = rows.len();
        let all_mounted = visible.start == 0 && visible.end >= total_rows;
        let mounted_height = if viewport_height.is_finite() && viewport_height > 0.0 {
            viewport_height
        } else {
            INITIAL_VIEWPORT_HEIGHT
        };
        let margin = DIFF_SCROLL_REMOUNT_MARGIN_ROWS as f32 * line_height.max(1.0);
        let safe_min_y = if visible.start == 0 {
            0.0
        } else {
            rows.offset(visible.start) + margin
        };
        let safe_max_y = if visible.end >= total_rows {
            f32::INFINITY
        } else {
            (rows.offset(visible.end) - margin - mounted_height).max(0.0)
        };
        Self {
            seen,
            mounted_height,
            safe_min_y,
            safe_max_y,
            all_mounted,
            mounted_horizontal,
            max_horizontal,
            diff_report,
            by_hand: None,
            measure_wrap: None,
        }
    }

    /// Counts in `scrolls` how often the person scrolls up or down.
    pub(super) fn counting(mut self, scrolls: &'a Cell<u64>) -> Self {
        self.by_hand = Some(scrolls);
        self
    }

    /// Asks for the lines to be broken at a width once it has been drawn.
    fn measuring_wrap(mut self, request: Option<(CardId, f32)>) -> Self {
        self.measure_wrap = request;
        self
    }
}

#[derive(Default)]
struct DiffScrollState {
    modifiers: iced::keyboard::Modifiers,
    last_seen: Option<DiffScrollSeen>,
    last_policy_window: Option<(f32, f32, f32, f32)>,
    last_relayout_for: Option<DiffScrollSeen>,
    last_report_key: Option<(CardId, bool, usize)>,
    last_reported_change: Option<usize>,
    reported_pending_clear: bool,
}

struct OuterScrollableProbe {
    seen: bool,
    offset: iced::Vector,
    height: f32,
    wheel_animating: bool,
}

impl OuterScrollableProbe {
    fn new() -> Self {
        Self {
            seen: false,
            offset: iced::Vector::ZERO,
            height: 0.0,
            wheel_animating: false,
        }
    }
}

impl Operation for OuterScrollableProbe {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        if !self.seen {
            visit(self);
        }
    }
    fn scrollable(
        &mut self,
        _: Option<&iced::widget::Id>,
        bounds: iced::Rectangle,
        _: iced::Rectangle,
        translation: iced::Vector,
        state: &mut dyn iced::advanced::widget::operation::Scrollable,
    ) {
        if !self.seen {
            self.seen = true;
            self.offset = translation;
            self.height = bounds.height;
            self.wheel_animating = state.is_wheel_animating();
        }
    }
}

/// Observes the diff scrollable locally without per-frame `on_scroll` messages:
/// updates the live scroll cell, triggers a local `shell.invalidate_layout()`
/// only when scrolling crosses the mounted overscan band or shifts horizontally,
/// and publishes `DiffViewport` only when user input clears a pending anchor or
/// crosses a hunk boundary (and still tags Shift-clicks on `ReviewLine`).
pub(super) struct DiffScrollObserver<'a> {
    pub(super) content: Element<'a, RepositoryAction>,
    pub(super) policy: Option<DiffScrollPolicy<'a>>,
}

impl Widget<RepositoryAction, cosmic::Theme, cosmic::Renderer> for DiffScrollObserver<'_> {
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<DiffScrollState>()
    }
    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::new(DiffScrollState::default())
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<DiffScrollState>();
        if let Some(policy) = &self.policy {
            let window = (
                policy.mounted_height,
                policy.safe_min_y,
                policy.safe_max_y,
                policy.mounted_horizontal,
            );
            if state.last_policy_window != Some(window) {
                state.last_policy_window = Some(window);
                state.last_relayout_for = None;
            }
            let report_key = policy
                .diff_report
                .as_ref()
                .map(|r| (r.card, r.pending_anchor, r.current_change));
            if state.last_report_key != report_key {
                state.last_report_key = report_key;
                state.reported_pending_clear = false;
                state.last_reported_change = None;
            }
        }
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn size(&self) -> iced::Size<Length> {
        self.content.as_widget().size()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &iced::Event,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, RepositoryAction>,
        viewport: &iced::Rectangle,
    ) {
        let state = tree.state.downcast_mut::<DiffScrollState>();
        match event {
            iced::Event::Keyboard(iced::keyboard::Event::ModifiersChanged(value)) => {
                state.modifiers = *value
            }
            iced::Event::Window(iced::window::Event::Unfocused) => {
                state.modifiers = iced::keyboard::Modifiers::default()
            }
            _ => {}
        }
        let extend = state.modifiers.shift();
        let before = {
            let mut probe = OuterScrollableProbe::new();
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut probe,
            );
            probe
        };
        let wheel_animating = matches!(
            event,
            iced::Event::Window(iced::window::Event::RedrawRequested(_))
        ) && before.wheel_animating;
        let user_initiated = wheel_animating
            || matches!(
                event,
                iced::Event::Mouse(_) | iced::Event::Touch(_) | iced::Event::Keyboard(_)
            );
        if let Some(policy) = &self.policy
            && state.last_seen.is_none()
            && before.seen
        {
            // Seed `last_seen` from the mounted scrollable's initial state
            // without overwriting `policy.seen` or triggering a relayout, so
            // an async `scroll_to` restore or kept undrawn copy cannot be
            // clobbered by an initial 0.0 offset.
            state.last_seen = Some(DiffScrollSeen {
                offset: before.offset.y.max(0.0),
                height: before.height,
                horizontal: before.offset.x.clamp(0.0, policy.max_horizontal),
            });
        }
        let mut messages = Vec::new();
        let mut local = Shell::new(&mut messages);
        if shell.is_event_captured() {
            local.capture_event();
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            &mut local,
            viewport,
        );
        shell.merge(local, |mut message| {
            if let RepositoryAction::DiffViewport {
                user_initiated: tagged,
                ..
            } = &mut message
            {
                *tagged = user_initiated;
            }
            if let RepositoryAction::ReviewLine { extend: tagged, .. } = &mut message {
                *tagged = extend;
            }
            message
        });

        let Some(policy) = &self.policy else {
            return;
        };
        if let Some((card, available)) = policy.measure_wrap
            && matches!(
                event,
                iced::Event::Window(iced::window::Event::RedrawRequested(_))
            )
        {
            shell.publish(RepositoryAction::MeasureDiffWrap { card, available });
        }
        let mut after = OuterScrollableProbe::new();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut after);
        if !after.seen {
            return;
        }
        let horizontal = after.offset.x.clamp(0.0, policy.max_horizontal);
        let now = DiffScrollSeen {
            offset: after.offset.y.max(0.0),
            height: after.height,
            horizontal,
        };
        let previous = state.last_seen.replace(now);
        let changed_since_last = previous.is_some_and(|prev| prev != now);
        let before_y = before.offset.y.max(0.0);
        let before_x = before.offset.x.clamp(0.0, policy.max_horizontal);
        let moved_y_by_event = before.seen && (now.offset - before_y).abs() > 0.01;
        let moved_x_by_event = before.seen && (now.horizontal - before_x).abs() > 0.01;
        let moved_by_event = moved_y_by_event || moved_x_by_event;

        if !changed_since_last && !moved_by_event {
            return;
        }
        policy.seen.set(Some(now));
        if user_initiated
            && moved_y_by_event
            && let Some(scrolls) = policy.by_hand
        {
            scrolls.set(scrolls.get() + 1);
        }

        let horizontal_moved = (now.horizontal - policy.mounted_horizontal).abs() > 0.05;
        let left_overscan = now.offset < policy.safe_min_y || now.offset > policy.safe_max_y;
        let height_changed = !policy.all_mounted
            && now.height > 0.0
            && (now.height - policy.mounted_height).abs() > 1.0;

        if (horizontal_moved || left_overscan || height_changed)
            && state.last_relayout_for != Some(now)
        {
            state.last_relayout_for = Some(now);
            shell.invalidate_layout();
        }

        if let Some(report) = &policy.diff_report {
            if !report.pending_anchor {
                state.reported_pending_clear = false;
            }
            let clears_pending = user_initiated
                && moved_by_event
                && report.pending_anchor
                && !state.reported_pending_clear;
            let new_change = if report.change_offsets.is_empty() {
                report.current_change
            } else {
                report
                    .change_offsets
                    .partition_point(|&offset| offset <= now.offset + 0.5)
                    .saturating_sub(1)
            };
            if new_change == report.current_change {
                state.last_reported_change = None;
            }
            let crossed_change = user_initiated
                && moved_y_by_event
                && new_change != report.current_change
                && state.last_reported_change != Some(new_change);
            if clears_pending || crossed_change {
                if clears_pending {
                    state.reported_pending_clear = true;
                }
                if crossed_change {
                    state.last_reported_change = Some(new_change);
                }
                shell.publish(RepositoryAction::DiffViewport {
                    card: report.card,
                    offset: now.offset,
                    height: now.height,
                    horizontal: now.horizontal,
                    user_initiated: true,
                });
            }
        }
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<
        iced::advanced::overlay::Element<'b, RepositoryAction, cosmic::Theme, cosmic::Renderer>,
    > {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }
}

/// Measures the actual natural-height column after layout. Every child remains
/// part of the ordinary widget tree, including focus, overlays and accessibility.
pub(super) struct DiffAnnotationMeasure<'a> {
    pub(super) content: Element<'a, RepositoryAction>,
    pub(super) identity: AsyncIdentity,
    pub(super) basis: DiffBasis,
    pub(super) mode: DiffMode,
    pub(super) layout_revision: u64,
    pub(super) review_revision: (u64, u64),
    pub(super) expected_leading: f32,
    pub(super) expected: BTreeMap<usize, f32>,
    pub(super) retained: BTreeMap<usize, f32>,
    /// The children that hold annotations: the leading one, or a row's, with
    /// the height of the row's own code.
    pub(super) slots: Vec<(usize, Option<(usize, f32)>)>,
    pub(super) pending_anchor: bool,
}

impl Widget<RepositoryAction, cosmic::Theme, cosmic::Renderer> for DiffAnnotationMeasure<'_> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn size(&self) -> iced::Size<Length> {
        self.content.as_widget().size()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &iced::Event,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, RepositoryAction>,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        if matches!(
            event,
            iced::Event::Window(iced::window::Event::RedrawRequested(_))
        ) {
            let mut rows = self.retained.clone();
            let mut leading = 0.0;
            for (child, (_, row)) in layout.children().enumerate().filter_map(|(index, child)| {
                self.slots
                    .iter()
                    .find(|(slot, _)| *slot == index)
                    .map(|slot| (child, slot))
            }) {
                let height = child.bounds().height;
                match row {
                    Some((row, code)) => {
                        rows.insert(*row, (height - code).max(0.0));
                    }
                    None => leading = height,
                }
            }
            rows.retain(|_, height| height.is_finite() && *height > 0.0);
            if leading != self.expected_leading || rows != self.expected || self.pending_anchor {
                shell.publish(RepositoryAction::DiffAnnotations {
                    identity: self.identity.clone(),
                    basis: self.basis.clone(),
                    mode: self.mode,
                    layout_revision: self.layout_revision,
                    review_revision: self.review_revision,
                    leading,
                    rows: rows.into_iter().collect(),
                });
            }
        }
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<
        iced::advanced::overlay::Element<'b, RepositoryAction, cosmic::Theme, cosmic::Renderer>,
    > {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }
}

/// A clipped native-text viewport, also used in reverse to keep the split
/// canvas fixed inside its single native horizontal scrollable. No text is
/// truncated or reshaped as the shared coordinate changes.
pub(super) struct DiffHorizontalContent<'a> {
    pub(super) content: Element<'a, RepositoryAction>,
    pub(super) width: Length,
    pub(super) content_width: f32,
    pub(super) offset: f32,
    pub(super) accessible_text: Option<DiffAccessibleText<'a>>,
    pub(super) viewport: Option<iced::Size>,
}

impl DiffHorizontalContent<'_> {
    /// The translated content, still in the enclosing scrollable's
    /// coordinates. The real X translation is part of the child's layout, so
    /// it must not consume the virtual offset descendants use for screen
    /// positions, popup anchors and operation bounds.
    pub(super) fn content_layout(layout: Layout<'_>) -> Layout<'_> {
        layout
            .children()
            .next()
            .expect("diff content")
            .with_virtual_offset(layout.virtual_offset())
    }
}

struct DiffHorizontalState {
    a11y_id: iced::advanced::widget::Id,
}

impl Widget<RepositoryAction, cosmic::Theme, cosmic::Renderer> for DiffHorizontalContent<'_> {
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<DiffHorizontalState>()
    }
    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::new(DiffHorizontalState {
            a11y_id: iced::advanced::widget::Id::unique(),
        })
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn size(&self) -> iced::Size<Length> {
        iced::Size::new(self.width, Length::Shrink)
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let child = self.content.as_widget_mut().layout(
            &mut tree.children[0],
            renderer,
            &layout::Limits::new(
                iced::Size::ZERO,
                iced::Size::new(self.content_width, limits.max().height),
            ),
        );
        let size = limits.resolve(self.width, Length::Shrink, child.size());
        layout::Node::with_children(
            size,
            vec![child.move_to(iced::Point::new(-self.offset, 0.0))],
        )
    }
    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        let Some(child) = layout.children().next() else {
            return;
        };
        let mut inner = cosmic::iced::advanced::clipboard::DndDestinationRectangles::new();
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            child.with_virtual_offset(layout.virtual_offset()),
            renderer,
            &mut inner,
        );
        let mut rectangles = inner.into_rectangles();
        crate::workspace_widget::clip_drag_destinations(&mut rectangles, layout.bounds());
        destinations.append(&mut rectangles);
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            Self::content_layout(layout),
            renderer,
            operation,
        );
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &iced::Event,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, RepositoryAction>,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            Self::content_layout(layout),
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        use iced::advanced::Renderer as _;
        if let Some(clip) = layout.bounds().intersection(viewport) {
            renderer.with_layer(clip, |renderer| {
                self.content.as_widget().draw(
                    &tree.children[0],
                    renderer,
                    theme,
                    style,
                    Self::content_layout(layout),
                    cursor,
                    &clip,
                );
            });
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> iced::mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            Self::content_layout(layout),
            cursor,
            viewport,
            renderer,
        )
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<
        iced::advanced::overlay::Element<'b, RepositoryAction, cosmic::Theme, cosmic::Renderer>,
    > {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            Self::content_layout(layout),
            renderer,
            viewport,
            translation,
        )
    }
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: iced::mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        use iced_accessibility::{
            A11yTree,
            accesskit::{Node, Rect, Role},
        };

        let child_layout = layout.children().next().expect("diff content");
        let mut accessible = if let Some(text) = &self.accessible_text {
            // The text's own node knows nothing of its place in the diff. This
            // one stands for it, with the line numbers apart from the source.
            let mut node = Node::new(Role::Paragraph);
            node.set_label(text.text);
            match text.lines {
                (Some(old), Some(new)) => {
                    node.set_description(format!("Old line {old}, new line {new}"));
                }
                (Some(old), None) => node.set_description(format!("Old line {old}")),
                (None, Some(new)) => node.set_description(format!("New line {new}")),
                (None, None) => return A11yTree::default(),
            }
            let bounds = child_layout.bounds();
            node.set_bounds(Rect::new(
                f64::from(bounds.x),
                f64::from(bounds.y),
                f64::from(bounds.x + bounds.width),
                f64::from(bounds.y + bounds.height),
            ));
            let id = text.place.map_or_else(
                || {
                    tree.state
                        .downcast_ref::<DiffHorizontalState>()
                        .a11y_id
                        .clone()
                },
                |(document, side, row)| document.row_id(side, row),
            );
            A11yTree::leaf(node, id)
        } else {
            self.content
                .as_widget()
                .a11y_nodes(child_layout, &tree.children[0], cursor)
        };

        // Child layout already includes this wrapper's real X translation.
        // It carries no virtual offset, so apply the scrollable's once, after
        // traversal, for gutters and nested code nodes alike.
        let offset = layout.virtual_offset();
        let clip = self.viewport.map_or_else(
            || layout.bounds(),
            |size| iced::Rectangle::new(layout.position() + offset, size),
        );
        crate::ui_controls::accessible_bounds::place(&mut accessible, offset, Some(clip));
        accessible
    }
}

/// The sentence under the read-only title, about the file that was classified.
pub(super) fn read_only_detail(path: &Path, reason: &ReadOnlyReason) -> String {
    match reason {
        // A link is followed when it can be, so the sentence has to say why
        // this one was not: the reader's next move differs for each.
        ReadOnlyReason::Symlink { target, refusal } => format!(
            "{} is a symbolic link to {}, {}",
            path.display(),
            target.display(),
            match refusal {
                LinkRefusal::LeavesWorktree =>
                    "which is outside the worktree or reached through another link.",
                LinkRefusal::Dangling => "which does not exist.",
                LinkRefusal::TooManyLinks => "which leads through too many links to follow.",
            }
        ),
        ReadOnlyReason::Binary => format!("{} contains binary data.", path.display()),
        ReadOnlyReason::InvalidUtf8 => format!("{} is not valid UTF-8.", path.display()),
        ReadOnlyReason::Image(message) | ReadOnlyReason::Document(message) => {
            format!("{}: {message}", path.display())
        }
        // The limit that refused the file is not the same limit for a
        // document as for a text buffer, so the sentence names what was
        // actually applied rather than claiming the editable one for both.
        ReadOnlyReason::Oversize { bytes, limit, kind } => format!(
            "{} is {bytes} bytes; {} are limited to {limit} bytes.",
            path.display(),
            match kind {
                OversizeKind::Editable => "editable files",
                OversizeKind::Image => "images",
                OversizeKind::Document => "documents",
            }
        ),
        ReadOnlyReason::NotRegularFile => format!("{} is not a regular file.", path.display()),
    }
}

fn read_only_state(path: &Path, reason: &ReadOnlyReason) -> Element<'static, RepositoryAction> {
    let detail = read_only_detail(path, reason);
    information_state(
        match reason {
            ReadOnlyReason::Image(_)
            | ReadOnlyReason::Oversize {
                kind: OversizeKind::Image,
                ..
            } => "Image preview unavailable",
            ReadOnlyReason::Document(_)
            | ReadOnlyReason::Oversize {
                kind: OversizeKind::Document,
                ..
            } => "Document preview unavailable",
            _ => "Read-only file",
        },
        &detail,
    )
}

/// The card while its file list is still on its way: one spinner, and no
/// caption. The wait is usually a fraction of a second, and a sentence that
/// flashes up and is replaced before it can be read is a flicker rather than
/// a state; the spinner alone says the card is alive and about to fill.
pub(super) fn loading() -> Element<'static, RepositoryAction> {
    widget::container(crate::ui_controls::activity_spinner(
        24.0,
        crate::design::accent_color,
    ))
    .center(Length::Fill)
    .into()
}

fn information_state<'a>(
    title: impl Into<String>,
    detail: impl Into<String>,
) -> Element<'a, RepositoryAction> {
    information_state_height(title, detail, Length::Fill)
}

/// Why there is no comparison to show. Offers an inline Try again action when
/// the comparison can be retried so readers don't have to hunt for a header icon.
fn comparison_failed<'a>(
    retry: Option<RepositoryAction>,
    title: &'static str,
    error: &'a str,
) -> Element<'a, RepositoryAction> {
    let mut state = crate::ui_controls::placeholder(title)
        .icon(Icon::Info)
        .detail(error)
        .announced();
    if let Some(action) = retry {
        state = state.action(crate::ui_controls::button::secondary("Try again").on_press(action));
    }
    state.into()
}

fn information_state_height<'a>(
    title: impl Into<String>,
    detail: impl Into<String>,
    height: Length,
) -> Element<'a, RepositoryAction> {
    crate::ui_controls::placeholder(title.into())
        .icon(Icon::Info)
        .detail(detail.into())
        .height(height)
        .into()
}

/// Where a pane with no file sends the reader for one: the pane's inspector
/// in the application, the sidebar in a standalone editor window.
pub(super) fn empty_file_hint(runtime: &RepositoryRuntime) -> &'static str {
    if runtime.standalone {
        "Choose a file from the sidebar."
    } else {
        "Choose a file in the inspector."
    }
}

fn quick_fix_chord(press: &text_editor::KeyPress) -> bool {
    quick_fix_chord_for(
        &press.key,
        press.physical_key,
        press.modifiers,
        cfg!(target_os = "macos"),
    )
}

fn quick_fix_chord_for(
    key: &iced::keyboard::Key,
    physical_key: iced::keyboard::key::Physical,
    modifiers: iced::keyboard::Modifiers,
    macos: bool,
) -> bool {
    let primary = if macos {
        modifiers.logo() && !modifiers.control()
    } else {
        modifiers.control() && !modifiers.logo()
    };
    primary
        && !modifiers.alt()
        && !modifiers.shift()
        && crate::interaction::latin_key(key, physical_key) == Some('.')
}

#[cfg(test)]
mod key_binding_tests {
    use super::*;
    use cosmic::iced::keyboard::{
        Key, Modifiers,
        key::{Code, Physical},
    };

    #[test]
    fn quick_fix_chord_uses_cmd_period_on_macos_and_ctrl_period_elsewhere() {
        let dot = Key::Character(".".into());
        let period = Physical::Code(Code::Period);
        let comma = Key::Character(",".into());
        let comma_code = Physical::Code(Code::Comma);

        // macOS: Cmd+. (with or without Caps Lock) matches; Ctrl+. and extra
        // modifiers do not.
        assert!(quick_fix_chord_for(&dot, period, Modifiers::LOGO, true));
        assert!(quick_fix_chord_for(
            &dot,
            period,
            Modifiers::LOGO | Modifiers::CAPS_LOCK,
            true,
        ));
        assert!(!quick_fix_chord_for(&dot, period, Modifiers::CTRL, true));
        assert!(!quick_fix_chord_for(
            &dot,
            period,
            Modifiers::LOGO | Modifiers::SHIFT,
            true,
        ));
        assert!(!quick_fix_chord_for(
            &dot,
            period,
            Modifiers::LOGO | Modifiers::ALT,
            true,
        ));
        assert!(!quick_fix_chord_for(
            &dot,
            period,
            Modifiers::LOGO | Modifiers::CTRL,
            true,
        ));
        assert!(!quick_fix_chord_for(
            &comma,
            comma_code,
            Modifiers::LOGO,
            true
        ));

        // Non-macOS: Ctrl+. (with or without Caps Lock) matches; Super+. and
        // extra modifiers do not.
        assert!(quick_fix_chord_for(&dot, period, Modifiers::CTRL, false));
        assert!(quick_fix_chord_for(
            &dot,
            period,
            Modifiers::CTRL | Modifiers::CAPS_LOCK,
            false,
        ));
        assert!(!quick_fix_chord_for(&dot, period, Modifiers::LOGO, false));
        assert!(!quick_fix_chord_for(
            &dot,
            period,
            Modifiers::CTRL | Modifiers::SHIFT,
            false,
        ));
        assert!(!quick_fix_chord_for(
            &dot,
            period,
            Modifiers::CTRL | Modifiers::ALT,
            false,
        ));
        assert!(!quick_fix_chord_for(
            &dot,
            period,
            Modifiers::CTRL | Modifiers::LOGO,
            false,
        ));
    }
}
