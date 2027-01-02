//! Small immutable previews for the image attachments of the composer and
//! of the reader's messages it shows ahead of the conversation.
use super::*;

/// How many previews are kept: a draft's and those of a queue of messages.
const RECENT: usize = 24;
/// The most pixels a chip's preview has.
const CHIP: (u32, u32) = (128, 128);
/// How many pictures shown above their message are kept, and the most pixels
/// each has: its room there at twice the size.
const RECENT_PICTURES: usize = 32;
pub(super) const PICTURE: (u32, u32) = (
    2 * view::PICTURE_WIDTH as u32,
    2 * view::PICTURE_HEIGHT as u32,
);

/// How many times a preview that failed for a reason that may pass is read
/// again on its own, [`images::figure::RETRY`] apart.
const RETRIES: usize = 3;

struct Entry {
    source: Arc<PathBuf>,
    attachment: Attachment,
    loaded: Option<images::Loaded>,
    /// How many reads in a row failed for a reason that may pass.
    failures: usize,
}
impl Entry {
    /// Whether its failure is worth another read.
    fn retries(&self) -> bool {
        (1..=RETRIES).contains(&self.failures)
    }
}
#[derive(Default)]
pub(super) struct Cache {
    entries: HashMap<PathBuf, Entry>,
    version: u64,
    /// Whether they are shown as pictures rather than in chips.
    pictures: bool,
}
impl Cache {
    pub(super) fn version(&self) -> u64 {
        self.version
    }
    /// Keeps previews for `attachments`, the most recent last, up to
    /// [`RECENT`] of them, or [`RECENT_PICTURES`].
    pub(super) fn sync<'a, I>(&mut self, attachments: I)
    where
        I: IntoIterator<Item = &'a Attachment>,
        I::IntoIter: DoubleEndedIterator,
    {
        let paths: Vec<_> = attachments
            .into_iter()
            .rev()
            .filter(|attachment| view::is_image_attachment(attachment))
            .take(if self.pictures {
                RECENT_PICTURES
            } else {
                RECENT
            })
            .collect();
        self.entries
            .retain(|path, _| paths.iter().any(|a| a.path == *path));
        for attachment in paths {
            let path = &attachment.path;
            if self
                .entries
                .get(path)
                .is_some_and(|entry| entry.attachment != *attachment)
            {
                self.entries.remove(path);
            }
            self.entries.entry(path.clone()).or_insert_with(|| Entry {
                source: Arc::new(path.clone()),
                attachment: attachment.clone(),
                loaded: None,
                failures: 0,
            });
        }
    }
    /// Whether it has a preview of `attachment`, or is reading one.
    pub(super) fn keeps(&self, attachment: &Attachment) -> bool {
        self.entries
            .get(&attachment.path)
            .is_some_and(|entry| entry.attachment == *attachment)
    }
    /// Reads previews large enough for pictures above the message, or for
    /// chips. Larger ones already read serve chips too.
    pub(super) fn show_pictures(&mut self, pictures: bool) {
        if pictures && !self.pictures {
            self.forget();
        }
        self.pictures = pictures;
    }
    pub(super) fn handle(&self, path: &Path) -> Option<&iced::widget::image::Handle> {
        match self.entries.get(path)?.loaded.as_ref()? {
            images::Loaded::Ready(handle) => Some(handle),
            _ => None,
        }
    }
    /// The picture of `path` once it was read; the inner `None` where it
    /// couldn't be, and isn't read again.
    pub(super) fn picture(&self, path: &Path) -> Option<Option<iced::widget::image::Handle>> {
        let entry = self.entries.get(path)?;
        match entry.loaded.as_ref()? {
            images::Loaded::Ready(handle) => Some(Some(handle.clone())),
            images::Loaded::Deferred(_) => None,
            _ if entry.retries() => None,
            _ => Some(None),
        }
    }
    pub(super) fn complete(&mut self, path: &Arc<PathBuf>, loaded: impl Into<images::Viewed>) {
        let (loaded, passing) = match loaded.into() {
            images::Viewed::Loaded(loaded) => (loaded, false),
            images::Viewed::Unreadable(unreadable) => (
                images::Loaded::Failed(unreadable.preview()),
                unreadable.passing(),
            ),
        };
        if let Some(entry) = self.entries.get_mut(path.as_path())
            && Arc::ptr_eq(&entry.source, path)
        {
            let deferred = matches!(loaded, images::Loaded::Deferred(_));
            if !deferred {
                entry.failures = if passing { entry.failures + 1 } else { 0 };
            }
            if deferred || entry.retries() {
                // A second deferral needs its own subscription even when it
                // waits for the same resource as the first one, and so does
                // another read.
                entry.source = Arc::new(path.as_ref().clone());
            }
            entry.loaded = Some(loaded);
            self.version = self.version.wrapping_add(1);
        }
    }
    /// Reads every thumbnail again, as the pane's device changed: what was
    /// read or refused under the other is not this one's to show. A read
    /// still on its way no longer finds its source.
    pub(super) fn forget(&mut self) {
        for entry in self.entries.values_mut() {
            entry.source = Arc::new(entry.source.as_ref().clone());
            entry.loaded = None;
            entry.failures = 0;
        }
        self.version = self.version.wrapping_add(1);
    }
    /// The reads of the draft's thumbnails. A pane `elsewhere`, on another
    /// device than the window's primary, reads none and says why.
    pub(super) fn subscriptions(
        &self,
        target: Target,
        elsewhere: Option<&str>,
    ) -> Vec<Subscription<Message>> {
        self.entries
            .values()
            .filter_map(|entry| {
                let wait = match &entry.loaded {
                    None => None,
                    Some(images::Loaded::Deferred(pressure)) => Some(pressure.clone()),
                    Some(_) if entry.retries() => None,
                    Some(_) => return None,
                };
                Some(Subscription::run_with(
                    Source {
                        target,
                        path: entry.source.clone(),
                        attachment: entry.attachment.clone(),
                        wait,
                        again: entry.retries(),
                        bound: if self.pictures { PICTURE } else { CHIP },
                        elsewhere: elsewhere.map(str::to_owned),
                    },
                    stream,
                ))
            })
            .collect()
    }
}
#[derive(Clone)]
struct Source {
    target: Target,
    path: Arc<PathBuf>,
    attachment: Attachment,
    wait: Option<images::Pressure>,
    /// Read again after a failure, once it has had time to pass.
    again: bool,
    bound: (u32, u32),
    /// The computer the pane is on, when that isn't the window's primary,
    /// whose files and store are the only ones this window reads.
    elsewhere: Option<String>,
}
impl PartialEq for Source {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target
            && self.elsewhere == other.elsewhere
            && Arc::ptr_eq(&self.path, &other.path)
    }
}
impl Eq for Source {}
impl std::hash::Hash for Source {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::any::TypeId::of::<Self>().hash(state);
        self.target.hash(state);
        Arc::as_ptr(&self.path).hash(state);
        self.elsewhere.hash(state);
    }
}
fn stream(source: &Source) -> Pin<Box<dyn iced::futures::Stream<Item = Message> + Send>> {
    let source = source.clone();
    Box::pin(iced::futures::stream::once(async move {
        if let Some(on) = &source.elsewhere {
            return action(Action::ThumbnailLoaded(
                source.target,
                source.path,
                images::Loaded::Failed(super::images_elsewhere(on)).into(),
            ));
        }
        if let Some(pressure) = source.wait {
            pressure.available().await;
        }
        if source.again {
            tokio::time::sleep(images::figure::RETRY).await;
        }
        let path = source.path.clone();
        let attachment = source.attachment;
        let loaded = images::run_worker(move || {
            if let Some(reference) = &attachment.reference {
                return images::managed_thumbnail(reference, source.bound);
            }
            if crate::device::is_remote() {
                return images::Loaded::Failed(super::IMAGE_ON_DEVICE.into()).into();
            }
            if let Err(error) = chat::attachment_assets::validate(&attachment) {
                return images::Loaded::Failed(error).into();
            }
            images::thumbnail(&path, source.bound).into()
        })
        .await
        .unwrap_or(images::Viewed::Loaded(images::Loaded::Unavailable));
        action(Action::ThumbnailLoaded(source.target, source.path, loaded))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn attachment(path: &str) -> Attachment {
        Attachment {
            path: path.into(),
            reference: None,
        }
    }
    #[test]
    fn removed_and_readded_paths_reject_the_previous_worker() {
        let mut cache = Cache::default();
        cache.sync(&[attachment("/fixture/image.png")]);
        let old = cache
            .entries
            .get(Path::new("/fixture/image.png"))
            .unwrap()
            .source
            .clone();
        cache.sync(&[]);
        cache.sync(&[attachment("/fixture/image.png")]);
        let current = cache
            .entries
            .get(Path::new("/fixture/image.png"))
            .unwrap()
            .source
            .clone();
        assert!(!Arc::ptr_eq(&old, &current));
        cache.complete(
            &old,
            images::Loaded::Ready(iced::widget::image::Handle::from_rgba(
                1,
                1,
                vec![1, 2, 3, 255],
            )),
        );
        assert!(cache.handle(&current).is_none());
        assert!(
            cache
                .entries
                .get(current.as_path())
                .unwrap()
                .loaded
                .is_none()
        );
        cache.complete(
            &current,
            images::Loaded::Ready(iced::widget::image::Handle::from_rgba(
                1,
                1,
                vec![4, 5, 6, 255],
            )),
        );
        assert!(cache.handle(&current).is_some());
    }
    #[test]
    fn budget_pressure_retries_with_new_identity_but_invalid_files_do_not() {
        let mut cache = Cache::default();
        cache.sync(&[
            attachment("/fixture/deferred.png"),
            attachment("/fixture/invalid.png"),
        ]);
        let deferred = cache
            .entries
            .get(Path::new("/fixture/deferred.png"))
            .unwrap()
            .source
            .clone();
        let invalid = cache
            .entries
            .get(Path::new("/fixture/invalid.png"))
            .unwrap()
            .source
            .clone();
        cache.complete(&deferred, images::deferred_for_test());
        cache.complete(&invalid, images::Loaded::Unavailable);
        let retry = &cache.entries.get(deferred.as_path()).unwrap().source;
        assert!(!Arc::ptr_eq(&deferred, retry));
        assert!(matches!(
            cache.entries.get(deferred.as_path()).unwrap().loaded,
            Some(images::Loaded::Deferred(_))
        ));
        assert!(Arc::ptr_eq(
            &invalid,
            &cache.entries.get(invalid.as_path()).unwrap().source
        ));
        assert!(matches!(
            cache.entries.get(invalid.as_path()).unwrap().loaded,
            Some(images::Loaded::Unavailable)
        ));
        cache.complete(&deferred, images::Loaded::Unavailable);
        assert!(matches!(
            cache.entries.get(deferred.as_path()).unwrap().loaded,
            Some(images::Loaded::Deferred(_))
        ));
    }
    /// A device that was out of reach for a moment doesn't leave a chip
    /// without its picture, and one that stays away isn't asked for ever.
    #[test]
    fn a_preview_the_device_did_not_send_is_read_again_a_few_times() {
        let target = Target {
            card: CardId::new(),
            generation: 1,
        };
        let path = Path::new("/fixture/image.png");
        let mut cache = Cache::default();
        cache.sync(&[attachment("/fixture/image.png")]);
        let fail = |cache: &mut Cache, unreadable| {
            let source = cache.entries[path].source.clone();
            cache.complete(&source, images::Viewed::Unreadable(unreadable));
            let again = !Arc::ptr_eq(&source, &cache.entries[path].source);
            assert_eq!(cache.subscriptions(target, None).len(), usize::from(again));
            again
        };
        for _ in 0..RETRIES {
            assert!(fail(&mut cache, images::Unreadable::unsent("Image 1")));
        }
        assert!(!fail(&mut cache, images::Unreadable::unsent("Image 1")));

        // A copy that is gone stays gone.
        cache.forget();
        assert!(!fail(&mut cache, images::Unreadable::missing("Image 1")));
    }
    /// A pane on another device than the window's primary reads no
    /// thumbnail from this computer and says why, without waiting for image
    /// memory it won't use.
    #[tokio::test]
    async fn a_pane_elsewhere_reads_no_thumbnail() {
        use iced::futures::{FutureExt, StreamExt};
        let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
        let _held = semaphore.clone().try_acquire_owned().unwrap();
        let target = Target {
            card: CardId::new(),
            generation: 1,
        };
        let attachment = attachment("/fixture/elsewhere.png");
        let source = Source {
            target,
            path: Arc::new(attachment.path.clone()),
            attachment,
            wait: Some(images::Pressure::for_test(semaphore, 1)),
            again: false,
            bound: CHIP,
            elsewhere: Some("studio".into()),
        };
        let Some(Some(Message::ChatUi(Action::ThumbnailLoaded(answered, _, loaded)))) =
            stream(&source).next().now_or_never()
        else {
            panic!("the thumbnail answers");
        };
        assert_eq!(answered, target);
        assert!(matches!(
            &loaded,
            images::Viewed::Loaded(images::Loaded::Failed(reason))
                if *reason == "This image is on studio, so this window can't show it yet."
        ));
    }
    #[tokio::test]
    async fn deferred_thumbnail_waits_outside_the_worker_for_its_permit() {
        use iced::futures::{FutureExt, StreamExt};
        let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
        let held = semaphore.clone().try_acquire_owned().unwrap();
        let pressure = images::Pressure::for_test(semaphore, 1);
        let target = Target {
            card: CardId::new(),
            generation: 1,
        };
        let attachment = attachment("/fixture/missing-image.png");
        let source = Source {
            target,
            path: Arc::new(attachment.path.clone()),
            attachment,
            wait: Some(pressure),
            again: false,
            bound: CHIP,
            elsewhere: None,
        };
        let mut subscription = stream(&source);
        assert!(subscription.next().now_or_never().is_none());
        drop(held);
        assert!(subscription.next().await.is_some());
    }
    #[test]
    fn cache_keeps_only_recent_images_and_does_not_restart_failed_loads() {
        let mut cache = Cache::default();
        let mut attachments: Vec<_> = (0..RECENT + 12)
            .map(|index| attachment(&format!("/fixture/{index}.PNG")))
            .collect();
        attachments.push(attachment("/fixture/text.txt"));
        cache.sync(&attachments);
        assert_eq!(cache.entries.len(), RECENT);
        assert!(!cache.entries.contains_key(Path::new("/fixture/11.PNG")));
        assert!(cache.entries.contains_key(Path::new("/fixture/12.PNG")));
        let source = cache
            .entries
            .get(Path::new("/fixture/19.PNG"))
            .unwrap()
            .source
            .clone();
        cache.complete(&source, images::Loaded::Unavailable);
        cache.sync(&attachments);
        assert!(Arc::ptr_eq(
            &source,
            &cache.entries.get(source.as_path()).unwrap().source
        ));
        assert!(matches!(
            cache.entries.get(source.as_path()).unwrap().loaded,
            Some(images::Loaded::Unavailable)
        ));
        cache.sync(&[]);
        assert!(cache.entries.is_empty());
    }
}
