use notify::{
    Config, Error, ErrorKind, Event, EventHandler, EventKind, EventKindMask, PathOp,
    RecommendedWatcher, RecursiveMode, Result, Watcher, WatcherKind,
    event::{Flag, ModifyKind, RenameMode},
};
use std::{
    collections::{BTreeMap, HashSet},
    io,
    ops::Bound,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const EVENT_KINDS: EventKindMask = EventKindMask::CORE.union(EventKindMask::ACCESS_CLOSE);

struct Subscriber {
    kinds: EventKindMask,
    callback: Mutex<Box<dyn EventHandler>>,
}

impl Subscriber {
    fn send(&self, event: Result<Event>) {
        self.callback
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .handle_event(event);
    }
}

struct Registration {
    subscriber: Arc<Subscriber>,
    mode: RecursiveMode,
    relative_path: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
}

impl Identity {
    fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

#[derive(Default)]
struct Root {
    registrations: Vec<Registration>,
    // The identity of the root installed by the native watcher.
    identity: Option<Identity>,
    invalidation: u64,
    recovery_pending: bool,
}

impl Root {
    fn invalidate(&mut self) {
        self.identity = None;
        self.invalidation = self.invalidation.wrapping_add(1);
    }

    fn put(&mut self, registration: Registration) -> Option<Registration> {
        if let Some(existing) = self
            .registrations
            .iter_mut()
            .find(|entry| Arc::ptr_eq(&entry.subscriber, &registration.subscriber))
        {
            Some(std::mem::replace(existing, registration))
        } else {
            self.registrations.push(registration);
            None
        }
    }
}

#[derive(Default)]
struct Routes {
    roots: BTreeMap<PathBuf, Root>,
}

struct Destination {
    subscriber: Arc<Subscriber>,
    last_path: usize,
    matched: usize,
    rewrites: Vec<(usize, PathBuf)>,
}

impl Routes {
    fn destinations(
        &self,
        paths: &[PathBuf],
        kind: Option<EventKind>,
        recursive_only: bool,
    ) -> Vec<Destination> {
        let accepts = |registration: &Registration| {
            (!recursive_only || registration.mode == RecursiveMode::Recursive)
                && kind.is_none_or(|kind| registration.subscriber.kinds.matches(&kind))
        };
        let mut destinations: Vec<Destination> = Vec::new();
        if paths.is_empty() {
            // An overflow or a read failure can affect every enrolled path.
            let mut seen = HashSet::new();
            for registration in self.roots.values().flat_map(|root| &root.registrations) {
                if accepts(registration) && seen.insert(Arc::as_ptr(&registration.subscriber)) {
                    destinations.push(Destination {
                        subscriber: registration.subscriber.clone(),
                        last_path: 0,
                        matched: 0,
                        rewrites: Vec::new(),
                    });
                }
            }
            return destinations;
        }
        for (index, path) in paths.iter().enumerate() {
            for (depth, root) in path.ancestors().enumerate() {
                for registration in self
                    .roots
                    .get(root)
                    .into_iter()
                    .flat_map(|root| &root.registrations)
                {
                    if (depth > 1 && registration.mode != RecursiveMode::Recursive)
                        || !accepts(registration)
                    {
                        continue;
                    }
                    let subscriber = &registration.subscriber;
                    let destination = destinations
                        .iter()
                        .position(|entry| Arc::ptr_eq(&entry.subscriber, subscriber));
                    let entry = match destination {
                        Some(slot) => &mut destinations[slot],
                        None => {
                            destinations.push(Destination {
                                subscriber: subscriber.clone(),
                                last_path: usize::MAX,
                                matched: 0,
                                rewrites: Vec::new(),
                            });
                            destinations.last_mut().expect("destination was inserted")
                        }
                    };
                    if entry.last_path == index {
                        // This subscriber also watches an ancestor of this path.
                        continue;
                    }
                    entry.last_path = index;
                    entry.matched += 1;
                    if let Some(relative_path) = &registration.relative_path {
                        let suffix = path.strip_prefix(root).expect("watch root is an ancestor");
                        let reported = if suffix.as_os_str().is_empty() {
                            relative_path.clone()
                        } else {
                            relative_path.join(suffix)
                        };
                        entry.rewrites.push((index, reported));
                    }
                }
            }
        }
        // notify sends From and To separately before Both. A subscriber
        // watching only one end gets just its original, unpaired event.
        if kind == Some(EventKind::Modify(ModifyKind::Name(RenameMode::Both))) {
            destinations.retain(|entry| entry.matched == paths.len());
        }
        destinations
    }

    fn invalidated(&mut self, event: &Result<Event>) -> Vec<(Arc<Subscriber>, PathBuf)> {
        let event = match event {
            Ok(event) if !event.need_rescan() => event,
            Err(error) if !error.paths.is_empty() => return Vec::new(),
            _ => {
                for root in self.roots.values_mut() {
                    root.invalidate();
                }
                return Vec::new();
            }
        };
        if !matches!(
            event.kind,
            EventKind::Remove(_)
                | EventKind::Modify(ModifyKind::Name(RenameMode::From | RenameMode::Any))
        ) {
            return Vec::new();
        }

        // Notify can remove explicit descendants while retiring a native
        // subtree. They do not get an event on their own directory inode.
        let mut lost = Vec::new();
        let mut seen = HashSet::new();
        for path in &event.paths {
            for (root_path, root) in self
                .roots
                .range_mut::<Path, _>((Bound::Included(path.as_path()), Bound::Unbounded))
                .take_while(|(root, _)| root.starts_with(path))
            {
                root.invalidate();
                if root_path != path && !std::mem::replace(&mut root.recovery_pending, true) {
                    for registration in &root.registrations {
                        if seen.insert(Arc::as_ptr(&registration.subscriber)) {
                            lost.push((
                                registration.subscriber.clone(),
                                registration
                                    .relative_path
                                    .as_ref()
                                    .unwrap_or(root_path)
                                    .clone(),
                            ));
                        }
                    }
                }
            }
        }
        lost
    }

    fn failed_expansion(&mut self, already_notified: &[Destination]) -> Vec<Arc<Subscriber>> {
        // A quota failure stops notify's entire pending recursive expansion
        // batch. An unrelated tree may have been skipped without its own error.
        let mut seen: HashSet<_> = already_notified
            .iter()
            .map(|target| Arc::as_ptr(&target.subscriber))
            .collect();
        let mut skipped = Vec::new();
        for root in self.roots.values_mut() {
            let mut recursive = false;
            for registration in &root.registrations {
                if registration.mode == RecursiveMode::Recursive {
                    recursive = true;
                    if seen.insert(Arc::as_ptr(&registration.subscriber)) {
                        skipped.push(registration.subscriber.clone());
                    }
                }
            }
            if recursive {
                root.invalidate();
            }
        }
        skipped
    }
}

fn dispatch(routes: &Mutex<Routes>, event: Result<Event>) {
    let (paths, kind) = match &event {
        Ok(event) => (&event.paths, Some(event.kind)),
        Err(error) => (&error.paths, None),
    };
    let quota = event
        .as_ref()
        .is_err_and(|error| matches!(error.kind, ErrorKind::MaxFilesWatch));
    let (destinations, invalidated, skipped) = {
        let mut routes = routes.lock().unwrap_or_else(|p| p.into_inner());
        let destinations = routes.destinations(paths, kind, quota);
        let invalidated = routes.invalidated(&event);
        let skipped = if quota {
            routes.failed_expansion(&destinations)
        } else {
            Vec::new()
        };
        (destinations, invalidated, skipped)
    };
    deliver(destinations, event);
    for (subscriber, path) in invalidated {
        subscriber.send(Err(Error::watch_not_found().add_path(path)));
    }
    for subscriber in skipped {
        subscriber.send(Err(Error::new(ErrorKind::MaxFilesWatch)));
    }
}

fn deliver(mut destinations: Vec<Destination>, event: Result<Event>) {
    let Some(last) = destinations.pop() else {
        return;
    };
    for destination in destinations {
        let copy = match &event {
            Ok(event) => Ok(event.clone()),
            Err(error) => Err(copy_error(error)),
        };
        send(destination, copy);
    }
    send(last, event);
}

fn send(destination: Destination, mut event: Result<Event>) {
    let paths = match &mut event {
        Ok(event) => &mut event.paths,
        Err(error) => &mut error.paths,
    };
    for (index, path) in destination.rewrites {
        paths[index] = path;
    }
    destination.subscriber.send(event);
}

// Notify errors can include an io::Error, which isn't Clone. Preserve
// MaxFilesWatch in particular: Git uses it to give metadata watch priority.
fn copy_error(source: &Error) -> Error {
    let kind = match &source.kind {
        ErrorKind::Generic(text) => ErrorKind::Generic(text.clone()),
        ErrorKind::Io(error) => ErrorKind::Io(error.raw_os_error().map_or_else(
            || io::Error::new(error.kind(), error.to_string()),
            io::Error::from_raw_os_error,
        )),
        ErrorKind::PathNotFound => ErrorKind::PathNotFound,
        ErrorKind::WatchNotFound => ErrorKind::WatchNotFound,
        ErrorKind::InvalidConfig(config) => ErrorKind::InvalidConfig(config.clone()),
        ErrorKind::MaxFilesWatch => ErrorKind::MaxFilesWatch,
        ErrorKind::WatchStartFailed => ErrorKind::WatchStartFailed,
        _ => ErrorKind::Generic(source.to_string()),
    };
    Error::new(kind).set_paths(source.paths.clone())
}

struct Service {
    native: Mutex<RecommendedWatcher>,
    routes: Arc<Mutex<Routes>>,
}

impl Service {
    fn shared() -> Result<Arc<Self>> {
        static SERVICE: Mutex<Option<Arc<Service>>> = Mutex::new(None);
        let mut shared = SERVICE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(service) = shared.as_ref() {
            return Ok(service.clone());
        }
        let routes = Arc::new(Mutex::new(Routes::default()));
        let deliveries = routes.clone();
        let native = RecommendedWatcher::new(
            move |event| dispatch(&deliveries, event),
            Config::default().with_event_kinds(EVENT_KINDS),
        )?;
        let service = Arc::new(Self {
            native: Mutex::new(native),
            routes,
        });
        *shared = Some(service.clone());
        Ok(service)
    }

    fn coverage_changed(&self, path: PathBuf, except: &Arc<Subscriber>, result: Result<()>) {
        let mut destinations = self
            .routes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .destinations(std::slice::from_ref(&path), None, false);
        destinations.retain(|destination| !Arc::ptr_eq(&destination.subscriber, except));
        let event = match result {
            Ok(()) => Ok(Event::new(EventKind::Other)
                .set_flag(Flag::Rescan)
                .add_path(path)),
            Err(error) => Err(error.set_paths(vec![path])),
        };
        deliver(destinations, event);
    }
}

fn absolute(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_owned())
    } else {
        Ok(std::env::current_dir().map_err(Error::io)?.join(path))
    }
}

