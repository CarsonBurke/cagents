//! What someone wrote on GitHub about their work, such as a pull request's
//! description, read by its sections.
//!
//! Long descriptions are skimmed before they are read. How one opens is drawn
//! whole, and every section after that as one line, its heading and the first
//! sentence under it, which opens in place. One without headings is drawn as
//! it is.

mod arrange;
mod links;
mod pictures;
mod read;
mod view;

pub use pictures::{MAX_BYTES as MAX_PICTURE_BYTES, Reader as PictureReader, Unread};

use crate::{
    code_fence::Fences, github::GitHubRepoKey, settings::SyntaxTheme, table_layout::Measure,
};
use cosmic::{
    iced,
    widget::markdown::{Item, Uri},
};
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

/// A document as it is read, its parts naming their items by where they are
/// in `items`.
#[derive(Debug, Default)]
struct Document {
    items: Vec<Item>,
    outline: Outline,
}

#[derive(Debug, Default)]
struct Outline {
    /// The heading the opening stood under, where it says more than that a
    /// description follows.
    label: Option<String>,
    opening: Range<usize>,
    sections: Vec<Section>,
    /// What the document's tables hold, by the address of their columns,
    /// which stay where they are for as long as the items live.
    tables: HashMap<usize, Table>,
    /// Whether the text says something this leaves out.
    leaves_out: bool,
}

impl Outline {
    fn is_empty(&self) -> bool {
        self.opening.is_empty() && self.sections.is_empty()
    }
}

#[derive(Debug)]
struct Section {
    label: String,
    /// What it says first, shown while it is folded.
    line: String,
    /// Whether `line` is all of it.
    whole: bool,
    items: Range<usize>,
}

#[derive(Debug)]
struct Table {
    measures: Box<[Measure]>,
    /// Whether any of its columns is named.
    headed: bool,
}

impl Document {
    fn read(text: &str, repository: Option<&GitHubRepoKey>) -> Self {
        arrange::arrange(read::read(text, repository))
    }
}

/// A document being read or shown, and which of its parts are open.
pub struct Article {
    theme: SyntaxTheme,
    /// The text it shows, or will once that is read, and the repository the
    /// text is about.
    source: Option<(Arc<str>, Option<GitHubRepoKey>)>,
    /// The reading under way, which stops with it.
    reading: Option<(u64, iced::task::Handle)>,
    items: Arc<[Item]>,
    outline: Outline,
    fences: Fences,
    pictures: pictures::Pictures,
    /// Whether sections start open.
    open: bool,
    /// The sections opened or folded by hand, by where they are, against how
    /// the rest are.
    turned: HashSet<usize>,
}

#[derive(Clone, Debug)]
pub enum Action {
    /// A text was read, away from the interface's thread.
    Read(Reading),
    /// Opens the section there if it is folded, and folds it if it is open.
    Turn(usize),
    Open(Uri),
    /// The picture at this address was read, or why it wasn't.
    Pictured {
        url: Uri,
        number: u64,
        picture: Result<iced::widget::image::Handle, Unread>,
    },
    /// Reads the picture at this address again.
    Reread(Uri),
}

impl Action {
    /// Whether this only brings what was already asked for.
    pub fn is_completion(&self) -> bool {
        matches!(self, Self::Read(_) | Self::Pictured { .. })
    }
}

#[derive(Clone, Debug)]
pub struct Reading {
    number: u64,
    /// Taken by whichever article asked for it.
    document: Arc<Mutex<Option<Document>>>,
}

impl Article {
    /// An article with nothing to show yet, whose sections start `open` or
    /// else folded, and whose code is highlighted in `theme`.
    pub fn new(theme: SyntaxTheme, open: bool) -> Self {
        Self {
            theme,
            source: None,
            reading: None,
            items: Arc::from([]),
            outline: Outline::default(),
            fences: Fences::default(),
            pictures: pictures::Pictures::default(),
            open,
            turned: HashSet::new(),
        }
    }

