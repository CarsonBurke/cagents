//! Quick open: the files of the tab it opened over, found by name as
//! [`cagents_ui_kit::file_ranking`] ranks them.
use super::*;
use cagents_ui_kit::file_ranking::{Candidate, Query, Ranked, rank, split_highlights};

/// The most rows the palette shows at once.
pub(super) const LIMIT: usize = 40;

pub(super) use crate::launch::LineTarget;

/// `count` with its thousands set apart, as "50,000".
fn thousands(count: usize) -> String {
    let digits = count.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The height of one result row, which keyboard selection scrolls by.
pub(super) const ROW_HEIGHT: f32 = 40.0;
pub(super) const ROW_SPACING: f32 = 2.0;
/// How many rows the list shows before it scrolls.
const VISIBLE_ROWS: usize = 12;
const QUERY_ID: &str = "ceditor.quick-open.query";
pub(super) const RESULTS_ID: &str = "ceditor.quick-open.results";

/// The open quick-open palette: the files of the tab it opened over, listed
/// once, and the rows the current query ranks from them.
/// Every file of a folder, walked and prepared for ranking off the update
/// thread.
#[derive(Debug, Clone)]
pub struct Listing {
    candidates: Vec<Candidate>,
    /// Some folders couldn't be read, so their files are missing.
    skipped: bool,
    /// How many entries the walk looked at before it stopped short of
    /// every file.
    partial: Option<usize>,
}

pub(super) struct Palette {
    pub(super) query: String,
    parsed: Query,
    index: usize,
    card: CardId,
    candidates: Vec<Candidate>,
    recent: Vec<PathBuf>,
    rows: Vec<Ranked>,
    /// Every candidate the query matched, which a longer query narrows.
    matched: Vec<usize>,
    /// The query `rows` and `matched` were ranked for.
    ranked: Query,
    /// The files are still being read: a folder's walked, `candidates`
    /// holding what its tree has listed so far, or a Git tab's first list.
    pub(super) listing: bool,
    /// How many entries the walk looked at before it stopped short of
    /// every file.
    partial: Option<usize>,
    /// Why the list is incomplete when the files couldn't be read, or not
    /// from every folder.
    pub(super) trouble: Option<String>,
    generation: u64,
    cancel: CancellationToken,
}

/// The files among `files` as quick open offers them.
fn file_candidates(files: &[RepositoryFile]) -> Vec<Candidate> {
    files
        .iter()
        .filter(|file| !file.directory)
        .map(|file| Candidate::new(file.path.clone()))
        .collect()
}

impl Drop for Palette {
    /// A dismissed palette abandons the walk it started.
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Palette {
    fn set_query(&mut self, query: String) {
        self.parsed = Query::parse(&query);
        self.query = query;
        // A new query means a new result list: start at its top.
        self.index = 0;
        let within = self.parsed.narrows(&self.ranked);
        self.rerank(within);
    }

    /// Ranks the candidates for the query, among the last matches only when
    /// `within` says the query can only narrow them.
    fn rerank(&mut self, within: bool) {
        let earlier = std::mem::take(&mut self.matched);
        let ranking = rank(
            &self.candidates,
            &self.parsed,
            &self.recent,
            within.then_some(earlier.as_slice()),
            LIMIT,
        );
        self.rows = ranking.rows;
        self.matched = ranking.matched;
        self.ranked = self.parsed.clone();
    }

    /// Replaces the candidates with a fuller listing, keeping the selected
    /// file selected when the reader moved to it or typed a query that
    /// found it, so Enter pressed as the walk lands opens what was shown.
    fn relist(&mut self, candidates: Vec<Candidate>) {
        let chosen = (self.index > 0 || !self.parsed.names_nothing())
            .then(|| self.path(self.selection()).map(Path::to_path_buf))
            .flatten();
        self.candidates = candidates;
        self.rerank(false);
        self.index = chosen
            .and_then(|chosen| (0..self.rows.len()).find(|&row| self.path(row) == Some(&chosen)))
            .unwrap_or(0);
    }

    /// How many rows the keyboard can move through.
    fn entries(&self) -> usize {
        if self.parsed.line_only {
            usize::from(self.parsed.line.is_some())
        } else {
            self.rows.len()
        }
    }

    /// The selection, held to the rows listed, so a shrinking result set
    /// never leaves the highlight off the end.
    pub(super) fn selection(&self) -> usize {
        self.index.min(self.entries().saturating_sub(1))
    }

    /// The path the row at `index` offers.
    pub(super) fn path(&self, index: usize) -> Option<&Path> {
        let row = self.rows.get(index)?;
        Some(&self.candidates[row.index].path)
    }

    /// Lists `paths` in place of the tab's files.
    #[cfg(test)]
    pub(super) fn list(&mut self, paths: Vec<PathBuf>) {
        self.listing = false;
        self.relist(paths.into_iter().map(Candidate::new).collect());
    }

    /// The message this palette's walk delivers when it lists `paths`.
    #[cfg(test)]
    pub(super) fn listed(&self, paths: Vec<PathBuf>) -> Message {
        Message::QuickOpenListed {
            generation: self.generation,
            result: Ok(Listing {
                candidates: paths.into_iter().map(Candidate::new).collect(),
                skipped: false,
                partial: None,
            }),
        }
    }

    fn reveal(&self) -> Task<Message> {
        cagents_ui_kit::interaction::reveal_list_selection(
            widget::Id::new(RESULTS_ID),
            self.selection(),
            ROW_HEIGHT,
            ROW_SPACING,
        )
    }
}

impl Editor {
    /// Opens the palette over the active tab with `query` typed, or closes
    /// it when it is already open with nothing new to type.
    pub(super) fn open_quick_open(&mut self, query: &str) -> Task<Message> {
        if let Some(palette) = &mut self.quick_open {
            // A palette's own chord closes it, and the other one switches
            // between finding files and going to a line.
            if palette.parsed.line_only == query.starts_with(':') {
                return self.close_quick_open();
            }
            palette.set_query(query.to_owned());
            return self.focus_quick_open();
        }
        let Some(tab) = self.current() else {
            return Task::none();
        };
        let card = tab.id;
        let walk = tab.runtime.is_directory_only();
        let root = tab.runtime.descriptor.worktree.clone();
        // A Git tab's list names every file, once it is read. A folder's tree
        // lists only the folders opened in it, which stands in while the walk
        // runs.
        let recent = self.recent_files(card);
        let mut candidates = Vec::new();
        if walk {
            candidates = file_candidates(tab.runtime.listed_files());
            // The files visited lately are worth offering before the walk
            // reaches them.
            let listed: std::collections::HashSet<&Path> = candidates
                .iter()
                .map(|candidate| candidate.path.as_path())
                .collect();
            let missing: Vec<Candidate> = recent
                .iter()
                .filter(|path| !listed.contains(path.as_path()))
                .map(|path| Candidate::new(path.clone()))
                .collect();
            candidates.extend(missing);
        }
        self.quick_open_generation = self.quick_open_generation.wrapping_add(1);
        let generation = self.quick_open_generation;
        let cancel = CancellationToken::new();
        let mut palette = Palette {
            query: String::new(),
            parsed: Query::parse(""),
            index: 0,
            card,
            candidates,
            recent,
            rows: Vec::new(),
            matched: Vec::new(),
            ranked: Query::parse(""),
            listing: true,
            partial: None,
            trouble: None,
            generation,
            cancel: cancel.clone(),
        };
        palette.set_query(query.to_owned());
        self.quick_open = Some(palette);
        let listing = if walk {
            cosmic::task::future(async move {
                let result = tokio::task::spawn_blocking(move || {
                    // Preparing the candidates is a pass over every path, so
                    // it is done here rather than on the update thread.
                    repository_widget::walk_directory_files(&root, &cancel).map(|found| Listing {
                        skipped: found.coverage.skipped_folders,
                        partial: found.coverage.stopped.map(|stop| match stop {
                            repository_widget::SearchStop::Entries(limit)
                            | repository_widget::SearchStop::Folders(limit) => limit,
                        }),
                        candidates: found
                            .files
                            .into_iter()
                            .map(|file| Candidate::new(file.path))
                            .collect(),
                    })
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
                Message::QuickOpenListed { generation, result }
            })
        } else {
            self.fill_quick_open(card)
        };
        Task::batch([self.focus_quick_open(), listing])
    }

    /// Fills a palette waiting for the file list of `card`'s Git tab, which
    /// has been read or has failed. One already filled keeps its files: a
    /// background refresh would only rebuild them under the reader's typing.
    pub(super) fn fill_quick_open(&mut self, card: CardId) -> Task<Message> {
        let Some(palette) = self.quick_open.as_mut().filter(|palette| {
            palette.card == card && (palette.listing || palette.trouble.is_some())
        }) else {
            return Task::none();
        };
        let Some(files) = self
            .tabs
            .iter()
            .find(|tab| tab.id == card && !tab.runtime.is_directory_only())
            .and_then(|tab| tab.runtime.file_list())
        else {
            return Task::none();
        };
        palette.listing = false;
        match files {
            Ok(files) => {
                palette.trouble = None;
                palette.relist(file_candidates(files));
            }
            Err(error) => {
                palette.trouble = Some(format!("Couldn't list this repository's files ({error})."));
            }
        }
        palette.reveal()
    }

    /// Dismisses the palette and gives the keyboard back to the file, once
    /// anything that waited behind the palette has gone ahead.
    fn close_quick_open(&mut self) -> Task<Message> {
        self.quick_open = None;
        let resume = self.resume_pending_files();
        Task::batch([resume, self.focus_active_editor()])
    }

    /// Closes the palette for a choice made in it, which is newer than a
    /// step to a folder still waiting for its save and supersedes it.
    fn leave_quick_open_for_choice(&mut self) {
        self.quick_open = None;
        for tab in &mut self.tabs {
            tab.leaving_for_folder = None;
        }
    }

    fn focus_quick_open(&self) -> Task<Message> {
        let id = widget::Id::new(QUERY_ID);
        let reveal = self
            .quick_open
            .as_ref()
            .map_or_else(Task::none, Palette::reveal);
        iced::widget::operation::focus(id.clone())
            .chain(widget::text_input::move_cursor_to_end(id))
            .map(cosmic::Action::App)
            .chain(reveal)
    }

    /// Files of the active tab's folder the reader visited, most recent
    /// first: where Back would go, then files open in other tabs.
    fn recent_files(&self, card: CardId) -> Vec<PathBuf> {
        let Some(tab) = self.tab(card) else {
            return Vec::new();
        };
        let worktree = &tab.runtime.descriptor.worktree;
        let current = tab.runtime.selected_path();
        let same_folder = |id: CardId| {
            self.tab(id)
                .is_some_and(|other| other.runtime.descriptor.worktree == *worktree)
        };
        let mut recent: Vec<PathBuf> = Vec::new();
        let visited = self
            .history
            .visited()
            .filter(|(id, _)| same_folder(*id))
            .map(|(_, path)| path.to_path_buf());
        let open = self
            .tab_history
            .recent()
            .iter()
            .chain(self.tabs.iter().map(|tab| &tab.id))
            .filter(|&&id| id != card && same_folder(id))
            .filter_map(|&id| Some(self.tab(id)?.runtime.selected_path()?.to_path_buf()));
        for path in visited.chain(open) {
            if Some(path.as_path()) != current && !recent.contains(&path) {
                recent.push(path);
            }
        }
        recent
    }

    pub(super) fn quick_open_update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::QuickOpen => self.open_quick_open(""),
            Message::GoToLine => self.open_quick_open(":"),
            Message::QuickOpenQueryChanged(query) => {
                let Some(palette) = &mut self.quick_open else {
                    return Task::none();
                };
                palette.set_query(query);
                palette.reveal()
            }
            Message::QuickOpenNext | Message::QuickOpenPrevious => {
                let Some(palette) = &mut self.quick_open else {
                    return Task::none();
                };
                let total = palette.entries();
                if total > 0 {
                    let selected = palette.selection();
                    palette.index = if matches!(message, Message::QuickOpenNext) {
                        (selected + 1) % total
                    } else {
                        selected.checked_sub(1).unwrap_or(total - 1)
                    };
                }
                palette.reveal()
            }
            Message::QuickOpenActivate => {
                let Some(palette) = &self.quick_open else {
                    return Task::none();
                };
                let path = palette.path(palette.selection()).map(Path::to_path_buf);
                self.pick(path)
            }
            Message::QuickOpenPick(path) => self.pick(path),
            Message::QuickOpenListed { generation, result } => {
                let Some(palette) = &mut self.quick_open else {
                    return Task::none();
                };
                if palette.generation != generation {
                    return Task::none();
                }
                palette.listing = false;
                match result {
                    Ok(listing) => {
                        palette.partial = listing.partial;
                        palette.trouble = listing.skipped.then(|| {
                            "Some folders couldn't be read, so their files aren't listed."
                                .to_owned()
                        });
                        palette.relist(listing.candidates);
                    }
                    Err(error) => {
                        palette.trouble = Some(format!(
                            "Couldn't list this folder's files ({error}), so only the folders \
                             opened in the sidebar are searched."
                        ));
                    }
                }
                self.quick_open
                    .as_ref()
                    .map_or_else(Task::none, Palette::reveal)
            }
            Message::CloseQuickOpen => self.close_quick_open(),
            _ => Task::none(),
        }
    }

    /// Goes to the line typed, in line mode, or opens `path`. A row names
    /// its path rather than its place, which a fuller listing can change
    /// before the click arrives.
    fn pick(&mut self, path: Option<PathBuf>) -> Task<Message> {
        let Some(palette) = &self.quick_open else {
            return Task::none();
        };
        let card = palette.card;
        let line = palette.parsed.line;
        if palette.parsed.line_only {
            let has_lines = self.tab(card).is_some_and(|tab| {
                tab.runtime.line_count().is_some() || tab.runtime.document_opening()
            });
            let Some(line) = line.filter(|_| has_lines) else {
                return Task::none();
            };
            self.leave_quick_open_for_choice();
            let go = self.go_to_line_here(card, line);
            return Task::batch([go, self.resume_pending_files()]);
        }
        let Some(path) = path else {
            return Task::none();
        };
        self.leave_quick_open_for_choice();
        let current = self
            .tab(card)
            .is_some_and(|tab| tab.runtime.selected_path() == Some(path.as_path()));
        let chosen = if current {
            match line {
                Some(line) => self.go_to_line_here(card, line),
                None => self.focus_active_editor(),
            }
        } else {
            self.request_file_at(card, path, line)
        };
        Task::batch([chosen, self.resume_pending_files()])
    }

    /// Moves the caret in the file `card` shows to `target`, now or, while
    /// it is still opening, once it opens.
    pub(super) fn go_to_line_here(&mut self, card: CardId, target: LineTarget) -> Task<Message> {
        let Some(tab) = self.tab_mut(card) else {
            return Task::none();
        };
        if tab.runtime.document_opening() {
            tab.runtime.go_to_line_on_open(target.line, target.column);
            return self.focus_active_editor();
        }
        let from = self.here();
        let task = self.go_to_line(card, target);
        self.left(from);
        Task::batch([task, self.focus_active_editor()])
    }

    /// Moves the caret in `card`'s open file to `target`.
    pub(super) fn go_to_line(&mut self, card: CardId, target: LineTarget) -> Task<Message> {
        let Some(tab) = self.tab_mut(card) else {
            return Task::none();
        };
        tab.runtime
            .go_to_line(card, target.line, target.column)
            .map_or_else(Task::none, repository_task)
    }

    /// Moves the caret to `target` in `canonical`, which `card` has open or
    /// is opening, whenever its text is there to move in.
    pub(super) fn go_to_line_when_open(
        &mut self,
        card: CardId,
        canonical: &Path,
        target: LineTarget,
    ) -> Task<Message> {
        let Some(tab) = self.tab_mut(card) else {
            return Task::none();
        };
        if let Some(pending) = tab
            .pending_file
            .as_mut()
            .filter(|pending| pending.canonical.as_deref() == Some(canonical))
        {
            pending.line = Some(target);
            return Task::none();
        }
        if tab.owned_file.as_deref() != Some(canonical) {
            return Task::none();
        }
        if tab.runtime.line_count().is_some() {
            return self.go_to_line(card, target);
        }
        tab.runtime.go_to_line_on_open(target.line, target.column);
        Task::none()
    }

    pub(super) fn quick_open_view<'a>(&'a self, palette: &'a Palette) -> Element<'a, Message> {
        let selected = palette.selection();
        let row = |content: Element<'static, Message>, index: usize, message: Message| {
            widget::button::custom(
                widget::container(content)
                    .height(Length::Fill)
                    .align_y(iced::Alignment::Center),
            )
            .height(ROW_HEIGHT)
            .width(Length::Fill)
            // The command palette's tint rather than an accent fill, which
            // would hide the accent of the letters the query matched.
            .class(cagents_ui_kit::sidebar::sidebar_button_style(
                index == selected,
            ))
            .on_press(message)
            .into()
        };
        let mut rows: Vec<Element<'_, Message>> = Vec::new();
        let mut caption: Option<String>;
        if palette.parsed.line_only {
            enum Text {
                Lines(usize),
                Opening,
                Missing(&'static str),
            }
            let runtime = self.tab(palette.card).map(|tab| &tab.runtime);
            let text = if let Some(lines) = runtime.and_then(RepositoryRuntime::line_count) {
                Text::Lines(lines)
            } else if runtime.is_some_and(RepositoryRuntime::document_opening) {
                Text::Opening
            } else if runtime.is_some_and(|runtime| runtime.selected_path().is_some()) {
                Text::Missing("This file has no lines of text to go to")
            } else {
                Text::Missing("Open a file to go to a line in it")
            };
            let go = |target: LineTarget, lines: Option<usize>| {
                let line = lines.map_or(target.line, |lines| target.line.min(lines));
                let label = match target.column {
                    Some(column) => format!("Go to line {line}, column {column}"),
                    None => format!("Go to line {line}"),
                };
                row(design::body(label).into(), 0, Message::QuickOpenPick(None))
            };
            match (palette.parsed.line, text) {
                (_, Text::Missing(why)) => caption = Some(why.to_owned()),
                (None, Text::Lines(lines)) => {
                    caption = Some(format!("Type a line number from 1 to {lines}"));
                }
                (None, Text::Opening) => {
                    caption = Some("Type a line number to go to once the file opens".to_owned());
                }
                (Some(target), Text::Lines(lines)) => {
                    rows.push(go(target, Some(lines)));
                    let now = runtime
                        .and_then(RepositoryRuntime::caret_status)
                        .map_or(String::new(), |caret| {
                            format!(" The caret is on line {}.", thousands(caret.line))
                        });
                    caption = Some(format!("The file has {} lines.{now}", thousands(lines)));
                }
                (Some(target), Text::Opening) => {
                    rows.push(go(target, None));
                    caption = Some("The file is still opening".to_owned());
                }
            }
        } else {
            let accent = cosmic::theme::Text::Custom(design::accent_text);
            for (index, ranked) in palette.rows.iter().enumerate() {
                let candidate = &palette.candidates[ranked.index];
                let name = candidate.name;
                let (folder, file) = candidate.text.split_at(name);
                let folder = folder.trim_end_matches('/');
                let (in_folder, in_name) = split_highlights(&ranked.highlights, name, folder.len());
                let mut label = vec![
                    ui_controls::fade_text(file.to_owned())
                        .highlight(&in_name, accent)
                        .into(),
                ];
                if !folder.is_empty() {
                    label.push(
                        ui_controls::FadeText::caption(folder.to_owned())
                            .edge(ui_controls::FadeEdge::Start)
                            .highlight(&in_folder, accent)
                            .width(Length::Fill)
                            .into(),
                    );
                }
                rows.push(row(
                    widget::row::with_children(label)
                        .spacing(8)
                        .align_y(iced::Alignment::Center)
                        .into(),
                    index,
                    Message::QuickOpenPick(Some(candidate.path.clone())),
                ));
            }
            caption = if palette.listing {
                Some("Listing files…".to_owned())
            } else if rows.is_empty() {
                if palette.candidates.is_empty() {
                    // Files that couldn't be listed may well exist.
                    palette
                        .trouble
                        .is_none()
                        .then(|| "No files to open".to_owned())
                } else {
                    Some("No matching files".to_owned())
                }
            } else if palette.matched.len() > rows.len() {
                Some(if palette.parsed.names_nothing() {
                    let lead = if palette.recent.is_empty() {
                        ""
                    } else {
                        "Recent files first. "
                    };
                    format!(
                        "{lead}Type to search all {} files.",
                        thousands(palette.matched.len())
                    )
                } else {
                    format!(
                        "Best {} of {} matches. Type more to narrow them.",
                        rows.len(),
                        thousands(palette.matched.len())
                    )
                })
            } else {
                None
            };
            if let Some(target) = palette.parsed.line.filter(|_| !rows.is_empty()) {
                let note = format!("Enter opens the file at line {}.", thousands(target.line));
                caption = Some(match caption {
                    Some(caption) => format!("{note} {caption}"),
                    None => note,
                });
            }
            let partial = palette.partial.map(|limit| {
                format!(
                    "This folder is too large to list whole: only its first {} files and \
                     folders are searched.",
                    thousands(limit)
                )
            });
            for note in [partial, palette.trouble.clone()].into_iter().flatten() {
                caption = Some(match caption {
                    Some(caption) => format!("{caption} {note}"),
                    None => note,
                });
            }
        }
        let mut content = vec![
            widget::text::title3(if palette.parsed.line_only {
                "Go to line"
            } else {
                "Quick open"
            })
            .into(),
            widget::text_input("Search files, or :line to go to a line", &palette.query)
                .id(widget::Id::new(QUERY_ID))
                .on_input(Message::QuickOpenQueryChanged)
                .into(),
        ];
        if !rows.is_empty() {
            // A list sized to its rows, up to a screenful, so the caption
            // beneath it stays inside the dialog.
            let shown = rows.len().min(VISIBLE_ROWS) as f32;
            let list_height = shown * ROW_HEIGHT + (shown - 1.0) * ROW_SPACING;
            content.push(
                widget::scrollable(
                    widget::column::with_children(rows)
                        .spacing(ROW_SPACING)
                        // Every result button fills the row, so the thumb
                        // would sit on top of its background.
                        .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                )
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .id(widget::Id::new(RESULTS_ID))
                .height(Length::Fixed(list_height))
                .into(),
            );
        }
        if let Some(caption) = caption {
            content.push(design::caption(caption).into());
        }
        // Held near the top, as other editors' palettes are, so the query
        // stays put while the list grows and shrinks under it.
        super::palette_overlay(
            dialog_surface(widget::column::with_children(content).spacing(12), 620.0),
            Message::CloseQuickOpen,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_counts_are_set_apart_by_thousands() {
        assert_eq!(thousands(50_000), "50,000");
        assert_eq!(thousands(999), "999");
    }
}
