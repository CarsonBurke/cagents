//! The pictures a text shows, read away from the interface's thread once the
//! text has stayed on the page for a moment, and only where it is open.
//!
//! Only pictures GitHub keeps are read. Any other's host would learn that the
//! text is being read, and by whom, so those stay links.

use super::{Action, Article};
use crate::{
    github::{GitHubError, GitHubRepoKey},
    github_file::GitHubPicture,
    image_decode::{self, DecodeAdmission, Loaded},
    process::ProcessFailureKind,
    repository::CancellationToken,
};
use cosmic::{
    iced::{Task, task, widget::image::Handle},
    widget::markdown::{Bullet, Item, Uri},
};
use std::{
    collections::HashMap,
    ops::Range,
    sync::{
        Arc, LazyLock, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::Semaphore;

/// The largest file that is read, about GitHub's own limit for a picture.
pub const MAX_BYTES: usize = 10 * 1024 * 1024;
/// What a picture is kept at: as large as it is drawn on a dense screen.
const BOUND: (u32, u32) = (1440, 720);
/// The most pictures one text shows, which bounds the memory it holds.
const MAX_PICTURES: usize = 24;
/// How long a text stays before its pictures are read, so that passing over
/// it reads none.
const REST: Duration = Duration::from_millis(200);
/// How many are read at once, whoever shows them.
static TURNS: Semaphore = Semaphore::const_new(4);

/// Reads a picture's file, away from the interface's thread.
pub type Reader =
    Arc<dyn Fn(&GitHubPicture, &CancellationToken) -> Result<Vec<u8>, Unread> + Send + Sync>;

/// Why a picture is not shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unread {
    SignedOut,
    NotFound,
    TooLarge,
    /// Such as a video, or a drawing in a format that isn't pixels.
    NotAPicture,
    /// This text has too many.
    OneOfMany,
    /// Pictures aren't read for what the text is about.
    Unavailable,
    Failed,
}

impl Unread {
    /// Why GitHub's answer was no picture.
    pub fn from_github(error: &GitHubError) -> Self {
        match error {
            GitHubError::AuthenticationRequired { .. } | GitHubError::NoActiveAccount(_) => {
                Self::SignedOut
            }
            GitHubError::Process(failure) if failure.kind == ProcessFailureKind::OutputLimit => {
                Self::TooLarge
            }
            GitHubError::Inspection(_) => Self::Unavailable,
            error if error.is_not_found() => Self::NotFound,
            _ => Self::Failed,
        }
    }

    pub(super) fn said(self) -> &'static str {
        match self {
            Self::SignedOut => "Sign in to GitHub to show it here",
            Self::NotFound => "Not found with your GitHub account",
            Self::TooLarge => "Too large to show here",
            Self::NotAPicture | Self::OneOfMany | Self::Unavailable => "Not shown here",
            Self::Failed => "Couldn't be loaded",
        }
    }

    /// Whether another try may do better.
    pub(super) fn may_pass(self) -> bool {
        matches!(self, Self::SignedOut | Self::NotFound | Self::Failed)
    }
}

/// A picture of the text, by its address.
pub(super) enum Picture {
    Reading {
        number: u64,
        /// The size it had when it was last shown, whose room it keeps.
        size: Option<(u32, u32)>,
        _reading: Reading,
    },
    Shown(Handle),
    Unread(Unread),
}

/// A reading under way, which stops with it.
pub(super) struct Reading {
    cancellation: CancellationToken,
    _task: task::Handle,
}

impl Drop for Reading {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

#[derive(Default)]
pub(super) struct Pictures {
    reader: Option<Reader>,
    known: HashMap<Uri, Picture>,
}

impl Pictures {
    pub(super) fn get(&self, url: &str) -> Option<&Picture> {
        self.known.get(url)
    }

    /// Forgets those that are not among `items` any more.
    pub(super) fn keep(&mut self, items: &[Item]) {
        let mut named = Vec::new();
        find(items, &mut named);
        self.known.retain(|url, _| named.contains(&url));
    }

    pub(super) fn forget(&mut self, url: &str) {
        self.known.remove(url);
    }

