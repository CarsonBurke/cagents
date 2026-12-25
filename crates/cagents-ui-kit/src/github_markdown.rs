//! What someone wrote on GitHub about their work, such as a pull request's
//! description, read by its sections.
//!
//! Long descriptions are skimmed before they are read. How one opens is drawn
//! whole, as is a section of a few lines. Every other section is one line, its
//! heading and the first sentence under it, which opens in place. A
//! description without headings is drawn as it is.

mod arrange;
mod links;
mod read;
mod view;

use crate::{
    code_fence::Fences, github::GitHubRepoKey, settings::SyntaxTheme, table_layout::Measure,
};
use cagents::chat_pictures::{self, CommittedPicture};
use cosmic::{
    iced::{self, futures::SinkExt as _, widget::image::Handle},
    widget::markdown::{Item, Uri},
};
use std::{
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

/// The pictures of a text that are shown, by the address it gives each.
type Pictures = HashMap<String, Handle>;

/// A comment as it is drawn, its pictures links to them.
pub(crate) struct Comment {
    pub items: Arc<[Item]>,
    /// Whether it says something in HTML, which `items` lack.
    pub leaves_out: bool,
}

impl Comment {
    /// Reads `text`, written about `repository`.
    pub fn read(text: &str, repository: Option<&GitHubRepoKey>) -> Self {
        let read = read::read(text, repository, &Pictures::new());
        Self {
            items: read.items.into(),
            leaves_out: read.leaves_out,
        }
    }
}

/// Reads a picture from the repository a checkout is in, or nothing where it
/// isn't there. Called away from the interface's thread.
pub type ReadPicture = Arc<dyn Fn(&Path, &CommittedPicture) -> Option<Handle> + Send + Sync>;

/// How many pictures one text can have looked for, each with its own read of
/// the repository.
const MOST_PICTURES: usize = 32;

/// A document as it is read, its parts naming their items by where they are
/// in `items`.
#[derive(Debug, Default)]
struct Document {
    items: Vec<Item>,
    outline: Outline,
    /// The addresses of every picture it names, shown or not.
    pictures: Vec<String>,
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
    /// Whether it is short enough to be shown whole, never folded.
    whole: bool,
    /// Whether it holds a picture that is shown.
    pictured: bool,
    items: Range<usize>,
}

#[derive(Debug)]
struct Table {
    measures: Box<[Measure]>,
    /// Whether any of its columns is named.
    headed: bool,
    /// Whether it holds a picture that is shown.
    pictured: bool,
}

impl Document {
    /// Reads `text`, in which the pictures among `shown` stay pictures.
    fn read(text: &str, repository: Option<&GitHubRepoKey>, shown: &Pictures) -> Self {
        arrange::arrange(read::read(text, repository, shown))
    }

    /// The pictures it names that a repository may have and `shown` lacks, as
    /// many as are looked for.
    fn missing(&self, shown: &Pictures) -> Vec<(String, CommittedPicture)> {
        self.pictures
            .iter()
            .filter(|address| !shown.contains_key(*address))
            .filter_map(|address| Some((address.clone(), chat_pictures::committed(address)?)))
            .take(MOST_PICTURES.saturating_sub(shown.len()))
            .collect()
    }

    /// [`Self::read`] on a thread that may block.
    async fn read_aside(
        text: Arc<str>,
        repository: Option<GitHubRepoKey>,
        shown: Pictures,
    ) -> Self {
        let written = text.clone();
        tokio::task::spawn_blocking(move || Self::read(&written, repository.as_ref(), &shown))
            .await
            // Whatever is wrong with the text, it can be read as written.
            .unwrap_or_else(|_| arrange::arrange(read::unread(&text)))
    }
}

/// The names of `sections`, with which one of that name each is.
fn names(sections: &[Section]) -> Vec<(&str, usize)> {
    let mut so_far = HashMap::new();
    sections
        .iter()
        .map(|section| {
            let name = section.label.as_str();
            let nth = so_far.entry(name).or_insert(0);
            *nth += 1;
            (name, *nth)
        })
        .collect()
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
    /// Has the pictures of its texts shown, where the repository has them.
    read_picture: Option<ReadPicture>,
    pictures: Pictures,
    /// The pictures the repository should have that weren't found.
    missing: Vec<(String, CommittedPicture)>,
    /// Whether the next [`Self::show`] looks for those again.
    looks_again: bool,
    /// Whether sections start open. One that holds a picture always does.
    open: bool,
    /// Whether each section opened or folded by hand is open, by where it is.
    turned: HashMap<usize, bool>,
}

#[derive(Clone, Debug)]
pub enum Action {
    /// A text was read, away from the interface's thread.
    Read(Reading),
    /// Opens the section there if it is folded, and folds it if it is open.
    Turn(usize),
    Open(Uri),
}

impl Action {
    /// Whether this only brings what was already asked for.
    pub fn is_completion(&self) -> bool {
        matches!(self, Self::Read(_))
    }
}

#[derive(Clone, Debug)]
pub struct Reading {
    number: u64,
    /// Taken by whichever article asked for it, with the pictures it shows.
    /// None when the text is as it was shown.
    document: Arc<Mutex<Option<(Document, Pictures)>>>,
    /// Whether the text is read again once its pictures are.
    more: bool,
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
            read_picture: None,
            pictures: Pictures::new(),
            missing: Vec::new(),
            looks_again: false,
            open,
            turned: HashMap::new(),
        }
    }

    /// Shows the pictures `read` finds, and links to the rest.
    pub fn set_pictures(&mut self, read: ReadPicture) {
        self.read_picture = Some(read);
    }

    /// Shows `text`, written about `repository`, which `checkout` is of. What
    /// was shown before stays until it has been read, and its pictures follow
    /// once they have been.
    pub fn show(
        &mut self,
        text: &str,
        repository: Option<&GitHubRepoKey>,
        checkout: &Path,
    ) -> iced::Task<Action> {
        static READINGS: AtomicU64 = AtomicU64::new(0);

        let looks_again = std::mem::take(&mut self.looks_again);
        let same = self
            .source
            .as_ref()
            .is_some_and(|(shown, about)| **shown == *text && about.as_ref() == repository);
        if same && !looks_again {
            return iced::Task::none();
        }
        // The same text is read again only for a picture that is found.
        let missing = same.then(|| self.missing.clone());
        let text: Arc<str> = text.into();
        self.source = Some((text.clone(), repository.cloned()));
        let number = READINGS.fetch_add(1, Ordering::Relaxed);
        let repository = repository.cloned();
        let read_picture = self.read_picture.clone();
        let checkout = checkout.to_path_buf();
        // An edited text keeps the pictures that are on the page.
        let mut pictures = self.pictures.clone();
        let (task, handle) =
            iced::Task::stream(iced::stream::channel(1, async move |mut output| {
                let reading = |document, more| {
                    Action::Read(Reading {
                        number,
                        document: Arc::new(Mutex::new(document)),
                        more,
                    })
                };
                let missing = match missing {
                    Some(missing) => missing,
                    None => {
                        let document = Document::read_aside(
                            text.clone(),
                            repository.clone(),
                            pictures.clone(),
                        )
                        .await;
                        pictures.retain(|address, _| document.pictures.contains(address));
                        let missing = match &read_picture {
                            Some(_) => document.missing(&pictures),
                            None => Vec::new(),
                        };
                        let more = !missing.is_empty();
                        let read = reading(Some((document, pictures.clone())), more);
                        if output.send(read).await.is_err() || !more {
                            return;
                        }
                        missing
                    }
                };
                let found = match read_picture {
                    Some(read) => read_pictures(read, checkout, missing).await,
                    None => Pictures::new(),
                };
                let document = if found.is_empty() {
                    None
                } else {
                    pictures.extend(found);
                    let read = Document::read_aside(text, repository, pictures.clone()).await;
                    Some((read, pictures))
                };
                let _ = output.send(reading(document, false)).await;
            }))
            .abortable();
        self.reading = Some((number, handle.abort_on_drop()));
        task
    }

    /// Has the next [`Self::show`] look for the pictures of even the same text
    /// that weren't found, as they may be there by now.
    pub fn look_again(&mut self) {
        self.looks_again = !self.missing.is_empty() && self.reading.is_none();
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
                    if !reading.more {
                        self.reading = None;
                    }
                    let document = reading
                        .document
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    if let Some((document, pictures)) = document {
                        self.adopt(document, pictures);
                    }
                }
                None
            }
            Action::Turn(section) => {
                let open = self.shows(section);
                self.turned.insert(section, !open);
                None
            }
            Action::Open(uri) => Some(uri),
        }
    }

    /// Forgets the text, so that it is not shown as another's.
    pub fn clear(&mut self) {
        *self = Self {
            read_picture: self.read_picture.take(),
            ..Self::new(self.theme, self.open)
        };
    }

    fn adopt(&mut self, document: Document, pictures: Pictures) {
        // An edited description keeps the sections turned by hand as they are.
        let shown = names(&self.outline.sections);
        let turned: HashMap<(&str, usize), bool> = self
            .turned
            .iter()
            .filter_map(|(&index, &open)| Some((*shown.get(index)?, open)))
            .collect();
        self.turned = names(&document.outline.sections)
            .into_iter()
            .enumerate()
            .filter_map(|(index, name)| Some((index, *turned.get(&name)?)))
            .collect();
        self.missing = match &self.read_picture {
            Some(_) => document.missing(&pictures),
            None => Vec::new(),
        };
        self.pictures = pictures;
        self.items = document.items.into();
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
        if !open {
            let pictured = self.outline.sections.iter().enumerate();
            self.turned.extend(
                pictured
                    .filter(|(_, section)| section.pictured)
                    .map(|(index, _)| (index, false)),
            );
        }
    }

    /// Whether the text says something in HTML, which is not shown.
    pub fn leaves_out(&self) -> bool {
        self.outline.leaves_out
    }

    /// Whether the section at `index` is open.
    fn shows(&self, index: usize) -> bool {
        self.turned.get(&index).copied().unwrap_or_else(|| {
            self.open
                || self
                    .outline
                    .sections
                    .get(index)
                    .is_some_and(|section| section.pictured)
        })
    }

    /// The picture at `address`, if it is shown.
    fn picture(&self, address: &str) -> Option<&Handle> {
        self.pictures.get(address)
    }

    /// Shows `text` at once, for tests that look at the result.
    #[cfg(any(test, feature = "test-support"))]
    pub fn show_now(&mut self, text: &str, repository: Option<&GitHubRepoKey>) {
        self.show_pictured_now(text, repository, Pictures::new());
    }

    /// [`Self::show_now`], `pictures` having been read.
    #[cfg(any(test, feature = "test-support"))]
    pub fn show_pictured_now(
        &mut self,
        text: &str,
        repository: Option<&GitHubRepoKey>,
        pictures: HashMap<String, Handle>,
    ) {
        self.source = Some((text.into(), repository.cloned()));
        self.reading = None;
        self.adopt(Document::read(text, repository, &pictures), pictures);
    }
}

