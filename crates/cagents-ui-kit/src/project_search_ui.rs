//! The inspector's search of a worktree's files: the field, what it looks
//! for and where, and the matches it found, by file.
//!
//! The keyboard stays in the field while the arrows and Page Up and Page Down
//! move through the matches, each shown in the editor beside; Enter goes to
//! the one chosen. What was found stays as it was, with the place in it, until
//! the reader searches for something else.
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use cosmic::{
    Element,
    iced::{self, Alignment, Length, keyboard, widget::text::Wrapping},
    widget,
};

use crate::{
    design::{self, space},
    editor_search::FindOptions,
    interaction::{Ends, ListScroll, ListStep, UniformRows},
    project_search::{Match, Options, Outcome, Summary},
    ui_controls::{self, FindOption, Icon, listbox},
};

/// The rows of a file or a match, closer than other lists' so more lines of
/// code are in view. They end where the pane's other rows do, so the list's
/// scrollbar stands in the room each keeps at its end.
const ROWS: UniformRows = UniformRows {
    height: 24.0,
    gap: 0.0,
    padding: 0.0,
    rail_in_padding: true,
};
/// The list before it has been drawn is taken to be this tall.
const FIRST_VIEW: f32 = 720.0;
/// What is shown of a match's line before it, so a match far along a long
/// line is still in a narrow pane.
const LEAD: usize = 24;
const LINE_NUMBER_WIDTH: f32 = 40.0;

#[derive(Debug, Clone)]
pub enum Action {
    Query(String),
    Option(FindOption, bool),
    /// Show or hide which files are searched.
    Filter,
    Only(String),
    Except(String),
    /// Whether ignored and hidden files are searched too.
    Everything(bool),
    /// Search for the same again.
    Again,
    /// The reader has stopped typing for a moment.
    Due(u64),
    Found(u64, Vec<Match>),
    Finished(u64, Result<Outcome, String>),
    Scrolled {
        offset: f32,
        view: f32,
    },
    Step(ListStep),
    /// The same with the keyboard in the list, which the field takes back:
    /// the row that has it is no longer the one chosen.
    Walk(ListStep),
    /// The match the reader stepped to is still the one chosen.
    Settled(u64),
    /// Go to the chosen match, or the first.
    Submit,
    Open(usize),
    Fold(PathBuf),
    /// Put the keyboard in the field, with its text selected or as it was.
    Field {
        select: bool,
    },
}

impl Action {
    /// Whether the editor may show a match for it.
    pub fn shows_match(&self) -> bool {
        matches!(self, Self::Settled(_) | Self::Submit | Self::Open(_))
    }
}

/// What the application does for an [`Action`].
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Answer with [`Action::Due`] once typing has paused.
    Pause(u64),
    /// Run [`State::request`], for this ticket, and stop the one before.
    Search(u64),
    /// Stop the search that is running.
    Stop,
    /// Scroll the list to this offset, and answer with [`Action::Settled`]
    /// in a moment.
    Reveal { offset: f32, settle: u64 },
    /// Scroll the list back to its start.
    Rewind,
    /// Put the keyboard in the field, with its text as it was.
    Field,
    /// Show the match without leaving the field, or go to it.
    Show { index: usize, focus: bool },
}

#[derive(Debug, Clone, Default, PartialEq)]
enum Progress {
    #[default]
    Idle,
    Searching,
    Done(Summary),
    Failed(String),
}

#[derive(Debug)]
struct File {
    path: PathBuf,
    name: String,
    folder: String,
    /// Its matches, by their place among them all.
    first: usize,
    count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    File(usize),
    Match { file: usize, index: usize },
}

/// Tells a search, or a step through one, from any other's in this window: a
/// pane whose worktree changes begins a search afresh, and what the last one
/// still had on the way is not for it.
fn next_ticket() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

/// One worktree's search.
#[derive(Debug, Default)]
pub struct State {
    query: String,
    options: Options,
    filter_open: bool,
    /// The search last asked for; an answer to an earlier one is dropped.
    ticket: u64,
    progress: Progress,
    /// The matches shown are an earlier search's, until this one finds some
    /// or ends.
    stale: bool,
    matches: Vec<Match>,
    files: Vec<File>,
    rows: Vec<Row>,
    folded: HashSet<PathBuf>,
    chosen: Option<usize>,
    /// The last step, the only one of several that shows its match.
    step: u64,
    scroll: ListScroll,
}

impl State {
    pub fn query(&self) -> &str {
        &self.query
    }

    /// What to search for, and in which files.
    pub fn request(&self) -> (&str, &Options) {
        (&self.query, &self.options)
    }

    pub fn is_searching(&self) -> bool {
        self.progress == Progress::Searching
    }

    pub fn found(&self, index: usize) -> Option<&Match> {
        self.matches.get(index)
    }

