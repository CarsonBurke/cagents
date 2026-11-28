//! Small immutable previews for the image attachments of the composer and
//! of the reader's messages it shows ahead of the conversation.
use super::*;

const RECENT: usize = 8;

struct Entry {
    source: Arc<PathBuf>,
    attachment: Attachment,
    loaded: Option<images::Loaded>,
}
#[derive(Default)]
pub(super) struct Cache(HashMap<PathBuf, Entry>);
impl Cache {
    /// Keeps previews for `attachments`, the most recent last, up to
    /// [`RECENT`] of them.
    pub(super) fn sync<'a, I>(&mut self, attachments: I)
    where
        I: IntoIterator<Item = &'a Attachment>,
        I::IntoIter: DoubleEndedIterator,
    {
        let paths: Vec<_> = attachments
            .into_iter()
            .rev()
            .filter(|attachment| {
                attachment.reference.is_some()
                    || attachment
                        .path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| {
                            chat::IMAGE_EXTENSIONS
                                .iter()
                                .any(|known| extension.eq_ignore_ascii_case(known))
                        })
            })
            .take(RECENT)
            .collect();
        self.0
            .retain(|path, _| paths.iter().any(|a| a.path == *path));
        for attachment in paths {
            let path = &attachment.path;
            if self
                .0
                .get(path)
                .is_some_and(|entry| entry.attachment != *attachment)
            {
                self.0.remove(path);
            }
            self.0.entry(path.clone()).or_insert_with(|| Entry {
                source: Arc::new(path.clone()),
                attachment: attachment.clone(),
                loaded: None,
            });
        }
    }
    pub(super) fn handle(&self, path: &Path) -> Option<&iced::widget::image::Handle> {
        match self.0.get(path)?.loaded.as_ref()? {
            images::Loaded::Ready(handle) => Some(handle),
            _ => None,
        }
    }
    pub(super) fn complete(&mut self, path: &Arc<PathBuf>, loaded: images::Loaded) {
        if let Some(entry) = self.0.get_mut(path.as_path())
            && Arc::ptr_eq(&entry.source, path)
        {
            if matches!(loaded, images::Loaded::Deferred(_)) {
                // A second deferral needs its own subscription even when it
                // waits for the same resource as the first one.
                entry.source = Arc::new(path.as_ref().clone());
            }
            entry.loaded = Some(loaded);
        }
    }
    pub(super) fn subscriptions(&self, target: Target) -> Vec<Subscription<Message>> {
        self.0
            .values()
            .filter_map(|entry| {
                let wait = match &entry.loaded {
                    None => None,
                    Some(images::Loaded::Deferred(pressure)) => Some(pressure.clone()),
                    Some(_) => return None,
                };
                Some(Subscription::run_with(
                    Source {
                        target,
                        path: entry.source.clone(),
                        attachment: entry.attachment.clone(),
                        wait,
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
}
impl PartialEq for Source {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target && Arc::ptr_eq(&self.path, &other.path)
    }
}
impl Eq for Source {}
impl std::hash::Hash for Source {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::any::TypeId::of::<Self>().hash(state);
        self.target.hash(state);
        Arc::as_ptr(&self.path).hash(state);
    }
}
fn stream(source: &Source) -> Pin<Box<dyn iced::futures::Stream<Item = Message> + Send>> {
    let source = source.clone();
    Box::pin(iced::futures::stream::once(async move {
        if let Some(pressure) = source.wait {
            pressure.available().await;
        }
        let path = source.path.clone();
        let attachment = source.attachment;
        let loaded = images::worker(move || {
            if let Some(reference) = &attachment.reference {
                return images::managed_thumbnail(reference);
            }
            if crate::device::is_remote() {
                return images::Loaded::Failed(
                    "Image belongs to another device; local transfer is unavailable.".into(),
                );
            }
            if let Err(error) = chat::attachment_assets::validate(&attachment) {
                return images::Loaded::Failed(error);
            }
            images::thumbnail(&path)
        })
        .await;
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
            .0
            .get(Path::new("/fixture/image.png"))
            .unwrap()
            .source
            .clone();
        cache.sync(&[]);
        cache.sync(&[attachment("/fixture/image.png")]);
        let current = cache
            .0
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
        assert!(cache.0.get(current.as_path()).unwrap().loaded.is_none());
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
            .0
            .get(Path::new("/fixture/deferred.png"))
            .unwrap()
            .source
            .clone();
        let invalid = cache
            .0
            .get(Path::new("/fixture/invalid.png"))
            .unwrap()
            .source
            .clone();
        cache.complete(&deferred, images::deferred_for_test());
        cache.complete(&invalid, images::Loaded::Unavailable);
        let retry = &cache.0.get(deferred.as_path()).unwrap().source;
        assert!(!Arc::ptr_eq(&deferred, retry));
        assert!(matches!(
            cache.0.get(deferred.as_path()).unwrap().loaded,
            Some(images::Loaded::Deferred(_))
        ));
        assert!(Arc::ptr_eq(
            &invalid,
            &cache.0.get(invalid.as_path()).unwrap().source
        ));
        assert!(matches!(
            cache.0.get(invalid.as_path()).unwrap().loaded,
            Some(images::Loaded::Unavailable)
        ));
        cache.complete(&deferred, images::Loaded::Unavailable);
        assert!(matches!(
            cache.0.get(deferred.as_path()).unwrap().loaded,
            Some(images::Loaded::Deferred(_))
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
        };
        let mut subscription = stream(&source);
        assert!(subscription.next().now_or_never().is_none());
        drop(held);
        assert!(subscription.next().await.is_some());
    }
    #[test]
    fn cache_keeps_only_recent_images_and_does_not_restart_failed_loads() {
        let mut cache = Cache::default();
        let mut attachments: Vec<_> = (0..20)
            .map(|index| attachment(&format!("/fixture/{index}.PNG")))
            .collect();
        attachments.push(attachment("/fixture/text.txt"));
        cache.sync(&attachments);
        assert_eq!(cache.0.len(), RECENT);
        assert!(!cache.0.contains_key(Path::new("/fixture/11.PNG")));
        assert!(cache.0.contains_key(Path::new("/fixture/12.PNG")));
        let source = cache
            .0
            .get(Path::new("/fixture/19.PNG"))
            .unwrap()
            .source
            .clone();
        cache.complete(&source, images::Loaded::Unavailable);
        cache.sync(&attachments);
        assert!(Arc::ptr_eq(
            &source,
            &cache.0.get(source.as_path()).unwrap().source
        ));
        assert!(matches!(
            cache.0.get(source.as_path()).unwrap().loaded,
            Some(images::Loaded::Unavailable)
        ));
        cache.sync(&[]);
        assert!(cache.0.is_empty());
    }
}
