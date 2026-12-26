//! Inbound LSP response, diagnostic, completion, and snippet conversion.

use super::*;

pub(super) fn convert_result(
    snapshots: &SnapshotStore,
    request: &PendingRequest,
    raw: RawResult,
) -> LspEvent {
    let Some(current) = snapshots
        .latest(&request.uri)
        .map(|snapshot| snapshot.version)
    else {
        return LspEvent::RequestFailed {
            request: request.id,
            doc: request.doc,
            error: LspError::UnknownDocument(request.doc.0),
        };
    };
    let stale = LspEvent::RequestFailed {
        request: request.id,
        doc: request.doc,
        error: LspError::StaleVersion {
            result: request.version,
            current,
        },
    };
    // A result computed for text the user has already changed must not be
    // projected onto the current buffer.
    if current != request.version {
        return stale;
    }
    let Some(snapshot) = snapshots.snapshot_at(&request.uri, request.version) else {
        return stale;
    };

    let edited = |edit: Option<lsp_types::WorkspaceEdit>| match edit
        .ok_or(LspError::NothingToChange)
        .and_then(|edit| convert_workspace_edit(&snapshot, request, edit))
    {
        Ok(edit) => LspEvent::WorkspaceEdit {
            request: request.id,
            doc: request.doc,
            edit,
        },
        Err(error) => LspEvent::RequestFailed {
            request: request.id,
            doc: request.doc,
            error,
        },
    };
    match raw {
        RawResult::Rename(edit) => edited(edit),
        RawResult::ResolvedCodeAction(action) => edited(action.edit),
        RawResult::CodeActions(offers) => LspEvent::CodeActions {
            request: request.id,
            doc: request.doc,
            items: convert_code_actions(offers.unwrap_or_default()),
        },
        RawResult::Completion(response) => {
            let raw_items = match response {
                None => Vec::new(),
                Some(lsp_types::CompletionResponse::Array(items)) => items,
                Some(lsp_types::CompletionResponse::List(list)) => list.items,
            };
            let mut items = Vec::with_capacity(raw_items.len());
            for item in &raw_items {
                match convert_completion(&snapshot, request.position, item) {
                    Ok(converted) => items.push(converted),
                    // Refused, not silently truncated: the item is omitted and
                    // the reason is logged, because a half-applied completion
                    // corrupts the buffer.
                    Err(error) => tracing::warn!(
                        label = %item.label,
                        %error,
                        "refused a completion item whose edits could not be converted"
                    ),
                }
            }
            LspEvent::Completion {
                request: request.id,
                doc: request.doc,
                items,
            }
        }
        RawResult::Hover(None) => LspEvent::Hover {
            request: request.id,
            doc: request.doc,
            markdown: None,
            range: None,
        },
        RawResult::Hover(Some(hover)) => {
            let range = match hover.range.map(|range| snapshot.native_range(range)) {
                None => None,
                Some(Ok(range)) => Some(range),
                Some(Err(error)) => {
                    return LspEvent::RequestFailed {
                        request: request.id,
                        doc: request.doc,
                        error,
                    };
                }
            };
            LspEvent::Hover {
                request: request.id,
                doc: request.doc,
                markdown: hover_markdown(&hover.contents),
                range,
            }
        }
        RawResult::Definition(response) => {
            let locations = match response {
                None => Vec::new(),
                Some(lsp_types::GotoDefinitionResponse::Scalar(location)) => vec![location],
                Some(lsp_types::GotoDefinitionResponse::Array(locations)) => locations,
                Some(lsp_types::GotoDefinitionResponse::Link(links)) => links
                    .into_iter()
                    .map(|link| lsp_types::Location {
                        uri: link.target_uri,
                        range: link.target_selection_range,
                    })
                    .collect(),
            };
            LspEvent::Locations {
                request: request.id,
                doc: request.doc,
                kind: LocationKind::Definition,
                items: convert_locations(&snapshot, request, &locations),
            }
        }
        RawResult::References(locations) => LspEvent::Locations {
            request: request.id,
            doc: request.doc,
            kind: LocationKind::References,
            items: convert_locations(&snapshot, request, &locations.unwrap_or_default()),
        },
        RawResult::Formatting(edits) => {
            // All or nothing: a document laid out in part can be broken.
            let edits = edits
                .unwrap_or_default()
                .into_iter()
                .map(|edit| {
                    Ok(LspTextEdit {
                        range: snapshot.native_range_within(edit.range)?,
                        new_text: edit.new_text,
                    })
                })
                .collect::<Result<_, LspError>>();
            match edits {
                Ok(edits) => LspEvent::Formatting {
                    request: request.id,
                    doc: request.doc,
                    edits,
                },
                Err(error) => LspEvent::RequestFailed {
                    request: request.id,
                    doc: request.doc,
                    error,
                },
            }
        }
    }
}