    pub(super) fn answer(&mut self, url: &Uri, number: u64, read: Result<Handle, Unread>) {
        if let Some(picture) = self.known.get_mut(url)
            && matches!(picture, Picture::Reading { number: asked, .. } if *asked == number)
        {
            *picture = match read {
                Ok(handle) => Picture::Shown(handle),
                Err(why) => Picture::Unread(why),
            };
        }
    }
}

/// The address of every picture among `items`, in their order.
fn find<'a>(items: &'a [Item], found: &mut Vec<&'a Uri>) {
    for item in items {
        match item {
            Item::Image { url, .. } => found.push(url),
            Item::Quote(items) => find(items, found),
            Item::List { bullets, .. } => {
                for bullet in bullets {
                    let (Bullet::Point { items } | Bullet::Task { items, .. }) = bullet;
                    find(items, found);
                }
            }
            Item::Table { columns, rows } => {
                for column in columns {
                    find(&column.header, found);
                }
                for cell in rows.iter().flat_map(|row| &row.cells) {
                    find(cell, found);
                }
            }
            Item::Heading(..) | Item::Paragraph(_) | Item::CodeBlock { .. } | Item::Rule => {}
        }
    }
}

/// The picture at `url` in a text about `repository`, if it is one that is
/// shown rather than linked to.
pub(super) fn shown(url: &str, repository: Option<&GitHubRepoKey>) -> Option<GitHubPicture> {
    GitHubPicture::from_url(url, &repository?.host)
}

impl Article {
    /// Has the text's pictures read with `reader`. Without one they stay
    /// unread.
    pub fn set_picture_reader(&mut self, reader: Reader) {
        self.pictures.reader = Some(reader);
    }

    /// Reads the pictures of what is open that haven't been yet. For whoever
    /// shows the article to call after each change to it.
    pub fn read_pictures(&mut self) -> Task<Action> {
        static READINGS: AtomicU64 = AtomicU64::new(0);

        let (Some(reader), Some((_, repository))) = (&self.pictures.reader, &self.source) else {
            return Task::none();
        };
        let mut wanted = Vec::new();
        for range in self.open_parts() {
            find(&self.items[range], &mut wanted);
        }
        // What was opened by hand is wanted now.
        let rest = self.pictures.known.is_empty().then_some(REST);
        let mut tasks = Vec::new();
        for url in wanted {
            if self.pictures.known.contains_key(url) {
                continue;
            }
            let Some(picture) = shown(url, repository.as_ref()) else {
                continue;
            };
            if self.pictures.known.len() >= MAX_PICTURES {
                let left_out = Picture::Unread(Unread::OneOfMany);
                self.pictures.known.insert(url.clone(), left_out);
                continue;
            }
            let number = READINGS.fetch_add(1, Ordering::Relaxed);
            let cancellation = CancellationToken::new();
            let size = KEPT.size(&picture);
            let read = read(reader.clone(), picture, rest, cancellation.clone());
            let answered = url.clone();
            let (task, handle) = Task::perform(read, move |picture| Action::Pictured {
                url: answered.clone(),
                number,
                picture,
            })
            .abortable();
            self.pictures.known.insert(
                url.clone(),
                Picture::Reading {
                    number,
                    size,
                    _reading: Reading {
                        cancellation,
                        _task: handle.abort_on_drop(),
                    },
                },
            );
            tasks.push(task);
        }
        Task::batch(tasks)
    }

    /// The items of every part that is not folded.
    fn open_parts(&self) -> Vec<Range<usize>> {
        let sections = self.outline.sections.iter().enumerate();
        std::iter::once(self.outline.opening.clone())
            .chain(
                sections
                    .filter(|(index, section)| section.whole || self.shows(*index))
                    .map(|(_, section)| section.items.clone()),
            )
            .collect()
    }
}

async fn read(
    reader: Reader,
    picture: GitHubPicture,
    rest: Option<Duration>,
    cancellation: CancellationToken,
) -> Result<Handle, Unread> {
    if let Some(rest) = rest {
        tokio::time::sleep(rest).await;
    }
    let _turn = TURNS.acquire().await;
    let bytes = match KEPT.get(&picture) {
        Some(bytes) => bytes,
        None => {
            let asked = picture.clone();
            let bytes = tokio::task::spawn_blocking(move || reader(&asked, &cancellation))
                .await
                .map_err(|_| Unread::Failed)??;
            Arc::new(bytes)
        }
    };
    loop {
        let encoded = bytes.clone();
        let decoded = tokio::task::spawn_blocking(move || {
            image_decode::decode_handle(
                &encoded,
                image_decode::budget(),
                Some(BOUND),
                MAX_BYTES,
                DecodeAdmission::Defer,
            )
        })
        .await
        .map_err(|_| Unread::Failed)?;
        match decoded {
            Loaded::Ready(handle) => {
                let size = match &handle {
                    Handle::Rgba { width, height, .. } => Some((*width, *height)),
                    _ => None,
                };
                KEPT.keep(picture, bytes, size);
                return Ok(handle);
            }
            // The chat's pictures share the memory they are decoded in.
            Loaded::Deferred(pressure) => pressure.available().await,
            Loaded::Unavailable | Loaded::Failed(_) => return Err(Unread::NotAPicture),
        }
    }
}