fn strongest(registrations: &[Registration]) -> Option<RecursiveMode> {
    registrations.first().map(|_| {
        if registrations
            .iter()
            .any(|registration| registration.mode == RecursiveMode::Recursive)
        {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        }
    })
}

/// A notify subscription. Its callback must signal and return without
/// waiting for a watch registration or removal.
pub struct PathWatcher {
    service: Arc<Service>,
    subscriber: Arc<Subscriber>,
    paths: HashSet<PathBuf>,
}

enum Release {
    Unwatch,
    Downgrade,
}

impl PathWatcher {
    // Take the native mutex before updating routes. The notify thread never
    // takes it and route guards never span a call into notify, which waits
    // synchronously for that thread to apply each registration.
    fn remove(&self, routes: &mut Routes, path: &Path) -> Option<Release> {
        let root = routes.roots.get_mut(path)?;
        let before = strongest(&root.registrations);
        root.registrations
            .retain(|entry| !Arc::ptr_eq(&entry.subscriber, &self.subscriber));
        let after = strongest(&root.registrations);
        if after.is_none() {
            routes.roots.remove(path);
            Some(Release::Unwatch)
        } else if after != before {
            root.identity = None;
            Some(Release::Downgrade)
        } else {
            None
        }
    }
}

impl Watcher for PathWatcher {
    fn new<F: EventHandler>(handler: F, config: Config) -> Result<Self> {
        if !config.follow_symlinks() || !EVENT_KINDS.contains(config.event_kinds()) {
            return Err(Error::invalid_config(&config));
        }
        Ok(Self {
            service: Service::shared()?,
            subscriber: Arc::new(Subscriber {
                kinds: config.event_kinds(),
                callback: Mutex::new(Box::new(handler)),
            }),
            paths: HashSet::new(),
        })
    }