/// The edits of `edit` by file, or why they can't all be made: a rename or a
/// fix applied in part would leave the project broken.
fn convert_workspace_edit(
    snapshot: &Snapshot,
    request: &PendingRequest,
    edit: lsp_types::WorkspaceEdit,
) -> Result<LspWorkspaceEdit, LspError> {
    use lsp_types::{DocumentChangeOperation, DocumentChanges, OneOf};
    let own = request.uri.to_file_path().ok();
    let mut files: BTreeMap<PathBuf, Vec<lsp_types::TextEdit>> = BTreeMap::new();
    let mut add = |uri: Url, edits: Vec<lsp_types::TextEdit>| -> Result<(), LspError> {
        let path = uri
            .to_file_path()
            .map_err(|()| LspError::OutsideWorktree(uri.to_string()))?;
        if own.as_ref() != Some(&path) && !contains_path_provably(&request.worktree, &path) {
            return Err(LspError::OutsideWorktree(path.display().to_string()));
        }
        files.entry(path).or_default().extend(edits);
        Ok(())
    };
    let documents = match edit.document_changes {
        Some(DocumentChanges::Edits(documents)) => documents,
        Some(DocumentChanges::Operations(operations)) => operations
            .into_iter()
            .map(|operation| match operation {
                DocumentChangeOperation::Edit(document) => Ok(document),
                DocumentChangeOperation::Op(_) => Err(LspError::FileOperations),
            })
            .collect::<Result<Vec<_>, LspError>>()?,
        None => {
            for (uri, edits) in edit.changes.unwrap_or_default() {
                add(uri, edits)?;
            }
            Vec::new()
        }
    };
    for document in documents {
        if let Some(version) = document.text_document.version
            && document.text_document.uri == *request.uri
            && version != request.version
        {
            return Err(LspError::StaleVersion {
                result: version,
                current: request.version,
            });
        }
        let edits = document
            .edits
            .into_iter()
            .map(|edit| match edit {
                OneOf::Left(edit) => edit,
                OneOf::Right(annotated) => annotated.text_edit,
            })
            .collect();
        add(document.text_document.uri, edits)?;
    }
    let files = files
        .into_iter()
        .filter(|(_, edits)| !edits.is_empty())
        .map(|(path, mut edits)| {
            let known = own.as_ref() == Some(&path);
            // The order servers list places in is no part of the answer.
            // Edits at one place keep theirs, which is what it means there.
            edits.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
            let edits = edits
                .into_iter()
                .map(|edit| {
                    Ok(LspTextEdit {
                        range: if known {
                            snapshot.native_range(edit.range)?
                        } else {
                            LspRange::new(
                                LspPosition::new(edit.range.start.line, edit.range.start.character),
                                LspPosition::new(edit.range.end.line, edit.range.end.character),
                            )
                        },
                        new_text: edit.new_text,
                    })
                })
                .collect::<Result<_, LspError>>()?;
            Ok(LspFileEdits {
                path,
                edits,
                coordinates: if known {
                    LspCoordinates::Scalar
                } else {
                    LspCoordinates::Utf16
                },
            })
        })
        .collect::<Result<Vec<_>, LspError>>()?;
    if files.is_empty() {
        return Err(LspError::NothingToChange);
    }
    Ok(LspWorkspaceEdit { files })
}

