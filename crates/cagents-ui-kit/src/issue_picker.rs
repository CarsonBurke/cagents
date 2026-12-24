//! Chooses some of a repository's open issues: search and tick them, or paste
//! a list of them.
//!
//! The issues arrive a page at a time and can be ticked as they do. One that
//! an open pull request would close is somebody's already: its row says whose
//! and can't be ticked. The surface that opened the picker reads the pages and
//! takes what is chosen, as the [`Effect`]s ask it to.
mod references;

use std::{borrow::Cow, collections::HashMap};

use cosmic::{
    Element,
    iced::{Alignment, Length, Padding},
    widget,
};

use crate::{
    chat::attached_issues::{Attached, Issue, address},
    design::{self, list, space},
    github::{GitHubRepoKey, LinkedPullRequest, OpenIssuePage},
    interaction::{self, KeyChord},
    ui_controls::{
        self, field,
        listbox::{listbox, option_id, walked_option_of},
    },
};
use references::{lists_issues, references};

/// How many issues a sentence about a paste names.
const NAMED: usize = 5;

/// The width a surface gives the picker: a title's worth, and its number.
pub const WIDTH: f32 = 460.0;

#[derive(Clone, Debug)]
pub enum Action {
    Search(String),
    /// A letter typed while the keyboard is on a row.
    Type(String),
    /// A list of issues, as it was copied.
    Paste(String),
    /// Ticks an issue, or unticks it.
    Toggle(u64),
    /// Enter in the search.
    Submit,
    Attach,
    Retry,
}

/// What the surface does next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// The keyboard goes to the search, after what is typed there.
    Search,
    /// Read the page of issues at this cursor.
    Read(Option<String>),
    /// These are chosen; the picker is done.
    Attach(Attached),
}

struct Row {
    issue: Issue,
    labels: Vec<String>,
    /// Who has it, when somebody does.
    taken: Option<String>,
    /// Its number and title, in lower case, and its labels.
    words: String,
    label_words: String,
}

impl Row {
    fn new(issue: Issue, labels: Vec<String>, taken: Option<String>) -> Self {
        Self {
            words: format!("#{} {}", issue.number, issue.title).to_lowercase(),
            label_words: labels.join("\n").to_lowercase(),
            issue,
            labels,
            taken,
        }
    }
}

enum Reading {
    Page,
    Done,
    /// The page at `cursor` couldn't be read, and why.
    Failed {
        cursor: Option<String>,
        reason: String,
    },
}

pub struct State {
    repository: GitHubRepoKey,
    /// Names the picker's controls among those of others.
    scope: String,
    rows: Vec<Row>,
    /// Where each issue is in `rows`.
    places: HashMap<u64, usize>,
    /// The issues ticked, in the order they were.
    ticked: Vec<u64>,
    /// The issues listed first: those ticked before the picker opened, and
    /// those a paste ticked. One ticked by hand stays where it is.
    first: Vec<u64>,
    query: String,
    /// The rows the search finds, in the order they are listed.
    shown: Vec<usize>,
    /// Counts what starts the list from its top again.
    listed: u64,
    /// Pasted issues that aren't among those read so far.
    wanted: Vec<u64>,
    /// Pasted issues that can't be chosen: of another repository, or taken.
    elsewhere: Vec<String>,
    held: Vec<u64>,
    reading: Reading,
}

impl State {
    /// A picker of `repository`'s issues with those in `attached` ticked. It
    /// waits for the first page, which [`Effect::Read`]`(None)` is.
    pub fn new(repository: GitHubRepoKey, scope: String, attached: Option<&Attached>) -> Self {
        let mut state = Self {
            repository,
            scope,
            rows: Vec::new(),
            places: HashMap::new(),
            ticked: Vec::new(),
            first: Vec::new(),
            query: String::new(),
            shown: Vec::new(),
            listed: 0,
            wanted: Vec::new(),
            elsewhere: Vec::new(),
            held: Vec::new(),
            reading: Reading::Page,
        };
        for issue in attached.into_iter().flat_map(|attached| &attached.issues) {
            state.put(Row::new(issue.clone(), Vec::new(), None));
            state.ticked.push(issue.number);
        }
        state.first.clone_from(&state.ticked);
        state.find();
        state
    }

    pub fn repository(&self) -> &GitHubRepoKey {
        &self.repository
    }

    /// The search field, for the keyboard to start in.
    pub fn search_id(&self) -> widget::Id {
        self.id("search")
    }

    fn id(&self, part: &str) -> widget::Id {
        option_id(format!("{}-{part}", self.scope))
    }