    /// Whether `text` is what the chosen match found: selected in the editor
    /// it was shown in, it is not something else to search for.
    pub fn chose(&self, text: &str) -> bool {
        self.chosen
            .and_then(|index| self.matches.get(index))
            .is_some_and(|found| {
                !text.is_empty()
                    && text.len() == found.range.len()
                    && found
                        .range
                        .start
                        .checked_sub(found.snippet_start)
                        .and_then(|start| found.snippet.get(start..))
                        .is_some_and(|shown| shown.starts_with(text) || text.starts_with(shown))
            })
    }

    /// Searches for `words` as they are, chosen or typed elsewhere.
    pub fn search_for(&mut self, words: String) -> Vec<Effect> {
        if self.query == words && !self.options.find.regex {
            return Vec::new();
        }
        self.query = words;
        self.options.find.regex = false;
        self.start()
    }

    fn start(&mut self) -> Vec<Effect> {
        self.ticket = next_ticket();
        if self.query.is_empty() {
            self.clear();
            self.progress = Progress::Idle;
            return vec![Effect::Stop];
        }
        self.stale = true;
        self.progress = Progress::Searching;
        vec![Effect::Search(self.ticket)]
    }

    /// Searches once the reader has stopped typing. What runs meanwhile is
    /// for something no longer asked, so it is stopped at once.
    fn start_soon(&mut self) -> Vec<Effect> {
        self.ticket = next_ticket();
        if self.query.is_empty() {
            return self.start();
        }
        self.stale = true;
        self.progress = Progress::Searching;
        vec![Effect::Stop, Effect::Pause(self.ticket)]
    }

    fn clear(&mut self) {
        self.matches.clear();
        self.files.clear();
        self.rows.clear();
        self.folded.clear();
        self.chosen = None;
        self.stale = false;
        self.scroll.reset();
    }

    fn take(&mut self, found: Vec<Match>) {
        if self.stale {
            self.clear();
        }
        for found in found {
            let index = self.matches.len();
            if self.files.last().is_none_or(|file| file.path != found.path) {
                self.rows.push(Row::File(self.files.len()));
                self.files.push(File {
                    name: name(&found.path),
                    folder: folder(&found.path),
                    path: found.path.clone(),
                    first: index,
                    count: 0,
                });
            }
            let file = self.files.len() - 1;
            self.files[file].count += 1;
            if !self.folded.contains(&found.path) {
                self.rows.push(Row::Match { file, index });
            }
            self.matches.push(found);
        }
    }

    fn rebuild_rows(&mut self) {
        self.rows = self
            .files
            .iter()
            .enumerate()
            .flat_map(|(file, listed)| {
                let matches = if self.folded.contains(&listed.path) {
                    0
                } else {
                    listed.count
                };
                std::iter::once(Row::File(file)).chain(
                    (listed.first..listed.first + matches)
                        .map(move |index| Row::Match { file, index }),
                )
            })
            .collect();
    }

    /// The match `step` reaches from the one chosen, passing over the files'
    /// names. From a match folded away, it goes on from its file's name.
    fn stepped(&self, step: ListStep) -> Option<usize> {
        let current = self.chosen.and_then(|chosen| {
            self.row_of(chosen).or_else(|| {
                self.rows.iter().position(|row| {
                    matches!(row, Row::File(file) if {
                        let file = &self.files[*file];
                        (file.first..file.first + file.count).contains(&chosen)
                    })
                })
            })
        });
        let row = ROWS.step_over(
            step,
            current,
            self.rows.len(),
            self.view(),
            Ends::Stop,
            |row| matches!(self.rows[row], Row::Match { .. }),
        )?;
        match self.rows[row] {
            Row::Match { index, .. } => Some(index),
            Row::File(_) => None,
        }
    }