/// The offers that can be taken: a command runs in the server, which then
/// asks for edits nobody previewed, and a disabled one says only why not.
/// Fixes come first, and the one the server prefers before the others.
fn convert_code_actions(offers: lsp_types::CodeActionResponse) -> Vec<LspCodeAction> {
    let mut actions: Vec<lsp_types::CodeAction> = offers
        .into_iter()
        .filter_map(|offer| match offer {
            lsp_types::CodeActionOrCommand::CodeAction(action)
                if action.disabled.is_none()
                    && (action.edit.is_some() || action.data.is_some()) =>
            {
                Some(action)
            }
            _ => None,
        })
        .collect();
    let of_kind = |action: &lsp_types::CodeAction, kind: &str| {
        action.kind.as_ref().is_some_and(|given| {
            given
                .as_str()
                .strip_prefix(kind)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        })
    };
    // Stable, so the server's order stands within each group.
    actions.sort_by_key(|action| {
        (
            if of_kind(action, "quickfix") {
                0
            } else if of_kind(action, "source") {
                2
            } else {
                1
            },
            !action.is_preferred.unwrap_or(false),
        )
    });
    actions
        .into_iter()
        .map(|action| LspCodeAction {
            title: action.title.clone(),
            action: Arc::new(action),
        })
        .collect()
}

pub(super) fn hover_markdown(contents: &lsp_types::HoverContents) -> Option<String> {
    fn marked(value: &lsp_types::MarkedString) -> String {
        match value {
            lsp_types::MarkedString::String(text) => text.clone(),
            lsp_types::MarkedString::LanguageString(block) => {
                format!("```{}\n{}\n```", block.language, block.value)
            }
        }
    }
    let text = match contents {
        lsp_types::HoverContents::Scalar(value) => marked(value),
        lsp_types::HoverContents::Array(values) => values
            .iter()
            .map(marked)
            .collect::<Vec<String>>()
            .join("\n\n"),
        lsp_types::HoverContents::Markup(markup) => markup.value.clone(),
    };
    (!text.trim().is_empty()).then_some(text)
}

pub(super) fn convert_locations(
    snapshot: &Snapshot,
    request: &PendingRequest,
    locations: &[lsp_types::Location],
) -> Vec<LspLocation> {
    locations
        .iter()
        .filter_map(|location| {
            // Only the requesting document's text is known here, so only its
            // ranges can be converted to editor coordinates.
            let (range, coordinates) = if location.uri == *request.uri {
                (
                    snapshot.native_range(location.range).ok()?,
                    LspCoordinates::Scalar,
                )
            } else {
                (
                    LspRange::new(
                        LspPosition::new(location.range.start.line, location.range.start.character),
                        LspPosition::new(location.range.end.line, location.range.end.character),
                    ),
                    LspCoordinates::Utf16,
                )
            };
            let target = match location.uri.to_file_path() {
                // A path that cannot be *proved* to resolve inside the
                // worktree opens read-only: guessing wrong here would offer a
                // writable buffer over a file outside the user's worktree.
                Ok(path) if contains_path_provably(&request.worktree, &path) => {
                    LspTarget::Workspace { path }
                }
                Ok(path) => LspTarget::External { path },
                Err(()) => LspTarget::Uri {
                    uri: location.uri.to_string(),
                },
            };
            Some(LspLocation {
                target,
                range,
                coordinates,
            })
        })
        .collect()
}

pub(super) fn completion_kind(kind: lsp_types::CompletionItemKind) -> Option<LspCompletionKind> {
    Some(match kind {
        lsp_types::CompletionItemKind::TEXT => LspCompletionKind::Text,
        lsp_types::CompletionItemKind::METHOD => LspCompletionKind::Method,
        lsp_types::CompletionItemKind::FUNCTION => LspCompletionKind::Function,
        lsp_types::CompletionItemKind::CONSTRUCTOR => LspCompletionKind::Constructor,
        lsp_types::CompletionItemKind::FIELD => LspCompletionKind::Field,
        lsp_types::CompletionItemKind::VARIABLE => LspCompletionKind::Variable,
        lsp_types::CompletionItemKind::CLASS => LspCompletionKind::Class,
        lsp_types::CompletionItemKind::INTERFACE => LspCompletionKind::Interface,
        lsp_types::CompletionItemKind::MODULE => LspCompletionKind::Module,
        lsp_types::CompletionItemKind::PROPERTY => LspCompletionKind::Property,
        lsp_types::CompletionItemKind::UNIT => LspCompletionKind::Unit,
        lsp_types::CompletionItemKind::VALUE => LspCompletionKind::Value,
        lsp_types::CompletionItemKind::ENUM => LspCompletionKind::Enum,
        lsp_types::CompletionItemKind::KEYWORD => LspCompletionKind::Keyword,
        lsp_types::CompletionItemKind::SNIPPET => LspCompletionKind::Snippet,
        lsp_types::CompletionItemKind::COLOR => LspCompletionKind::Color,
        lsp_types::CompletionItemKind::FILE => LspCompletionKind::File,
        lsp_types::CompletionItemKind::REFERENCE => LspCompletionKind::Reference,
        lsp_types::CompletionItemKind::FOLDER => LspCompletionKind::Folder,
        lsp_types::CompletionItemKind::ENUM_MEMBER => LspCompletionKind::EnumMember,
        lsp_types::CompletionItemKind::CONSTANT => LspCompletionKind::Constant,
        lsp_types::CompletionItemKind::STRUCT => LspCompletionKind::Struct,
        lsp_types::CompletionItemKind::EVENT => LspCompletionKind::Event,
        lsp_types::CompletionItemKind::OPERATOR => LspCompletionKind::Operator,
        lsp_types::CompletionItemKind::TYPE_PARAMETER => LspCompletionKind::TypeParameter,
        _ => return None,
    })
}