    fn watch(&mut self, path: &Path, mode: RecursiveMode) -> Result<()> {
        let absolute = absolute(path)?;
        let mut native = self
            .service
            .native
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (previous, combined, installed, invalidation, retired) = {
            let mut routes = self
                .service
                .routes
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let root = routes.roots.entry(absolute.clone()).or_default();
            let previous = strongest(&root.registrations);
            // Install the route before notify handles AddWatch. Its next
            // event may invalidate this path even before we get the reply.
            let retired = root.put(Registration {
                subscriber: self.subscriber.clone(),
                mode,
                relative_path: (!path.is_absolute()).then(|| path.to_owned()),
            });
            let combined = strongest(&root.registrations).expect("a subscriber was registered");
            (
                previous,
                combined,
                root.identity,
                root.invalidation,
                retired,
            )
        };

        let mode_changed = previous.is_some_and(|previous| previous != combined);
        let before = Identity::of(&absolute);
        // Joining an intact root in nonrecursive mode needs only that
        // directory. In particular, it cannot fail on a recursive walk.
        let reusing = mode == RecursiveMode::NonRecursive
            && !mode_changed
            && installed.is_some()
            && installed == before;
        let mut result = if reusing {
            Ok(())
        } else {
            native.watch(&absolute, combined)
        };
        let after = if reusing {
            before
        } else if result.is_ok() {
            Identity::of(&absolute)
        } else {
            None
        };
        let mut routes = self
            .service
            .routes
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let root = routes
            .roots
            .get_mut(&absolute)
            .expect("the route is staged");
        if result.is_ok()
            && (root.invalidation != invalidation || before != after || after.is_none())
        {
            result = Err(Error::generic("watch coverage changed during registration")
                .add_path(path.to_owned()));
        }

        let coverage = if let Err(error) = &result {
            root.invalidate();
            if let Some(retired) = retired {
                root.put(retired);
            } else {
                root.registrations
                    .retain(|entry| !Arc::ptr_eq(&entry.subscriber, &self.subscriber));
            }
            if root.registrations.is_empty() {
                routes.roots.remove(&absolute);
            }
            drop(routes);
            match previous {
                Some(previous) if mode_changed => Some(native.watch(&absolute, previous)),
                Some(_) => Some(Err(copy_error(error))),
                None => {
                    // A failed recursive registration can leave a partial tree.
                    let _ = native.unwatch(&absolute);
                    None
                }
            }
        } else {
            root.identity = after;
            root.recovery_pending = false;
            drop(routes);
            self.paths.insert(absolute.clone());
            let rebound = installed.is_some() && before != installed;
            (mode_changed || rebound).then_some(Ok(()))
        };
        drop(native);
        if let Some(coverage) = coverage {
            // Replacing a native watch can leave a gap for other subscribers.
            self.service
                .coverage_changed(absolute, &self.subscriber, coverage);
        }
        result
    }