    /// Shows `text`, written about `repository`. What was shown before stays
    /// until it has been read.
    pub fn show(&mut self, text: &str, repository: Option<&GitHubRepoKey>) -> iced::Task<Action> {
        static READINGS: AtomicU64 = AtomicU64::new(0);

        if self
            .source
            .as_ref()
            .is_some_and(|(shown, about)| **shown == *text && about.as_ref() == repository)
        {
            return iced::Task::none();
        }
        let text: Arc<str> = text.into();
        self.source = Some((text.clone(), repository.cloned()));
        let number = READINGS.fetch_add(1, Ordering::Relaxed);
        let repository = repository.cloned();
        let (task, handle) = iced::Task::perform(
            async move {
                let written = text.clone();
                let document = tokio::task::spawn_blocking(move || {
                    Document::read(&written, repository.as_ref())
                })
                .await
                // Whatever is wrong with the text, it can be read as written.
                .unwrap_or_else(|_| arrange::arrange(read::unread(&text)));
                Action::Read(Reading {
                    number,
                    document: Arc::new(Mutex::new(Some(document))),
                })
            },
            |action| action,
        )
        .abortable();
        self.reading = Some((number, handle.abort_on_drop()));
        task
    }

    /// Carries out `action`, and returns the link it opens, if it does.
    #[must_use = "a link is for the caller to open"]
    pub fn update(&mut self, action: Action) -> Option<Uri> {
        match action {
            Action::Read(reading) => {
                if self
                    .reading
                    .as_ref()
                    .is_some_and(|(number, _)| *number == reading.number)
                {
                    self.reading = None;
                    let document = reading
                        .document
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    if let Some(document) = document {
                        self.adopt(document);
                    }
                }
                None
            }
            Action::Turn(section) => {
                if !self.turned.remove(&section) {
                    self.turned.insert(section);
                }
                None
            }
            Action::Open(uri) => Some(uri),
            Action::Pictured {
                url,
                number,
                picture,
            } => {
                self.pictures.answer(&url, number, picture);
                None
            }
            Action::Reread(url) => {
                self.pictures.forget(&url);
                None
            }
        }
    }

    /// Forgets the text, so that it is not shown as another's.
    pub fn clear(&mut self) {
        *self = Self::new(self.theme, self.open);
    }

    fn adopt(&mut self, document: Document) {
        // An edited description keeps the sections that were opened open.
        let turned: HashSet<&str> = self
            .turned
            .iter()
            .filter_map(|&index| self.outline.sections.get(index))
            .map(|section| section.label.as_str())
            .collect();
        self.turned = document
            .outline
            .sections
            .iter()
            .enumerate()
            .filter(|(_, section)| turned.contains(section.label.as_str()))
            .map(|(index, _)| index)
            .collect();
        self.items = document.items.into();
        self.pictures.keep(&self.items);
        self.outline = document.outline;
        self.fences.sync(self.theme, [&self.items]);
    }

    /// Highlights code in `theme` from now on.
    pub fn restyle(&mut self, theme: SyntaxTheme) {
        if self.theme != theme {
            self.theme = theme;
            self.fences.sync(theme, [&self.items]);
        }
    }

    /// Whether the text says nothing.
    pub fn is_blank(&self) -> bool {
        self.source.is_some() && self.reading.is_none() && self.outline.is_empty()
    }

    /// Whether any section can be opened.
    pub fn has_folds(&self) -> bool {
        self.outline.sections.iter().any(|section| !section.whole)
    }

    /// Whether every section is open.
    pub fn is_open(&self) -> bool {
        self.outline
            .sections
            .iter()
            .enumerate()
            .all(|(index, section)| section.whole || self.shows(index))
    }

    /// Opens every section, or folds them, here and in texts shown later.
    pub fn set_open(&mut self, open: bool) {
        self.open = open;
        self.turned.clear();
    }

    /// Whether the text says something in HTML, which is not shown.
    pub fn leaves_out(&self) -> bool {
        self.outline.leaves_out
    }

    /// Whether the section at `index` is open.
    fn shows(&self, index: usize) -> bool {
        self.open != self.turned.contains(&index)
    }