/// Converts one completion item, or reports why it cannot be offered.
///
/// Unlike a diagnostic batch — where dropping one unconvertible range still
/// leaves the other real problems visible — a completion is applied as a
/// whole. An item whose primary edit or *any* of whose `additionalTextEdits`
/// cannot be converted is therefore refused outright: applying the
/// convertible subset would silently corrupt the buffer (a missing import
/// edit, an inserted call without its argument list).
pub(super) fn convert_completion(
    snapshot: &Snapshot,
    at: lsp_types::Position,
    item: &lsp_types::CompletionItem,
) -> Result<LspCompletionItem, LspError> {
    let is_snippet = item.insert_text_format == Some(lsp_types::InsertTextFormat::SNIPPET);
    // Application order is fixed by the protocol: `textEdit` wins over
    // `insertText`, which wins over `label`.
    let edit = match &item.text_edit {
        Some(lsp_types::CompletionTextEdit::Edit(text_edit)) => LspCompletionEdit {
            range: snapshot.native_range(text_edit.range)?,
            replace_range: None,
            new_text: text_edit.new_text.clone(),
            snippet: None,
        },
        Some(lsp_types::CompletionTextEdit::InsertAndReplace(both)) => LspCompletionEdit {
            range: snapshot.native_range(both.insert)?,
            replace_range: Some(snapshot.native_range(both.replace)?),
            new_text: both.new_text.clone(),
            snippet: None,
        },
        None => {
            let position = snapshot.native_position(at)?;
            LspCompletionEdit {
                range: snapshot.identifier_prefix(position),
                replace_range: None,
                new_text: item
                    .insert_text
                    .clone()
                    .unwrap_or_else(|| item.label.clone()),
                snippet: None,
            }
        }
    };
    let mut additional_edits = Vec::new();
    for text_edit in item.additional_text_edits.iter().flatten() {
        additional_edits.push(LspCompletionEdit {
            range: snapshot.native_range(text_edit.range)?,
            replace_range: None,
            new_text: text_edit.new_text.clone(),
            snippet: None,
        });
    }
    Ok(LspCompletionItem {
        label: item.label.clone(),
        kind: item.kind.and_then(completion_kind),
        detail: item.detail.clone(),
        documentation: item
            .documentation
            .as_ref()
            .map(|documentation| match documentation {
                lsp_types::Documentation::String(text) => text.clone(),
                lsp_types::Documentation::MarkupContent(markup) => markup.value.clone(),
            }),
        sort_text: item.sort_text.clone(),
        filter_text: item.filter_text.clone(),
        preselect: item.preselect.unwrap_or(false),
        deprecated: item.deprecated.unwrap_or(false)
            || item
                .tags
                .iter()
                .flatten()
                .any(|tag| *tag == lsp_types::CompletionItemTag::DEPRECATED),
        edit: expand_edit(edit, is_snippet),
        additional_edits,
    })
}

/// Expands snippet syntax so `new_text` is always literal text a caller can
/// insert verbatim, with tab stops offered alongside.
pub(super) fn expand_edit(mut edit: LspCompletionEdit, is_snippet: bool) -> LspCompletionEdit {
    if !is_snippet {
        return edit;
    }
    let snippet = parse_snippet(&edit.new_text);
    edit.new_text = snippet.text.clone();
    edit.snippet = Some(snippet);
    edit
}