    fn put(&mut self, row: Row) {
        match self.places.get(&row.issue.number) {
            Some(place) => self.rows[*place] = row,
            None => {
                self.places.insert(row.issue.number, self.rows.len());
                self.rows.push(row);
            }
        }
    }

    fn row(&self, number: u64) -> Option<&Row> {
        self.places.get(&number).map(|place| &self.rows[*place])
    }

    /// Lists a page of issues. `holder` names whoever works on a pull request,
    /// where this window knows better than GitHub.
    pub fn add(
        &mut self,
        page: OpenIssuePage,
        holder: impl Fn(&LinkedPullRequest) -> Option<String>,
    ) -> Option<Effect> {
        let repository = name(&self.repository);
        for issue in page.issues {
            let taken = issue.taken_by.as_ref().map(|linked| {
                let number = linked.number;
                match holder(linked) {
                    Some(chat) => format!("“{chat}” has it in #{number}"),
                    None => match &linked.author {
                        Some(author) => format!("{author} has it in #{number}"),
                        None => format!("Taken by #{number}"),
                    },
                }
            });
            let found = Issue {
                number: issue.number,
                // Of the name the list goes by, which a rename may have left
                // behind; GitHub leads on from there.
                url: address(&repository, issue.number),
                title: issue.title,
            };
            self.put(Row::new(found, issue.labels, taken));
        }
        for number in std::mem::take(&mut self.wanted) {
            self.choose(number);
        }
        self.reading = if page.next_cursor.is_some() {
            Reading::Page
        } else {
            Reading::Done
        };
        self.find();
        page.next_cursor.map(|cursor| Effect::Read(Some(cursor)))
    }

    /// Says that the page at `cursor` couldn't be read.
    pub fn fail(&mut self, cursor: Option<String>, reason: String) {
        self.reading = Reading::Failed { cursor, reason };
    }

    /// Ticks a pasted issue, or notes why it can't be.
    fn choose(&mut self, number: u64) {
        if self.ticked.contains(&number) {
            return;
        }
        match self.row(number).map(|row| row.taken.is_some()) {
            None => self.wanted.push(number),
            Some(true) => self.held.push(number),
            Some(false) => {
                self.ticked.push(number);
                self.first.retain(|first| *first != number);
                self.first.push(number);
            }
        }
    }

    fn paste(&mut self, text: &str) {
        let here = format!("{}/{}", self.repository.owner, self.repository.name);
        self.wanted.clear();
        self.elsewhere.clear();
        self.held.clear();
        for found in references(text) {
            match found.repository {
                Some(other) if !other.eq_ignore_ascii_case(&here) => {
                    self.elsewhere.push(format!("{other}#{}", found.number));
                }
                _ => self.choose(found.number),
            }
        }
        // The whole list again, what was pasted before the rest.
        self.query.clear();
        self.restart();
    }

    fn toggle(&mut self, number: u64) {
        if let Some(place) = self.ticked.iter().position(|ticked| *ticked == number) {
            self.ticked.remove(place);
        } else if self.row(number).is_some_and(|row| row.taken.is_none()) {
            self.ticked.push(number);
        }
    }

    /// The words searched for, as titles are compared.
    fn search(&self) -> Vec<String> {
        self.query
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }

    fn find(&mut self) {
        let words = self.search();
        let finds = |row: &Row| {
            words.iter().all(|word| {
                row.words.contains(word.as_str()) || row.label_words.contains(word.as_str())
            })
        };
        let first = self
            .first
            .iter()
            .filter_map(|number| self.places.get(number));
        let mut listed = vec![false; self.rows.len()];
        let mut shown = Vec::new();
        for place in first.copied().chain(0..self.rows.len()) {
            if !std::mem::replace(&mut listed[place], true) && finds(&self.rows[place]) {
                shown.push(place);
            }
        }
        self.shown = shown;
    }

    fn restart(&mut self) {
        self.listed = self.listed.wrapping_add(1);
        self.find();
    }

    fn can_toggle(&self, row: &Row) -> bool {
        row.taken.is_none() || self.ticked.contains(&row.issue.number)
    }

    /// Where the first row that can be pressed is among those shown.
    fn stop(&self) -> Option<usize> {
        self.shown
            .iter()
            .position(|place| self.can_toggle(&self.rows[*place]))
    }

    /// Whether what is ticked is all that was asked for: a paste may still
    /// name issues on the pages being read.
    fn can_attach(&self) -> bool {
        !self.ticked.is_empty()
            && (self.wanted.is_empty() || !matches!(self.reading, Reading::Page))
    }