    /// Shows `text` at once, for tests that look at the result.
    #[cfg(any(test, feature = "test-support"))]
    pub fn show_now(&mut self, text: &str, repository: Option<&GitHubRepoKey>) {
        self.source = Some((text.into(), repository.cloned()));
        self.reading = None;
        self.adopt(Document::read(text, repository));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn repository() -> GitHubRepoKey {
        GitHubRepoKey {
            host: "github.com".into(),
            port: None,
            owner: "octo-org".into(),
            name: "fixture-app".into(),
        }
    }

    const LONG: &str = "\
Opens it.

## Testing

Ran it. Twice.

## Risks

None.

## Rollout

- one
- two
";

    fn article(open: bool) -> Article {
        let mut article = Article::new(SyntaxTheme::default(), open);
        article.show_now(LONG, None);
        article
    }

    fn open_sections(article: &Article) -> Vec<&str> {
        article
            .outline
            .sections
            .iter()
            .enumerate()
            .filter(|(index, _)| article.shows(*index))
            .map(|(_, section)| section.label.as_str())
            .collect()
    }

    fn turn(article: &mut Article, label: &str) {
        let index = article
            .outline
            .sections
            .iter()
            .position(|section| section.label == label)
            .expect("the section");
        assert_eq!(article.update(Action::Turn(index)), None);
    }

    #[test]
    fn one_press_opens_every_section_and_the_next_folds_them() {
        let mut article = article(false);
        assert!(article.has_folds() && !article.is_open());
        turn(&mut article, "Testing");
        assert_eq!(open_sections(&article), ["Testing"]);
        article.set_open(true);
        assert_eq!(open_sections(&article), ["Testing", "Risks", "Rollout"]);
        assert!(article.is_open());
        turn(&mut article, "Rollout");
        assert!(!article.is_open(), "one was folded by hand");
        article.set_open(false);
        assert!(open_sections(&article).is_empty());
    }

    #[test]
    fn a_section_with_nothing_more_to_show_does_not_count_as_folded() {
        let mut article = article(false);
        turn(&mut article, "Testing");
        turn(&mut article, "Rollout");
        assert!(article.is_open(), "the rest is on the page already");
        article.show_now("Opens it.\n\n## Risks\n\nNone.", None);
        assert!(!article.has_folds());
    }

    #[test]
    fn an_edited_text_keeps_the_sections_that_were_opened_open() {
        let mut article = article(false);
        turn(&mut article, "Rollout");
        article.show_now(
            &format!("{LONG}\n## Rollback\n\nRevert it. Then wait."),
            None,
        );
        assert_eq!(open_sections(&article), ["Rollout"]);
        article.show_now(&LONG.replace("## Testing", "## Tests"), None);
        assert_eq!(open_sections(&article), ["Rollout"], "wherever it moved to");
    }

    #[tokio::test]
    async fn a_text_is_read_once_and_shown_when_the_latest_one_is() {
        use iced::futures::StreamExt;

        async fn finish(task: iced::Task<Action>) -> Option<Action> {
            let mut actions = iced::runtime::task::into_stream(task)?;
            while let Some(action) = actions.next().await {
                if let iced::runtime::Action::Output(action) = action {
                    return Some(action);
                }
            }
            None
        }

        let mut article = Article::new(SyntaxTheme::default(), false);
        let first = article.show("# One\n\nFirst.", Some(&repository()));
        assert!(!article.is_blank(), "it isn't known yet");
        assert!(
            finish(article.show("# One\n\nFirst.", Some(&repository())))
                .await
                .is_none(),
            "the same text is being read"
        );
        let first = finish(first).await.expect("the first text");
        let second = article.show("Second.", Some(&repository()));
        assert_eq!(article.update(first), None);
        assert!(article.items.is_empty(), "an older text came late");
        let second = finish(second).await.expect("the second text");
        assert_eq!(article.update(second.clone()), None);
        assert_eq!(article.items.len(), 1);
        assert_eq!(article.update(second), None);
        assert_eq!(article.items.len(), 1, "a reading is taken once");

        let blank = article.show("<!-- What does it do? -->", Some(&repository()));
        assert!(!article.is_blank(), "the last one shows until then");
        let blank = finish(blank).await.expect("the empty text");
        assert_eq!(article.update(blank), None);
        assert!(article.is_blank());

        let late = article.show("Third.", Some(&repository()));
        let late = finish(late).await.expect("the third text");
        article.clear();
        assert_eq!(article.update(late), None);
        assert!(
            article.items.is_empty() && !article.is_blank(),
            "it was forgotten"
        );
    }

    #[test]
    fn a_link_is_opened_by_whoever_shows_the_text() {
        let mut article = article(false);
        assert_eq!(
            article.update(Action::Open("https://example.com".into())),
            Some("https://example.com".to_owned())
        );
    }
}