    fn unwatch(&mut self, path: &Path) -> Result<()> {
        let absolute = absolute(path)?;
        if !self.paths.remove(&absolute) {
            return Err(Error::watch_not_found().add_path(path.to_owned()));
        }
        let mut native = self
            .service
            .native
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let operation = self.remove(
            &mut self
                .service
                .routes
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
            &absolute,
        );
        match operation {
            Some(Release::Unwatch) => native.unwatch(&absolute),
            Some(Release::Downgrade) => {
                let result = native.watch(&absolute, RecursiveMode::NonRecursive);
                let coverage = result.as_ref().map(|_| ()).map_err(copy_error);
                drop(native);
                self.service
                    .coverage_changed(absolute, &self.subscriber, coverage);
                result
            }
            None => Ok(()),
        }
    }

    fn kind() -> WatcherKind {
        RecommendedWatcher::kind()
    }
}

impl Drop for PathWatcher {
    fn drop(&mut self) {
        if self.paths.is_empty() {
            return;
        }
        let mut native = self
            .service
            .native
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let operations = {
            let mut routes = self
                .service
                .routes
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            self.paths
                .iter()
                .filter_map(|path| self.remove(&mut routes, path).map(|op| (path, op)))
                .collect::<Vec<_>>()
        };
        let mut coverage = Vec::new();
        // Missing watches are normal after a subtree is moved or deleted.
        // Bound each retry's suffix so a large deletion cannot make cleanup
        // quadratic in the repository monitor's registrations.
        for batch in operations.chunks(64) {
            let mut pending = batch
                .iter()
                .map(|(path, op)| match op {
                    Release::Unwatch => PathOp::unwatch(path.as_path()),
                    Release::Downgrade => PathOp::watch_non_recursive(path.as_path()),
                })
                .collect::<Vec<_>>();
            let mut failed = BTreeMap::new();
            while !pending.is_empty() {
                match native.update_paths(pending) {
                    Ok(()) => break,
                    Err(error) if error.origin.is_some() => {
                        if let Some(PathOp::Watch(path, _)) = error.origin {
                            failed.insert(path, error.source);
                        }
                        pending = error.remaining;
                    }
                    Err(error) => {
                        for (path, op) in batch {
                            if matches!(op, Release::Downgrade) {
                                failed.insert((*path).clone(), copy_error(&error.source));
                            }
                        }
                        break;
                    }
                }
            }
            for (path, op) in batch {
                if matches!(op, Release::Downgrade) {
                    let result = failed.remove(path.as_path()).map_or(Ok(()), Err);
                    coverage.push(((*path).clone(), result));
                }
            }
        }
        drop(native);
        for (path, result) in coverage {
            self.service
                .coverage_changed(path, &self.subscriber, result);
        }
    }
}

#[cfg(test)]
mod tests;