    fn row_of(&self, index: usize) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| matches!(row, Row::Match { index: listed, .. } if *listed == index))
    }

    pub fn update(&mut self, action: Action) -> Vec<Effect> {
        match action {
            Action::Query(query) => {
                self.query = query;
                self.start_soon()
            }
            Action::Option(option, on) => {
                let find = &mut self.options.find;
                *match option {
                    FindOption::CaseSensitive => &mut find.case_sensitive,
                    FindOption::Regex => &mut find.regex,
                    FindOption::WholeWord => &mut find.whole_word,
                } = on;
                self.start()
            }
            Action::Filter => {
                self.filter_open = !self.filter_open;
                Vec::new()
            }
            Action::Only(only) => {
                self.options.only = only;
                self.start_soon()
            }
            Action::Except(except) => {
                self.options.except = except;
                self.start_soon()
            }
            Action::Everything(everything) => {
                self.options.include_ignored = everything;
                self.options.include_hidden = everything;
                self.start()
            }
            Action::Again => self.start(),
            Action::Due(ticket) => {
                if ticket != self.ticket {
                    return Vec::new();
                }
                vec![Effect::Search(ticket)]
            }
            Action::Found(ticket, found) => {
                if ticket != self.ticket {
                    return Vec::new();
                }
                // The list on screen keeps its place whatever it holds, so
                // it is told where another search's matches begin.
                let replaces = self.stale && !self.rows.is_empty();
                self.take(found);
                if replaces {
                    vec![Effect::Rewind]
                } else {
                    Vec::new()
                }
            }
            Action::Finished(ticket, result) => {
                if ticket != self.ticket {
                    return Vec::new();
                }
                self.progress = match result {
                    // Only the application stops a search, for another.
                    Ok(Outcome::Cancelled) => return Vec::new(),
                    Ok(Outcome::Complete(summary)) => Progress::Done(summary),
                    Err(error) => Progress::Failed(error),
                };
                if self.stale {
                    self.clear();
                }
                Vec::new()
            }
            Action::Scrolled { offset, view } => {
                self.scroll.reported(offset, view);
                Vec::new()
            }
            Action::Step(step) => {
                if self.stale {
                    return Vec::new();
                }
                let Some(index) = self.stepped(step) else {
                    return Vec::new();
                };
                let first = self.chosen.is_none() || step == ListStep::First;
                // At an end already, it still comes back into view.
                if self.chosen != Some(index) {
                    self.chosen = Some(index);
                    self.step = next_ticket();
                }
                let row = self.row_of(index).unwrap_or_default();
                // The first match shows the file it is in above it.
                let row = if first { row.saturating_sub(1) } else { row };
                let offset = ROWS.reveal(row, self.view(), self.rows.len(), self.scroll.current());
                self.scroll.scroll_to(offset);
                vec![Effect::Reveal {
                    offset,
                    settle: self.step,
                }]
            }
            Action::Walk(step) => {
                let mut effects = self.update(Action::Step(step));
                effects.push(Effect::Field);
                effects
            }
            Action::Settled(step) => match self.chosen {
                Some(index) if step == self.step => {
                    vec![Effect::Show {
                        index,
                        focus: false,
                    }]
                }
                _ => Vec::new(),
            },
            Action::Submit => {
                // Enter while typing searches now rather than in a moment.
                if self.stale {
                    return if self.query.is_empty() {
                        Vec::new()
                    } else {
                        self.start()
                    };
                }
                match self.chosen.or_else(|| self.stepped(ListStep::Next)) {
                    Some(index) => self.go_to(index),
                    None => self.start(),
                }
            }
            Action::Open(index) => self.go_to(index),
            Action::Fold(path) => {
                if !self.folded.remove(&path) {
                    self.folded.insert(path);
                }
                self.rebuild_rows();
                Vec::new()
            }
            // The application moves the keyboard itself.
            Action::Field { .. } => Vec::new(),
        }
    }

    fn go_to(&mut self, index: usize) -> Vec<Effect> {
        if index >= self.matches.len() {
            return Vec::new();
        }
        self.chosen = Some(index);
        self.step = next_ticket();
        vec![Effect::Show { index, focus: true }]
    }

    fn view(&self) -> f32 {
        self.scroll.view_or(FIRST_VIEW)
    }

    /// How the search stands, in a line, and whether it is a failure.
    fn status(&self) -> Option<(String, bool)> {
        let found = || {
            let more = matches!(
                self.progress,
                Progress::Done(Summary {
                    truncated: true,
                    ..
                })
            );
            let matches = self.matches.len();
            format!(
                "{}{} {} in {} {}",
                thousands(matches),
                if more { "+" } else { "" },
                if matches == 1 { "match" } else { "matches" },
                thousands(self.files.len()),
                if self.files.len() == 1 {
                    "file"
                } else {
                    "files"
                },
            )
        };
        let text = match &self.progress {
            Progress::Idle => return None,
            Progress::Failed(error) => return Some((sentence(error), true)),
            Progress::Searching if self.stale || self.matches.is_empty() => "Searching…".into(),
            Progress::Searching => format!("Searching… {}", found()),
            Progress::Done(summary) if self.matches.is_empty() => {
                nothing_found(&self.options, *summary)
            }
            Progress::Done(summary) => {
                let mut text = found();
                if summary.truncated {
                    text.push_str(". Narrow the search to see the rest.");
                }
                if let Some(large) = too_large(*summary) {
                    text.push_str(if summary.truncated { " " } else { ". " });
                    text.push_str(&large);
                    text.push_str(" not searched.");
                }
                text
            }
        };
        Some((text, false))
    }
}

/// "3 large files", or `None` when every text file was searched.
fn too_large(summary: Summary) -> Option<String> {
    match summary.too_large {
        0 => None,
        1 => Some("1 large file".into()),
        count => Some(format!("{} large files", thousands(count))),
    }
}