/// The files of pictures shown lately, for a text that is come back to. Their
/// pixels are not kept, as those count against what the chat can show.
static KEPT: LazyLock<Kept> = LazyLock::new(|| Kept {
    limit: 32 * 1024 * 1024,
    files: Mutex::default(),
});

struct Kept {
    limit: usize,
    /// The latest last.
    files: Mutex<Vec<File>>,
}

struct File {
    picture: GitHubPicture,
    bytes: Arc<Vec<u8>>,
    size: Option<(u32, u32)>,
}

impl Kept {
    fn with<T>(&self, picture: &GitHubPicture, of: impl FnOnce(&File) -> T) -> Option<T> {
        let mut files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
        let at = files.iter().position(|file| file.picture == *picture)?;
        let file = files.remove(at);
        let value = of(&file);
        files.push(file);
        Some(value)
    }

    fn get(&self, picture: &GitHubPicture) -> Option<Arc<Vec<u8>>> {
        self.with(picture, |file| file.bytes.clone())
    }

    fn size(&self, picture: &GitHubPicture) -> Option<(u32, u32)> {
        self.with(picture, |file| file.size).flatten()
    }

    fn keep(&self, picture: GitHubPicture, bytes: Arc<Vec<u8>>, size: Option<(u32, u32)>) {
        // What a branch has can change.
        if !picture.is_fixed() || bytes.len() > self.limit {
            return;
        }
        let mut files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
        files.retain(|file| file.picture != picture);
        files.push(File {
            picture,
            bytes,
            size,
        });
        let mut held: usize = files.iter().map(|file| file.bytes.len()).sum();
        let mut dropped = 0;
        while held > self.limit {
            held -= files[dropped].bytes.len();
            dropped += 1;
        }
        files.drain(..dropped);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{github_markdown::tests::repository, settings::SyntaxTheme};
    use cosmic::iced::{futures::StreamExt, runtime};
    use std::collections::BTreeMap;

    /// An address of a file no other test asks for.
    fn at_commit(name: &str) -> String {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        format!("https://github.com/octo-org/fixture-app/blob/{commit}/{name}?raw=true")
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(width, height)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    type Asked = Arc<Mutex<Vec<GitHubPicture>>>;

    /// An article about `text`, and what its pictures are asked for as, each
    /// answered by `answer`.
    fn article(
        text: &str,
        answer: impl Fn(&GitHubPicture) -> Result<Vec<u8>, Unread> + Send + Sync + 'static,
    ) -> (Article, Asked) {
        let asked = Asked::default();
        let mut article = Article::new(SyntaxTheme::default(), false);
        let heard = asked.clone();
        article.set_picture_reader(Arc::new(move |picture, _| {
            heard.lock().unwrap().push(picture.clone());
            answer(picture)
        }));
        article.show_now(text, Some(&repository()));
        (article, asked)
    }

    /// Runs `task` to its end, handing the article each of its answers.
    async fn finish(article: &mut Article, task: Task<Action>) {
        let Some(mut actions) = runtime::task::into_stream(task) else {
            return;
        };
        while let Some(action) = actions.next().await {
            if let runtime::Action::Output(action) = action {
                assert!(action.is_completion());
                assert_eq!(article.update(action), None);
            }
        }
    }

    /// Each picture as its file's name, and whether it is shown or why not.
    fn known(article: &Article) -> BTreeMap<String, Result<(), Option<Unread>>> {
        article
            .pictures
            .known
            .iter()
            .map(|(url, picture)| {
                let name = url.rsplit('/').next().unwrap();
                let state = match picture {
                    Picture::Shown(_) => Ok(()),
                    Picture::Reading { .. } => Err(None),
                    Picture::Unread(why) => Err(Some(*why)),
                };
                (name.trim_end_matches("?raw=true").to_owned(), state)
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn pictures_are_read_once_their_section_is_open() {
        let text = format!(
            "Opens it.\n\n![]({})\n\n## Screenshots\n\n| Before | After |\n| --- | --- |\n| ![]({}) | ![]({}) |",
            at_commit("opening.png"),
            at_commit("before.png"),
            at_commit("after.png"),
        );
        let (mut article, asked) = article(&text, |_| Ok(png(40, 20)));
        let task = article.read_pictures();
        finish(&mut article, task).await;
        assert_eq!(known(&article), [("opening.png".into(), Ok(()))].into());
        assert_eq!(article.update(Action::Turn(0)), None);
        let task = article.read_pictures();
        finish(&mut article, task).await;
        assert_eq!(known(&article).len(), 3);
        assert!(known(&article).values().all(Result::is_ok));
        assert_eq!(asked.lock().unwrap().len(), 3);
        drop(article.read_pictures());
        assert!(known(&article).values().all(Result::is_ok), "asked once");
    }

    #[tokio::test(start_paused = true)]
    async fn a_text_passed_over_reads_no_pictures() {
        let text = format!("![]({})", at_commit("passed.png"));
        let (mut article, asked) = article(&text, |_| Ok(png(4, 4)));
        let task = article.read_pictures();
        article.clear();
        finish(&mut article, task).await;
        tokio::time::sleep(REST * 2).await;
        assert!(asked.lock().unwrap().is_empty());
        assert!(known(&article).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_picture_come_back_to_is_not_fetched_again_unless_it_can_change() {
        let fixed = at_commit("again.png");
        let moving = "https://github.com/octo-org/fixture-app/raw/main/again-on-main.png";
        let text = format!("![]({fixed})\n\n![]({moving})");
        for (visit, fetched) in [(1, 2), (2, 1)] {
            let (mut article, asked) = article(&text, |_| Ok(png(30, 10)));
            let task = article.read_pictures();
            let size = article.pictures.get(&fixed).map(|picture| match picture {
                Picture::Reading { size, .. } => *size,
                _ => None,
            });
            assert_eq!(size, Some((visit == 2).then_some((30, 10))), "its room");
            finish(&mut article, task).await;
            assert!(known(&article).values().all(Result::is_ok));
            assert_eq!(asked.lock().unwrap().len(), fetched, "visit {visit}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn one_that_cannot_be_shown_says_why_and_can_be_tried_again() {
        let gone = at_commit("gone.png");
        let text = format!("![]({gone})\n\n![]({})", at_commit("video.mp4"));
        let (mut article, asked) = article(&text, |picture| match picture {
            GitHubPicture::File(file) if file.at_commit().unwrap().1 == "gone.png" => {
                Err(Unread::NotFound)
            }
            _ => Ok(b"not pixels".to_vec()),
        });
        let task = article.read_pictures();
        finish(&mut article, task).await;
        assert_eq!(
            known(&article),
            [
                ("gone.png".into(), Err(Some(Unread::NotFound))),
                ("video.mp4".into(), Err(Some(Unread::NotAPicture))),
            ]
            .into()
        );
        assert_eq!(article.update(Action::Reread(gone)), None);
        let task = article.read_pictures();
        assert_eq!(known(&article)["gone.png"], Err(None));
        finish(&mut article, task).await;
        assert_eq!(asked.lock().unwrap().len(), 3);
    }

    #[test]
    fn a_text_shows_only_so_many_pictures() {
        let text: String = (0..MAX_PICTURES + 2)
            .map(|index| format!("![]({})\n\n", at_commit(&format!("many-{index}.png"))))
            .collect();
        let (mut article, _) = article(&text, |_| Ok(png(4, 4)));
        drop(article.read_pictures());
        let left_out = known(&article)
            .into_values()
            .filter(|state| *state == Err(Some(Unread::OneOfMany)))
            .count();
        assert_eq!(left_out, 2);
    }

    #[test]
    fn the_files_kept_are_the_ones_shown_last() {
        let kept = Kept {
            limit: 10,
            files: Mutex::default(),
        };
        let picture = |name: &str| shown(&at_commit(name), Some(&repository())).unwrap();
        for name in ["a", "b"] {
            kept.keep(picture(name), Arc::new(vec![0; 4]), None);
        }
        assert!(kept.get(&picture("a")).is_some());
        kept.keep(picture("c"), Arc::new(vec![0; 4]), None);
        assert!(kept.get(&picture("b")).is_none());
        assert!(kept.get(&picture("a")).is_some() && kept.get(&picture("c")).is_some());
        kept.keep(picture("d"), Arc::new(vec![0; 11]), None);
        assert!(kept.get(&picture("d")).is_none() && kept.get(&picture("a")).is_some());
    }
}