/// Those of `missing` that `read` finds in `checkout`, by their addresses.
/// Each is its own piece of work, so that leaving the page stops them.
async fn read_pictures(
    read: ReadPicture,
    checkout: PathBuf,
    missing: Vec<(String, CommittedPicture)>,
) -> Pictures {
    let checkout: Arc<Path> = checkout.into();
    let mut found = Pictures::new();
    for (address, picture) in missing {
        let (read, checkout) = (read.clone(), checkout.clone());
        let handle = tokio::task::spawn_blocking(move || read(&checkout, &picture)).await;
        if let Ok(Some(handle)) = handle {
            found.insert(address, handle);
        }
    }
    found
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

```sh
mise run test
```

## Risks

None.

## Rollout

- one
- two

```sh
ship it
```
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

    #[test]
    fn sections_of_the_same_name_open_each_by_itself() {
        let mut article = article(false);
        let twice = format!("{LONG}\n## Testing\n\nAgain. And again.");
        article.show_now(&twice, None);
        let last = article.outline.sections.len() - 1;
        assert_eq!(article.update(Action::Turn(last)), None);
        article.show_now(&format!("{twice} Done."), None);
        assert!(article.shows(last));
        assert_eq!(open_sections(&article), ["Testing"], "the first is folded");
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
        let first = article.show(
            "# One\n\nFirst.",
            Some(&repository()),
            Path::new("/checkout"),
        );
        assert!(!article.is_blank(), "it isn't known yet");
        assert!(
            finish(article.show(
                "# One\n\nFirst.",
                Some(&repository()),
                Path::new("/checkout")
            ))
            .await
            .is_none(),
            "the same text is being read"
        );
        let first = finish(first).await.expect("the first text");
        let second = article.show("Second.", Some(&repository()), Path::new("/checkout"));
        assert_eq!(article.update(first), None);
        assert!(article.items.is_empty(), "an older text came late");
        let second = finish(second).await.expect("the second text");
        assert_eq!(article.update(second.clone()), None);
        assert_eq!(article.items.len(), 1);
        assert_eq!(article.update(second), None);
        assert_eq!(article.items.len(), 1, "a reading is taken once");

        let blank = article.show(
            "<!-- What does it do? -->",
            Some(&repository()),
            Path::new("/checkout"),
        );
        assert!(!article.is_blank(), "the last one shows until then");
        let blank = finish(blank).await.expect("the empty text");
        assert_eq!(article.update(blank), None);
        assert!(article.is_blank());

        let late = article.show("Third.", Some(&repository()), Path::new("/checkout"));
        let late = finish(late).await.expect("the third text");
        article.clear();
        assert_eq!(article.update(late), None);
        assert!(
            article.items.is_empty() && !article.is_blank(),
            "it was forgotten"
        );
    }

    const SHOTS: &str = "\
Opens it.

## Screenshots

![Old](https://github.com/octo-org/fixture-app/blob/0123456789abcdef0123456789abcdef01234567/old.png)

![New](https://github.com/octo-org/fixture-app/blob/0123456789abcdef0123456789abcdef01234567/new.png)

![Web](https://example.com/web.png)

## Testing

Ran it. Twice.

```sh
mise run test
```
";

    #[tokio::test]
    async fn pictures_the_repository_has_follow_the_text_and_open_their_section() {
        use iced::futures::StreamExt;

        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let mut article = Article::new(SyntaxTheme::default(), false);
        article.set_pictures(Arc::new(move |checkout, picture| {
            let picture = format!("{picture:?}");
            seen.lock().unwrap().push(checkout.to_path_buf());
            picture
                .contains("old.png")
                .then(|| Handle::from_rgba(1, 1, vec![0; 4]))
        }));
        let task = article.show(SHOTS, Some(&repository()), Path::new("/checkout"));
        let mut actions = iced::runtime::task::into_stream(task).expect("a reading");
        let mut read = Vec::new();
        while let Some(action) = actions.next().await {
            if let iced::runtime::Action::Output(action) = action {
                read.push(action);
            }
        }
        let [text, pictured] = <[Action; 2]>::try_from(read).expect("the text, then its pictures");
        assert_eq!(article.update(text), None);
        assert!(open_sections(&article).is_empty() && article.pictures.is_empty());
        assert_eq!(article.update(pictured), None);
        assert_eq!(open_sections(&article), ["Screenshots"]);
        assert_eq!(article.pictures.len(), 1, "the other is still a link");
        assert_eq!(
            *asked.lock().unwrap(),
            [Path::new("/checkout"), Path::new("/checkout")],
            "nothing is looked for on the web"
        );

        article.set_open(false);
        assert!(open_sections(&article).is_empty(), "one press folds it too");
        turn(&mut article, "Screenshots");
        assert_eq!(open_sections(&article), ["Screenshots"]);
        article.clear();
        assert!(article.pictures.is_empty() && article.read_picture.is_some());
    }

    #[tokio::test]
    async fn a_picture_that_was_missing_is_looked_for_again_when_asked() {
        use iced::futures::StreamExt;

        async fn show(article: &mut Article) -> usize {
            let task = article.show(SHOTS, Some(&repository()), Path::new("/checkout"));
            let Some(mut actions) = iced::runtime::task::into_stream(task) else {
                return 0;
            };
            let mut read = 0;
            while let Some(action) = actions.next().await {
                if let iced::runtime::Action::Output(action) = action {
                    assert_eq!(article.update(action), None);
                    read += 1;
                }
            }
            read
        }

        let fetched = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let there = fetched.clone();
        let mut article = Article::new(SyntaxTheme::default(), false);
        article.set_pictures(Arc::new(move |_, _| {
            there
                .load(Ordering::Relaxed)
                .then(|| Handle::from_rgba(1, 1, vec![0; 4]))
        }));
        assert_eq!(show(&mut article).await, 2);
        assert!(article.pictures.is_empty());
        assert_eq!(show(&mut article).await, 0, "the text is the same");

        let items = article.items.clone();
        for _ in 0..2 {
            article.look_again();
            assert_eq!(show(&mut article).await, 1);
            assert!(article.reading.is_none());
            assert!(Arc::ptr_eq(&article.items, &items), "nothing to read again");
        }

        fetched.store(true, Ordering::Relaxed);
        article.look_again();
        assert_eq!(show(&mut article).await, 1, "only with its pictures");
        assert_eq!(article.pictures.len(), 2);
        article.look_again();
        assert_eq!(show(&mut article).await, 0, "none is missing");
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