    fn chosen(&self) -> Option<Effect> {
        self.can_attach().then(|| {
            Effect::Attach(Attached {
                repository: name(&self.repository),
                issues: self
                    .ticked
                    .iter()
                    .filter_map(|number| Some(self.row(*number)?.issue.clone()))
                    .collect(),
            })
        })
    }

    pub fn update(&mut self, action: Action) -> Option<Effect> {
        match action {
            Action::Search(query) => {
                self.query = query;
                self.restart();
                None
            }
            Action::Type(text) => {
                self.query.push_str(&text);
                self.restart();
                Some(Effect::Search)
            }
            Action::Paste(text) => {
                self.paste(&text);
                None
            }
            Action::Toggle(number) => {
                self.toggle(number);
                // A row the pointer pressed leaves the keyboard where typing
                // goes on searching.
                interaction::pointer_pressed_last().then_some(Effect::Search)
            }
            Action::Submit if self.query.trim().is_empty() => self.chosen(),
            Action::Submit => {
                if lists_issues(&self.query) {
                    let list = std::mem::take(&mut self.query);
                    self.paste(&list);
                } else if let Some(row) = self.stop().map(|row| &self.rows[self.shown[row]]) {
                    let number = row.issue.number;
                    self.toggle(number);
                    self.query.clear();
                    self.restart();
                }
                None
            }
            Action::Attach => self.chosen(),
            Action::Retry => match std::mem::replace(&mut self.reading, Reading::Page) {
                Reading::Failed { cursor, .. } => Some(Effect::Read(cursor)),
                reading => {
                    self.reading = reading;
                    None
                }
            },
        }
    }

    /// What of a paste would not be attached now, in a sentence each. While
    /// pages are being read, what is on none so far may still turn up.
    fn left_out(&self) -> Vec<String> {
        let numbered = |issues: &[u64]| -> Vec<String> {
            issues.iter().map(|number| format!("#{number}")).collect()
        };
        let mut missing = self.elsewhere.clone();
        let mut unread = Vec::new();
        match self.reading {
            Reading::Page => {}
            Reading::Done => missing.extend(numbered(&self.wanted)),
            Reading::Failed { .. } => unread = numbered(&self.wanted),
        }
        [
            ("Not open here", missing),
            ("Already taken", numbered(&self.held)),
            ("Couldn't read", unread),
        ]
        .into_iter()
        .filter(|(_, issues)| !issues.is_empty())
        .map(|(why, issues): (_, Vec<String>)| {
            let named = issues[..issues.len().min(NAMED)].join(", ");
            match issues.len().saturating_sub(NAMED) {
                0 => format!("{why}: {named}"),
                more => format!("{why}: {named} and {more} more"),
            }
        })
        .collect()
    }