/// That nothing was found, and what was left out that may hold it.
fn nothing_found(options: &Options, summary: Summary) -> String {
    let mut left_out = Vec::new();
    if !(options.include_ignored && options.include_hidden) {
        left_out.push("Ignored and hidden files".to_owned());
    }
    left_out.extend(too_large(summary));
    match left_out.as_slice() {
        [] => "No matches.".into(),
        [one] => format!("No matches. {one} weren’t searched."),
        [first, rest @ ..] => {
            format!(
                "No matches. {first} and {} weren’t searched.",
                rest.join(", ")
            )
        }
    }
}

/// `error` as a sentence of its own.
fn sentence(error: &str) -> String {
    let mut characters = error.trim().trim_end_matches('.').chars();
    characters.next().map_or_else(String::new, |first| {
        first
            .to_uppercase()
            .chain(characters)
            .chain(['.'])
            .collect()
    })
}

fn thousands(count: usize) -> String {
    let digits = count.to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.char_indices() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn folder(path: &Path) -> String {
    path.parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// What a listed match's line shows before the match: its last few
/// characters, and whether the line goes on before them, where they fade in.
#[derive(Debug, PartialEq, Eq)]
struct Lead {
    text: String,
    cut: bool,
}

/// A match's line as it is listed: what comes before it, itself, and after.
fn listed(found: &Match) -> (Lead, String, String) {
    // The line may start past the snippet's own start, and the match may end
    // past its end.
    let clamp = |at: usize| {
        found
            .snippet
            .floor_char_boundary(at.saturating_sub(found.snippet_start))
    };
    let (start, end) = (clamp(found.range.start), clamp(found.range.end));
    let whole_lead = &found.snippet[..start];
    let lead = whole_lead.trim_start();
    let kept = lead
        .char_indices()
        .rev()
        .nth(LEAD - 1)
        .map_or(0, |(at, _)| at);
    let cut = kept > 0 || (found.snippet_start > 0 && whole_lead.len() == lead.len());
    // One space for a tab: an indent is not what a match is picked by.
    let plain = |text: &str| text.replace('\t', " ");
    (
        Lead {
            text: plain(&lead[kept..]),
            cut,
        },
        plain(&found.snippet[start..end]),
        plain(found.snippet[end..].trim_end()),
    )
}

/// The parts of `State`'s view the application names.
#[derive(Debug, Clone)]
pub struct View {
    /// Tells this view's controls from another pane's on the same worktree.
    pub scope: Arc<str>,
    /// The worktree, as its reader knows it.
    pub worktree: String,
    pub modal_open: bool,
    /// How tall the list may be.
    pub room: f32,
    /// The code font.
    pub font: iced::Font,
}

pub fn field_id(scope: &str) -> widget::Id {
    listbox::option_id(format!("project-search.field.{scope}"))
}

pub fn list_id(scope: &str) -> widget::Id {
    listbox::option_id(format!("project-search.list.{scope}"))
}

fn options_id(scope: &str) -> widget::Id {
    listbox::option_id(format!("project-search.options.{scope}"))
}

fn row_id(scope: &str, index: usize) -> widget::Id {
    listbox::option_id(format!("project-search.row.{scope}.{index}"))
}

impl State {
    pub fn view_in(&self, view: View) -> Element<'_, Action> {
        let enabled = !view.modal_open;
        let mut body = widget::column::with_capacity(6)
            .spacing(space::XS)
            .width(Length::Fill)
            .push(self.field(&view))
            .push(self.controls(enabled));
        if self.filter_open {
            body = body.push(self.filter(&view));
        }
        if let Some((status, failed)) = self.status() {
            let text = design::caption(status)
                .wrapping(Wrapping::WordOrGlyph)
                .width(Length::Fill)
                .class(cosmic::theme::Text::Custom(if failed {
                    design::destructive_text
                } else {
                    design::muted_text
                }));
            body = body.push(
                widget::row::with_children(vec![
                    text.into(),
                    ui_controls::icon_button(Icon::Refresh, "Search again")
                        .compact()
                        .on_press_maybe((enabled && !self.is_searching()).then_some(Action::Again))
                        .into(),
                ])
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .padding([0.0, design::list::INSET]),
            );
        }
        if !self.rows.is_empty() {
            body = body.push(self.list(view));
        }
        body.into()
    }

    fn field(&self, view: &View) -> Element<'_, Action> {
        let scope = &*view.scope;
        let mut field = ui_controls::field::search(
            format!("Search the text of files in {}", view.worktree),
            self.query.as_str(),
        )
        .id(field_id(scope))
        .width(Length::Fill)
        .combobox(
            options_id(scope),
            self.chosen.map(|index| row_id(scope, index)),
        );
        if !view.modal_open {
            field = field.on_input(Action::Query).on_submit(|_| Action::Submit);
        }
        let empty = self.query.is_empty();
        ui_controls::field::clearable_with_keys(
            field,
            &self.query,
            (!view.modal_open).then(|| Action::Query(String::new())),
            move |event| ListStep::pressed_in_field(event, empty).map(Action::Step),
        )
    }

    fn controls(&self, enabled: bool) -> Element<'_, Action> {
        let find: FindOptions = self.options.find;
        let narrowed = !self.options.only.trim().is_empty()
            || !self.options.except.trim().is_empty()
            || self.options.include_ignored;
        widget::row::with_children(vec![
            widget::container(ui_controls::find_options(
                find.case_sensitive,
                find.regex,
                find.whole_word,
                Action::Option,
            ))
            .width(Length::Fill)
            .into(),
            ui_controls::icon_button(
                Icon::Filter,
                if self.filter_open {
                    "Hide which files are searched"
                } else {
                    "Choose which files are searched"
                },
            )
            .name("Choose which files are searched")
            // Lit while it narrows the search too, so a folded filter still
            // says why a file is missing.
            .pressed(self.filter_open || narrowed)
            .on_press_maybe(enabled.then_some(Action::Filter))
            .into(),
        ])
        .align_y(Alignment::Center)
        .padding([0.0, 0.0, 0.0, design::list::INSET])
        .into()
    }

    fn filter<'a>(&'a self, view: &View) -> Element<'a, Action> {
        let enabled = !view.modal_open;
        let patterns = |label, example, value: &'a str, change: fn(String) -> Action| {
            let mut field = ui_controls::field::text(example, value)
                .id(listbox::option_id(format!(
                    "project-search.{label}.{}",
                    view.scope
                )))
                .name(label)
                .width(Length::Fill);
            if enabled {
                field = field.on_input(change).on_submit(|_| Action::Submit);
            }
            widget::row::with_children(vec![
                design::caption(label)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .width(48.0)
                    .into(),
                field.into(),
            ])
            .align_y(Alignment::Center)
            .spacing(space::XS)
            .into()
        };
        let everything = ui_controls::field::checkbox(self.options.include_ignored)
            .label("Ignored and hidden files too")
            .on_toggle_maybe(enabled.then_some(Action::Everything));
        widget::column::with_children(vec![
            patterns("Only in", "src/**, *.rs", &self.options.only, Action::Only),
            patterns(
                "Not in",
                "**/tests/**",
                &self.options.except,
                Action::Except,
            ),
            everything.into(),
        ])
        .spacing(space::XS)
        .padding([0.0, 0.0, 0.0, design::list::INSET])
        .into()
    }

    fn list(&self, view: View) -> Element<'_, Action> {
        let count = self.rows.len();
        let height = ROWS.content(count).min(view.room);
        let list_id = list_id(&view.scope);
        let options_id = options_id(&view.scope);
        // An earlier search's matches wait for this one's, and take no press
        // until then.
        let enabled = !view.modal_open && !self.stale;
        let rows = ROWS.options(
            self.scroll.offset(),
            self.view(),
            count,
            move |row| match self.rows[row] {
                Row::File(file) => self.file_row(&self.files[file], enabled),
                Row::Match { index, .. } => self.match_row(index, &view, enabled),
            },
        );
        let list = listbox::listbox(rows, options_id, "Matches");
        let list = ROWS.report_scroll(
            crate::interaction::overflow_fade_y(
                widget::scrollable(list)
                    .id(list_id)
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .width(Length::Fill)
                    .height(height),
                design::base,
            ),
            &self.scroll,
            count,
            |offset, view| Action::Scrolled { offset, view },
        );
        crate::interaction::focused_key(list, |event| {
            if let keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Escape),
                ..
            } = event
            {
                return Some(Action::Field { select: false });
            }
            ListStep::pressed(event).map(Action::Walk)
        })
    }

    fn file_row<'a>(&'a self, file: &'a File, enabled: bool) -> Element<'a, Action> {
        let folded = self.folded.contains(&file.path);
        let words = widget::row::with_children(vec![
            design::body(file.name.as_str())
                .wrapping(Wrapping::None)
                .into(),
            widget::container(
                design::caption(file.folder.as_str())
                    .wrapping(Wrapping::None)
                    .class(cosmic::theme::Text::Custom(design::muted_text)),
            )
            .width(Length::Fill)
            .clip(true)
            .into(),
            design::caption(thousands(file.count))
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center);
        let chevron = if folded {
            Icon::ChevronRight
        } else {
            Icon::ChevronDown
        };
        let content = ui_controls::leading(
            Some(
                widget::icon(chevron.handle())
                    .size(design::COMPACT_ICON_SIZE)
                    .into(),
            ),
            words,
        );
        let matches = if file.count == 1 { "match" } else { "matches" };
        ui_controls::row_button(content)
            .height(ROWS.height)
            .name(format!(
                "{}, {} {matches}, {}",
                file.path.display(),
                thousands(file.count),
                if folded { "collapsed" } else { "expanded" }
            ))
            .class(crate::sidebar::navigation_row_style(false))
            .on_press_maybe(enabled.then(|| Action::Fold(file.path.clone())))
            .into()
    }

    fn match_row<'a>(&'a self, index: usize, view: &View, enabled: bool) -> Element<'a, Action> {
        let found = &self.matches[index];
        let selected = self.chosen == Some(index);
        let (before, text, after) = listed(found);
        let name = format!("Line {}: {}{text}{after}", found.line + 1, before.text);
        let code = |text: String| {
            widget::text(text)
                .font(view.font)
                .size(design::text_description())
                .wrapping(Wrapping::None)
        };
        let content = widget::row::with_children(vec![
            code((found.line + 1).to_string())
                .width(LINE_NUMBER_WIDTH)
                .align_x(Alignment::End)
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
            widget::container(widget::row::with_children(vec![
                // A line that goes on before what it shows fades in.
                crate::ui_controls::fade_text(before.text)
                    .font(view.font)
                    .size(design::text_description())
                    .line_height(iced::widget::text::LineHeight::default())
                    .edge(crate::ui_controls::FadeEdge::Start)
                    .continues(before.cut)
                    .into(),
                widget::container(code(text))
                    .class(cosmic::theme::Container::custom(|theme| {
                        widget::container::Style {
                            background: Some(design::find_match_wash(theme).into()),
                            border: iced::border::rounded(2.0),
                            ..Default::default()
                        }
                    }))
                    .into(),
                code(after).into(),
            ]))
            .width(Length::Fill)
            .clip(true)
            .into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center);
        let button = ui_controls::row_button(content)
            .height(ROWS.height)
            .id(row_id(&view.scope, index))
            .name(name)
            .selected(selected)
            .class(crate::sidebar::navigation_row_style(selected))
            .on_press_maybe(enabled.then_some(Action::Open(index)));
        listbox::option_of(button, selected, index, self.matches.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(path: &str, line: usize) -> Match {
        Match {
            path: path.into(),
            line,
            range: 4..10,
            snippet: "let needle = 1;".into(),
            snippet_start: 0,
            to_line_end: true,
            neighbours: 0,
        }
    }

    fn searched(matches: Vec<Match>, summary: Summary) -> State {
        let mut state = State::default();
        assert_eq!(
            state.search_for("needle".into()),
            [Effect::Search(state.ticket)]
        );
        let ticket = state.ticket;
        state.update(Action::Found(ticket, matches));
        state.update(Action::Finished(ticket, Ok(Outcome::Complete(summary))));
        state
    }

    /// However many there are, the rows are as wide as the field over them.
    #[test]
    fn matches_end_where_the_field_over_them_does() {
        for count in [1, 200] {
            let state = searched(
                (0..count).map(|line| found("a.rs", line)).collect(),
                Summary::default(),
            );
            let view = state.view_in(View {
                scope: "pane".into(),
                worktree: "worktree".into(),
                modal_open: false,
                room: 200.0,
                font: iced::Font::MONOSPACE,
            });
            let bounds = ui_controls::accessibility_probe::control_bounds(view, 300.0);
            let (name, row) = bounds
                .iter()
                .find(|(name, _)| name.starts_with("a.rs, "))
                .expect("the file's row");
            assert_eq!((row.x, row.width), (0.0, 300.0), "{name}");
        }
    }

    #[test]
    fn typing_stops_the_last_search_and_its_answers_are_dropped() {
        let mut state = searched(vec![found("a.rs", 0)], Summary::default());
        let old = state.ticket;
        let effects = state.update(Action::Query("other".into()));
        assert_eq!(effects, [Effect::Stop, Effect::Pause(state.ticket)]);
        assert_eq!(state.matches.len(), 1, "the list doesn't blink empty");
        assert_eq!(state.status().unwrap().0, "Searching…");
        state.update(Action::Found(old, vec![found("late.rs", 0)]));
        state.update(Action::Finished(
            old,
            Ok(Outcome::Complete(Summary::default())),
        ));
        assert_eq!(state.matches.len(), 1);
        assert!(state.update(Action::Due(old)).is_empty());
        let ticket = state.ticket;
        assert_eq!(state.update(Action::Due(ticket)), [Effect::Search(ticket)]);
        assert_eq!(
            state.update(Action::Found(ticket, vec![found("b.rs", 3)])),
            [Effect::Rewind],
            "the list starts over with them"
        );
        assert_eq!(state.matches, [found("b.rs", 3)]);
        let more = state.update(Action::Found(ticket, vec![found("c.rs", 3)]));
        assert!(more.is_empty(), "and stays where it is as more come");
        assert_eq!(state.update(Action::Query(String::new())), [Effect::Stop]);
        assert!(state.rows.is_empty() && state.status().is_none());
    }

    #[test]
    fn words_from_elsewhere_are_not_a_pattern_and_a_shown_match_is_not_words() {
        let mut state = searched(vec![found("a.rs", 0)], Summary::default());
        assert!(!state.chose("needle"), "no match was shown yet");
        state.update(Action::Open(0));
        assert!(state.chose("needle"));
        assert!(!state.chose("needl") && !state.chose("let") && !state.chose(""));
        state.update(Action::Option(FindOption::Regex, true));
        assert_eq!(
            state.search_for("f(x)".into()),
            [Effect::Search(state.ticket)]
        );
        assert!(!state.options.find.regex);
        // Another search's answers are never taken for this one's.
        let other = State::default().search_for("f(x)".into());
        assert_ne!(other, [Effect::Search(state.ticket)]);
    }

    #[test]
    fn a_file_folded_while_its_matches_arrive_stays_folded() {
        let mut state = State::default();
        state.search_for("needle".into());
        let ticket = state.ticket;
        state.update(Action::Found(ticket, vec![found("a.rs", 0)]));
        state.update(Action::Fold("a.rs".into()));
        state.update(Action::Found(
            ticket,
            vec![found("a.rs", 9), found("b.rs", 1)],
        ));
        let shown = [Row::File(0), Row::File(1), Row::Match { file: 1, index: 2 }];
        assert_eq!(state.rows, shown);
        state.update(Action::Fold("a.rs".into()));
        assert_eq!(state.rows.len(), 5, "unfolding shows them all");
    }

    #[test]
    fn the_keyboard_steps_over_files_and_folded_matches() {
        let mut state = searched(
            vec![
                found("a.rs", 0),
                found("a.rs", 9),
                found("b.rs", 1),
                found("c.rs", 2),
            ],
            Summary::default(),
        );
        assert_eq!(state.rows.len(), 7);
        let step = |state: &mut State, by| {
            state.update(Action::Step(by));
            state.chosen.unwrap()
        };
        assert_eq!(step(&mut state, ListStep::Next), 0);
        assert_eq!(step(&mut state, ListStep::Next), 1);
        state.update(Action::Fold("b.rs".into()));
        assert_eq!(step(&mut state, ListStep::Next), 3);
        assert_eq!(
            step(&mut state, ListStep::Next),
            3,
            "the last match is the end"
        );
        assert_eq!(step(&mut state, ListStep::Previous), 1);
        state.update(Action::Fold("a.rs".into()));
        assert_eq!(step(&mut state, ListStep::Next), 3);
        // From the list, the keyboard goes back to the field, whose Enter
        // is for the match now chosen.
        let walked = state.update(Action::Walk(ListStep::Previous));
        assert_eq!(walked.last(), Some(&Effect::Field));
        state.update(Action::Step(ListStep::Next));
        // Only the last of several steps shows its match.
        let last = state.step;
        assert!(state.update(Action::Settled(0)).is_empty());
        assert_eq!(
            state.update(Action::Settled(last)),
            [Effect::Show {
                index: 3,
                focus: false
            }]
        );
        assert_eq!(
            state.update(Action::Submit),
            [Effect::Show {
                index: 3,
                focus: true
            }]
        );
    }

    #[test]
    fn the_keyboard_pages_and_goes_to_the_ends() {
        let mut state = searched(
            (0..40).map(|line| found("a.rs", line)).collect(),
            Summary::default(),
        );
        let step = |state: &mut State, by| {
            let effects = state.update(Action::Step(by));
            assert!(matches!(effects[..], [Effect::Reveal { .. }]));
            state.chosen.unwrap()
        };
        let page = ROWS.page(state.view());
        assert_eq!(step(&mut state, ListStep::First), 0);
        assert_eq!(step(&mut state, ListStep::PageDown), page);
        assert_eq!(step(&mut state, ListStep::PageUp), 0);
        assert_eq!(step(&mut state, ListStep::Last), 39);
        assert_eq!(step(&mut state, ListStep::PageDown), 39, "it doesn't wrap");
        assert_eq!(step(&mut state, ListStep::First), 0);
        assert_eq!(state.scroll.current(), 0.0, "with its file in view");
    }

    #[test]
    fn what_was_not_searched_is_said() {
        let large = Summary {
            skipped: 5,
            too_large: 3,
            ..Summary::default()
        };
        let status = |state: &State| state.status().unwrap().0;
        assert_eq!(
            status(&searched(vec![found("a.rs", 0)], large)),
            "1 match in 1 file. 3 large files not searched."
        );
        assert_eq!(
            status(&searched(vec![found("a.rs", 0)], Summary::default())),
            "1 match in 1 file"
        );
        assert_eq!(
            status(&searched(Vec::new(), large)),
            "No matches. Ignored and hidden files and 3 large files weren’t searched."
        );
        let mut everything = searched(Vec::new(), Summary::default());
        everything.options.include_hidden = true;
        everything.options.include_ignored = true;
        assert_eq!(status(&everything), "No matches.");
        let more = Summary {
            truncated: true,
            ..Summary::default()
        };
        assert_eq!(
            status(&searched(vec![found("a.rs", 0); 2_000], more)),
            "2,000+ matches in 1 file. Narrow the search to see the rest."
        );
    }

    #[test]
    fn a_match_far_along_its_line_is_still_shown() {
        let line = format!("\t\tlet long = {}needle;", "x".repeat(60));
        let start = line.find("needle").unwrap();
        let (before, text, after) = listed(&Match {
            path: "a.rs".into(),
            line: 0,
            range: start..start + 6,
            snippet: line,
            snippet_start: 0,
            to_line_end: true,
            neighbours: 0,
        });
        assert_eq!(
            before,
            Lead {
                text: "x".repeat(LEAD),
                cut: true
            }
        );
        assert_eq!((text.as_str(), after.as_str()), ("needle", ";"));
        let near = listed(&Match {
            path: "a.rs".into(),
            line: 0,
            range: 2..8,
            snippet: "\t\tneedle(\t)".into(),
            snippet_start: 0,
            to_line_end: true,
            neighbours: 0,
        });
        let lead = |text: &str, cut| Lead {
            text: text.into(),
            cut,
        };
        assert_eq!(near, (lead("", false), "needle".into(), "( )".into()));
        // A match longer than the snippet, or one part-way through a line.
        let cut = listed(&Match {
            path: "a.rs".into(),
            line: 0,
            range: 90..400,
            snippet: "é needle".into(),
            snippet_start: 87,
            to_line_end: true,
            neighbours: 0,
        });
        assert_eq!(cut, (lead("é ", true), "needle".into(), String::new()));
    }

    #[test]
    fn escape_in_project_search_field_clears_when_non_empty_and_propagates_when_empty() {
        use cosmic::iced::advanced::{
            clipboard,
            widget::{Operation, operation},
        };
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Rectangle, Size, mouse};

        #[derive(Debug, Clone)]
        enum Out {
            Search(Action),
            Outer,
        }

        #[derive(Default)]
        struct Focused(Option<widget::Id>);
        impl Operation for Focused {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                _: Rectangle,
                state: &mut dyn operation::Focusable,
            ) {
                if state.is_focused() {
                    self.0 = id.cloned();
                }
            }
        }

        let key = |named: keyboard::key::Named| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(named),
                modified_key: keyboard::Key::Named(named),
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            })
        };
        let escape = key(keyboard::key::Named::Escape);
        let down = key(keyboard::key::Named::ArrowDown);
        fn view(modal_open: bool) -> View {
            View {
                scope: "pane".into(),
                worktree: "main".into(),
                modal_open,
                room: 400.0,
                font: iced::Font::MONOSPACE,
            }
        }
        fn wrap(state: &State, modal_open: bool) -> Element<'_, Out> {
            crate::interaction::focused_unclaimed_key(
                state.view_in(view(modal_open)).map(Out::Search),
                |event| crate::ui_controls::is_escape(event).then_some(Out::Outer),
            )
        }
        let size = Size::new(320.0, 500.0);
        let id = field_id("pane");
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();

        // Non-empty query: ArrowDown still steps the list, Escape clears and
        // keeps focus in the field.
        let mut state = searched(vec![found("a.rs", 0)], Summary::default());
        let cache = {
            let mut ui =
                UserInterface::build(wrap(&state, false), size, Cache::new(), &mut renderer);
            ui.operate(
                &renderer,
                &mut operation::focusable::focus::<()>(id.clone()),
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                std::slice::from_ref(&down),
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert!(
                matches!(
                    messages.as_slice(),
                    [Out::Search(Action::Step(ListStep::Next))]
                ),
                "{messages:?}"
            );

            messages.clear();
            let _ = ui.update(
                std::slice::from_ref(&escape),
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert!(
                matches!(
                    messages.as_slice(),
                    [Out::Search(Action::Query(query))] if query.is_empty()
                ),
                "{messages:?}"
            );
            let mut focused = Focused::default();
            ui.operate(&renderer, &mut focused);
            assert_eq!(focused.0, Some(id.clone()));
            ui.into_cache()
        };

        // Once cleared, Escape propagates to the surrounding panel.
        state.update(Action::Query(String::new()));
        {
            let mut ui = UserInterface::build(wrap(&state, false), size, cache, &mut renderer);
            let mut messages = Vec::new();
            let _ = ui.update(
                std::slice::from_ref(&escape),
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert!(matches!(messages.as_slice(), [Out::Outer]), "{messages:?}");
        }

        // Under a modal, a non-empty field stands down and leaves Escape alone.
        let non_empty = searched(vec![found("a.rs", 0)], Summary::default());
        {
            let mut ui =
                UserInterface::build(wrap(&non_empty, true), size, Cache::new(), &mut renderer);
            ui.operate(&renderer, &mut operation::focusable::focus::<()>(id));
            let mut messages = Vec::new();
            let _ = ui.update(
                std::slice::from_ref(&escape),
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert!(matches!(messages.as_slice(), [Out::Outer]), "{messages:?}");
        }
    }
}