/// Parses the LSP snippet grammar subset servers actually emit: `$n`, `${n}`,
/// `${n:default}` with nesting, `${n|a,b|}` choices, `${VAR}` and
/// `${VAR:default}` variables, and `\$` / `\}` / `\\` escapes. Anything
/// unterminated stays literal.
pub(super) fn parse_snippet(source: &str) -> LspSnippet {
    let mut text = String::with_capacity(source.len());
    let mut stops: Vec<LspSnippetStop> = Vec::new();
    expand_snippet(source, 0, &mut text, &mut stops);
    // Visit order is ascending index with the final `$0` last.
    stops.sort_by_key(|stop| {
        if stop.index == 0 {
            u64::MAX
        } else {
            u64::from(stop.index)
        }
    });
    LspSnippet { text, stops }
}

/// How deep placeholders nest before one is inserted as it was written.
const MAX_SNIPPET_NESTING: usize = 32;

fn expand_snippet(source: &str, depth: usize, text: &mut String, stops: &mut Vec<LspSnippetStop>) {
    let bytes = source.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' if index + 1 < bytes.len() && matches!(bytes[index + 1], b'$' | b'}' | b'\\') => {
                text.push(char::from(bytes[index + 1]));
                index += 2;
            }
            b'$' if index + 1 < bytes.len() && bytes[index + 1].is_ascii_digit() => {
                let mut end = index + 1;
                while end < bytes.len() && bytes[end].is_ascii_digit() {
                    end += 1;
                }
                let number: u32 = source[index + 1..end].parse().unwrap_or(0);
                let start = text.len();
                stops.push(LspSnippetStop {
                    index: number,
                    range: start..start,
                });
                index = end;
            }
            b'$' if index + 1 < bytes.len() && bytes[index + 1] == b'{' => {
                match snippet_placeholder_end(bytes, index + 1) {
                    Some(close) => {
                        if depth < MAX_SNIPPET_NESTING {
                            expand_placeholder(&source[index + 2..close], depth, text, stops);
                        } else {
                            text.push_str(&source[index..=close]);
                        }
                        index = close + 1;
                    }
                    None => {
                        text.push('$');
                        index += 1;
                    }
                }
            }
            _ => {
                let character = source[index..]
                    .chars()
                    .next()
                    .expect("index is on a character boundary");
                text.push(character);
                index += character.len_utf8();
            }
        }
    }
}

/// Index of the `}` matching the `{` at `open`, honouring nesting and escapes.
fn snippet_placeholder_end(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = open;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 1,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// Offset and kind of the first unescaped `:` or `|` in a placeholder body.
/// Escaped delimiters belong to the text, not to the grammar.
fn snippet_delimiter(body: &str) -> Option<(usize, char)> {
    let mut escaped = false;
    for (offset, character) in body.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            ':' | '|' => return Some((offset, character)),
            _ => {}
        }
    }
    None
}

/// The first element of a choice list, split on the first *unescaped* comma.
///
/// `\,` and `\|` are unescaped here because they are only special inside a
/// choice list; every other escape is left for [`expand_snippet`].
fn first_snippet_choice(choices: &str) -> String {
    let mut first = String::with_capacity(choices.len());
    let mut characters = choices.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\\' => match characters.peek() {
                Some(',' | '|') => {
                    first.push(characters.next().expect("peeked"));
                }
                _ => first.push('\\'),
            },
            // An unescaped comma ends the element and an unescaped bar ends
            // the list.
            ',' | '|' => break,
            _ => first.push(character),
        }
    }
    first
}

fn expand_placeholder(
    body: &str,
    depth: usize,
    text: &mut String,
    stops: &mut Vec<LspSnippetStop>,
) {
    let (head, tail) = match snippet_delimiter(body) {
        Some((offset, delimiter)) => (&body[..offset], Some((delimiter, &body[offset + 1..]))),
        None => (body, None),
    };
    let numbered: Option<u32> = head.parse().ok();
    let start = text.len();
    match tail {
        // `${1:default}` and `${VAR:default}`.
        Some((':', default)) => expand_snippet(default, depth + 1, text, stops),
        // `${1|a,b|}` renders its first choice.
        Some(('|', choices)) => {
            expand_snippet(&first_snippet_choice(choices), depth + 1, text, stops);
        }
        // A bare `${VAR}` with no known value contributes nothing.
        _ => {}
    }
    if let Some(index) = numbered {
        stops.push(LspSnippetStop {
            index,
            range: start..text.len(),
        });
    }
}