    pub fn view(&self) -> Element<'_, Action> {
        let searching = !self.query.trim().is_empty();
        let answer = searching
            .then(|| self.stop())
            .flatten()
            .map(|row| self.row_id(self.rows[self.shown[row]].issue.number));
        let search = field::search("Search issues, or paste a list", self.query.as_str())
            .id(self.search_id())
            .width(Length::Fill)
            .on_input(Action::Search)
            .on_submit(|_| Action::Submit)
            .take_pastes(lists_issues, Action::Paste)
            .combobox(self.id("options"), answer);
        let mut content = vec![interaction::keyboard_list_entry(search)];
        content.extend(self.left_out().into_iter().map(said));
        content.push(if self.shown.is_empty() {
            self.nothing(searching)
        } else {
            self.list(searching)
        });
        if let Reading::Failed { reason, .. } = &self.reading {
            content.push(said(format!("Couldn't read the issues. {reason}")));
        }
        content.push(self.foot());
        interaction::keyboard_list(
            widget::column::with_children(content).spacing(space::XS),
            true,
        )
    }

    fn nothing(&self, searching: bool) -> Element<'_, Action> {
        match self.reading {
            Reading::Failed { .. } => widget::Space::new().into(),
            Reading::Page => said("Reading issues…"),
            Reading::Done if searching => said(format!("No issue matches “{}”", self.query.trim())),
            Reading::Done => said("No open issues"),
        }
    }

    /// What is chosen, and the pages still on their way.
    fn foot(&self) -> Element<'_, Action> {
        let mut parts: Vec<Element<'_, Action>> = Vec::new();
        match self.reading {
            Reading::Page => parts.push(ui_controls::labelled(
                ui_controls::activity_spinner(
                    f32::from(design::LEADING_ICON_SIZE),
                    design::accent_color,
                ),
                "Reading issues",
            )),
            Reading::Failed { .. } => parts.push(
                ui_controls::button::secondary("Try again")
                    .on_press(Action::Retry)
                    .into(),
            ),
            Reading::Done => {}
        }
        parts.push(widget::Space::new().width(Length::Fill).into());
        let attach = match self.ticked.len() {
            0 => "Attach issues".to_owned(),
            1 => "Attach 1 issue".to_owned(),
            count => format!("Attach {count} issues"),
        };
        parts.push(
            ui_controls::button::primary(attach)
                .on_press_maybe(self.can_attach().then_some(Action::Attach))
                .into(),
        );
        interaction::space_presses(
            widget::row::with_children(parts)
                .spacing(space::S)
                .align_y(Alignment::Center),
        )
    }

    fn row_id(&self, number: u64) -> widget::Id {
        self.id(&number.to_string())
    }

    fn list(&self, searching: bool) -> Element<'_, Action> {
        let words = self.search();
        let stop = self.stop();
        let number = |row: usize| self.rows[self.shown[row]].issue.number;
        let keys = (0..self.shown.len()).map(number).collect();
        // Only the rows near view are built, so each says where it is among
        // them all. Tab stops on the first and goes on to what is below.
        let rows = ui_controls::culled_column(keys, move |index| {
            let row = &self.rows[self.shown[index]];
            let first = stop == Some(index);
            walked_option_of(
                self.option(row, &words, searching && first),
                self.ticked.contains(&row.issue.number),
                first,
                index,
                self.shown.len(),
            )
        })
        .estimate(design::ROW_HEIGHT)
        .keep_built(stop.map(number))
        .restart_on(self.listed);
        let rows = interaction::type_to_search(
            interaction::space_presses(listbox(
                ui_controls::pointer_moves_focus(rows),
                self.id("options"),
                "Issues",
            )),
            Action::Type,
        );
        widget::container(interaction::reveal_focus(interaction::overflow_fade_y(
            ui_controls::keep_in_place(
                widget::scrollable(
                    widget::container(rows).padding(design::with_vertical_rail(Padding::ZERO)),
                )
                .direction(cosmic::iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .height(Length::Shrink),
            ),
            design::component_base,
        )))
        .max_height(design::MODEL_POPUP_CEILING)
        .into()
    }

    /// An issue's row. `enter` marks the one Enter in the search ticks.
    fn option<'a>(&'a self, row: &'a Row, words: &[String], enter: bool) -> Element<'a, Action> {
        let Issue { number, title, .. } = &row.issue;
        let pressed = self.can_toggle(row).then_some(Action::Toggle(*number));
        // A row that can't be ticked has no box to tick.
        let mark: Element<'_, Action> = if pressed.is_some() {
            ui_controls::decorative(field::checkbox(self.ticked.contains(number)).mark())
        } else {
            widget::Space::new().into()
        };
        let mut option = ui_controls::list_row(None, title.as_str())
            .icon_element(mark)
            .name(format!("#{number} {title}"))
            .id(self.row_id(*number))
            .menu();
        if enter {
            option = option.trailing(interaction::key_caps(&KeyChord::new("Enter")));
        }
        // Its labels, where they are why the search found it.
        let by_label: Option<Cow<'a, str>> = words
            .iter()
            .any(|word| !row.words.contains(word.as_str()))
            .then(|| Cow::Owned(row.labels.join(", ")));
        if let Some(caption) = row.taken.as_deref().map(Cow::Borrowed).or(by_label) {
            option = option.description(caption.clone()).caption(caption);
        }
        let pressable = pressed.is_some();
        let option = option
            .trailing(ui_controls::decorative(
                design::caption(format!("#{number}"))
                    .class(cosmic::theme::Text::Custom(design::muted_text)),
            ))
            .on_press_maybe(pressed);
        if pressable {
            interaction::keyboard_list_row(option)
        } else {
            option.into()
        }
    }
}

/// A line about the list, on the search field's text column.
fn said<'a>(words: impl Into<Cow<'a, str>> + 'a) -> Element<'a, Action> {
    widget::container(design::caption(words).class(cosmic::theme::Text::Custom(design::muted_text)))
        .padding([space::XS, list::label_offset()])
        .into()
}

/// `owner/name`, as GitHub writes a repository, after its host unless that is
/// github.com.
pub fn name(repository: &GitHubRepoKey) -> String {
    let named = repository.gh_selector();
    match named.strip_prefix("github.com/") {
        Some(name) => name.to_owned(),
        None => named,
    }
}

#[cfg(test)]
mod tests;
