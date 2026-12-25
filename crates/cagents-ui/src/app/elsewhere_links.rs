//! Which projects of the person's computers they list as one (#5592).
//!
//! The person links a project on another computer with one here, and takes
//! the two apart again. What they said is kept on this computer, in
//! [`project_catalog`], by each project's device ID and path, so linking asks
//! no other computer anything. A link changes only where rows are listed:
//! each still acts on its own computer.
//!
//! Nothing is read, watched or kept while the window lists no other computer.

use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    device::DeviceId,
    file_watch::{FileWatch, Target},
    project_catalog::{self, CatalogError, Location},
    sidebar::{ElsewhereFocus, ElsewhereJoin, ElsewhereKey, ElsewhereProject},
};

use super::*;
use super::{
    elsewhere_ui::mentioned,
    notice_row::NoticeAction,
    notices::{NoticeKey, Raised, TransientNotice},
};

/// The focus identity of what the notice of a separation offers.
const UNDO_ID: &str = "chrome.notices.undo-separation";

#[derive(Debug, Default)]
pub(super) struct Links {
    /// This window's computer, by the ID its daemon last gave.
    pub(super) here: Option<DeviceId>,
    /// The projects listed together, as last read.
    groups: Vec<BTreeSet<Location>>,
    /// Hears when any window changes them. The rest is kept only with it.
    watch: Option<FileWatch>,
    /// Whether it watches the file yet: no read may have found where that is.
    armed: bool,
    reading: Reading,
    /// The person changed a link here, and no read begun since shows it.
    answers: bool,
    /// The last read failed, which was said.
    unreadable: bool,
    /// The rows may not be where the links put them.
    pub(super) owed: bool,
    /// That is also so for a link the person just changed here, which shows
    /// at once, under the pointer too.
    asked: bool,
    /// What the notice of the last separation can undo.
    separated: Option<Separated>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Reading {
    #[default]
    No,
    Yes,
    /// Something changed since the read began, so another follows it.
    Outrun,
}

/// A project that was listed with others, by whichever checkout stands for
/// them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Partner {
    at: Location,
    name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Separated {
    location: Location,
    name: String,
    device: String,
    from: Partner,
}

/// A change to the links that the person asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// The project on another computer, its name, and that computer's inside
    /// a sentence.
    location: Location,
    name: String,
    device: String,
    to: Wanted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Wanted {
    /// Joined with this project.
    With {
        partner: Partner,
        /// Where that one is, "here" or "on fw16", or `None` while the window
        /// doesn't list it.
        place: Option<String>,
        /// The projects the window lists of the computer of the one that
        /// joins. A copy there that is no longer among them gives way to it:
        /// nobody could separate what they can't see.
        listed: Vec<PathBuf>,
    },
    /// Joined with nothing. Of those it is with, the one on this computer is
    /// who it goes back to.
    Alone {
        here: Option<DeviceId>,
        /// Whether the window shows it with another.
        shown: bool,
    },
}

/// Why a change was not saved.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Failure {
    Refused(Taken),
    Unsaved(String),
}

/// What the catalog refuses a change for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Taken {
    /// The project it would go with shows another copy from that computer.
    Computer,
    /// It is listed with another project.
    Project,
    /// The catalog is full.
    Room,
}

#[derive(Debug, Clone)]
pub struct Event(Told);

#[derive(Debug, Clone)]
enum Told {
    /// The file behind the links changed, says watch `0`.
    Changed(uuid::Uuid),
    /// A read that watch `watch` began.
    Read {
        watch: uuid::Uuid,
        /// Whether it began after the person changed a link here.
        answers: bool,
        /// Whether the watch watches the file.
        armed: bool,
        groups: Result<Vec<BTreeSet<Location>>, String>,
    },
    Saved(Box<Change>, Result<Option<Partner>, Failure>),
    Undo,
}

impl Event {
    /// Whether it changes only the rows of other computers, which it sets
    /// itself.
    pub(super) fn is_background(&self) -> bool {
        matches!(self.0, Told::Changed(_) | Told::Read { .. })
    }
}

fn message(told: Told) -> Message {
    Message::ElsewhereLinks(Event(told))
}

impl Links {
    fn is(&self, id: uuid::Uuid) -> bool {
        self.watch.as_ref().is_some_and(|watch| watch.id() == id)
    }

    /// Reads the links, one read at a time.
    fn read(&mut self) -> Task<Message> {
        if self.reading != Reading::No {
            self.reading = Reading::Outrun;
            return Task::none();
        }
        self.reading = Reading::Yes;
        let answers = std::mem::take(&mut self.answers);
        let armed = self.armed;
        let watch = self.watch.get_or_insert_with(FileWatch::here).clone();
        cosmic::task::future(async move {
            let id = watch.id();
            let (armed, groups) = tokio::task::spawn_blocking(move || {
                arm_and_load(project_catalog::path(), armed, &watch)
            })
            .await
            .unwrap_or_else(|error| (armed, Err(std::io::Error::other(error))));
            message(Told::Read {
                watch: id,
                answers,
                armed,
                groups: groups.map_err(|error| error.to_string()),
            })
        })
    }

    fn subscription(&self) -> Option<Subscription<Message>> {
        let watch = self.watch.as_ref()?;
        Some(Subscription::run_with(Changes(watch.clone()), changes))
    }
}

/// The file at `path`, and the one it links to: a symlinked configuration
/// changes there.
fn watched(path: &Path) -> Vec<Target> {
    let mut targets = vec![Target::File(path.to_owned())];
    targets.extend(
        path.canonicalize()
            .ok()
            .filter(|target| target != path)
            .map(Target::File),
    );
    targets
}

/// Reads the file at `path`, watching it unless `armed`, and says whether it
/// is watched now: not while nobody knows where it is, so the next read tries
/// again.
fn arm_and_load(
    path: std::io::Result<PathBuf>,
    armed: bool,
    watch: &FileWatch,
) -> (bool, std::io::Result<Vec<BTreeSet<Location>>>) {
    let path = match path {
        Ok(path) => path,
        Err(error) => return (armed, Err(error)),
    };
    // First, so that no change falls between the two.
    if !armed {
        watch.arm(watched(&path));
    }
    (true, load(&path))
}

fn load(path: &Path) -> std::io::Result<Vec<BTreeSet<Location>>> {
    // Only what the person linked is listed together.
    Ok(project_catalog::load(path)?.groups(&[]))
}

/// Saves `change`, and says what it took the project away from.
fn save(path: &Path, change: &Change) -> Result<Option<Partner>, Failure> {
    let location = &change.location;
    project_catalog::update(path, |catalog| match &change.to {
        Wanted::With {
            partner, listed, ..
        } => {
            let copy = catalog
                .claimed(&partner.at)
                .and_then(|project| project.location_on(location.device))
                .cloned();
            // Another window may have done it first.
            if copy.as_ref() == Some(location) {
                return Ok(None);
            }
            if let Some(copy) = copy
                && copy != partner.at
                // Without the one that joins, the list isn't that computer's.
                && listed.contains(&location.path)
                && !listed.contains(&copy.path)
            {
                catalog.separate(&copy, &partner.at)?;
            }
            catalog.add_location(&partner.at, &partner.name, location.clone())?;
            Ok(None)
        }
        Wanted::Alone { here, .. } => {
            let Some(project) = catalog.claimed(location) else {
                return Ok(None);
            };
            let others = || project.locations().filter(|at| *at != location);
            let Some(at) = others()
                .find(|at| Some(at.device) == *here)
                .or_else(|| others().next())
            else {
                return Ok(None);
            };
            let from = Partner {
                at: at.clone(),
                name: project.name.clone(),
            };
            catalog.separate(location, &from.at)?;
            Ok(Some(from))
        }
    })
    .map_err(|error| Failure::Unsaved(error.to_string()))?
    .map_err(|error| match error {
        CatalogError::DeviceTaken => Failure::Refused(Taken::Computer),
        CatalogError::LocationTaken => Failure::Refused(Taken::Project),
        CatalogError::Full | CatalogError::OutOfRoom => Failure::Refused(Taken::Room),
        error => Failure::Unsaved(error.to_string()),
    })
}

/// What each of `projects` is listed with, if it is linked at all: a partner
/// that isn't listed now can still be separated. `here` is this window's
/// computer.
fn joins(
    groups: &[BTreeSet<Location>],
    here: Option<DeviceId>,
    projects: &[Arc<ElsewhereProject>],
) -> Vec<Option<ElsewhereJoin>> {
    let group_of: HashMap<(DeviceId, &Path), usize> = groups
        .iter()
        .enumerate()
        .flat_map(|(group, locations)| {
            locations
                .iter()
                .map(move |at| ((at.device, at.path.as_path()), group))
        })
        .collect();
    let of = |project: &ElsewhereProject| {
        group_of
            .get(&(project.link?, project.repository.as_path()))
            .copied()
    };
    let mut listed = HashMap::<usize, (ElsewhereKey, usize)>::new();
    for project in projects {
        if let Some(group) = of(project) {
            listed.entry(group).or_insert_with(|| (project.key(), 0)).1 += 1;
        }
    }
    projects
        .iter()
        .map(|project| {
            let group = of(project)?;
            let own = groups[group]
                .iter()
                .find(|at| Some(at.device) == here)
                .map(|at| at.path.clone());
            let (first, count) = listed.get(&group)?;
            Some(ElsewhereJoin {
                here: own,
                first: first.clone(),
                shared: *count > 1,
            })
        })
        .collect()
}

#[derive(Clone)]
struct Changes(FileWatch);

impl std::hash::Hash for Changes {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.id().hash(state);
    }
}

/// Holds only the receiver, so it ends when the watch is dropped.
fn changes(watch: &Changes) -> impl cosmic::iced::futures::Stream<Item = Message> + use<> {
    let id = watch.0.id();
    cosmic::iced::futures::stream::unfold(watch.0.receiver(), move |receiver| async move {
        receiver.recv().await.ok()?;
        Some((message(Told::Changed(id)), receiver))
    })
}

impl Cagents {
    pub(super) fn elsewhere_links_subscription(&self) -> Option<Subscription<Message>> {
        self.elsewhere_links.subscription()
    }

    /// Run after every update: keeps the links while the window lists another
    /// computer, and puts its rows where they say.
    pub(super) fn settle_elsewhere_links(&mut self) -> Task<Message> {
        if self.sidebar_model.elsewhere.is_empty() {
            if self.elsewhere_links.watch.is_some() {
                self.elsewhere_links = Links::default();
                self.resolve_notice(NoticeKey::ProjectLinks);
                self.resolve_notice(NoticeKey::ProjectSeparated);
            }
            return Task::none();
        }
        let here = crate::device::registry().primary().device_id();
        if self.elsewhere_links.here != here {
            self.elsewhere_links.here = here;
            self.relist_elsewhere(|_| false);
            self.elsewhere_links.owed = true;
        }
        let read = if self.elsewhere_links.watch.is_none() {
            // The experiment may have been turned on since the window opened.
            crate::device::offer_local_identity();
            self.elsewhere_links.read()
        } else {
            Task::none()
        };
        self.place_linked_projects();
        read
    }

    /// Lists each project with those it is linked with. Rows move only while
    /// the pointer isn't over them, or because the person just asked.
    fn place_linked_projects(&mut self) {
        let links = &mut self.elsewhere_links;
        if !links.owed {
            links.asked = false;
            return;
        }
        if self.sidebar_state.list_held() && !links.asked {
            return;
        }
        links.owed = false;
        links.asked = false;
        let listed = &self.sidebar_model.elsewhere;
        let moved: Vec<_> = joins(&links.groups, links.here, listed)
            .into_iter()
            .enumerate()
            .filter(|(index, join)| listed[*index].joined != *join)
            .collect();
        if moved.is_empty() {
            return;
        }
        let elsewhere: &mut Vec<_> = &mut self.sidebar_model.elsewhere;
        for (index, join) in moved {
            Arc::make_mut(&mut elsewhere[index]).joined = join;
        }
        self.follow_sidebar_list();
    }

    pub(super) fn update_elsewhere_links(&mut self, event: Event) -> Task<Message> {
        match event.0 {
            Told::Changed(watch) if self.elsewhere_links.is(watch) => self.elsewhere_links.read(),
            Told::Read {
                watch,
                answers,
                armed,
                groups,
            } if self.elsewhere_links.is(watch) => {
                self.elsewhere_links.armed = armed;
                let outrun = std::mem::take(&mut self.elsewhere_links.reading) == Reading::Outrun;
                self.elsewhere_links.asked |= answers;
                self.links_read(groups);
                if outrun {
                    self.elsewhere_links.read()
                } else {
                    Task::none()
                }
            }
            // The window stopped listing other computers meanwhile.
            Told::Changed(_) | Told::Read { .. } => Task::none(),
            Told::Saved(change, saved) => self.link_saved(*change, saved),
            Told::Undo => self.undo_separation(),
        }
    }

    fn links_read(&mut self, groups: Result<Vec<BTreeSet<Location>>, String>) {
        match groups {
            Ok(groups) => {
                if std::mem::take(&mut self.elsewhere_links.unreadable) {
                    self.resolve_notice(NoticeKey::ProjectLinks);
                }
                let links = &mut self.elsewhere_links;
                if links.groups != groups {
                    links.groups = groups;
                    links.owed = true;
                }
            }
            // The rows stay as they are: what the person linked is still so.
            Err(error) => {
                if std::mem::replace(&mut self.elsewhere_links.unreadable, true) {
                    return;
                }
                let shown = if self.elsewhere_links.groups.is_empty() {
                    "it shows each on its own"
                } else {
                    "it shows them as they were"
                };
                let file = project_catalog::path()
                    .map_or_else(|_| String::new(), |path| format!("\n{}", path.display()));
                self.status = Some(
                    TransientNotice::warning(
                        Raised::Background,
                        format!("cagents can’t read which projects you joined, so {shown}."),
                    )
                    .with_details(format!("{}{file}", crate::ui_controls::sentence(&error)))
                    .with_key(NoticeKey::ProjectLinks),
                );
            }
        }
    }

    /// The row for the project at `location`, while its computer still goes
    /// by that ID.
    fn listed_at(&self, location: &Location) -> Option<&ElsewhereProject> {
        self.sidebar_model
            .elsewhere
            .iter()
            .find(|project| {
                project.link == Some(location.device) && project.repository == location.path
            })
            .map(|project| &**project)
    }

    /// The projects listed of the computer `device`.
    fn listed_on(&self, device: DeviceId) -> Vec<PathBuf> {
        self.sidebar_model
            .elsewhere
            .iter()
            .filter(|project| project.link == Some(device))
            .map(|project| project.repository.clone())
            .collect()
    }

    fn lists_here(&self, repository: &Path) -> bool {
        self.sidebar_model
            .projects
            .iter()
            .any(|own| own.repository == repository)
    }

    /// Lists the project at `location` with this window's at `project`.
    pub(super) fn link_elsewhere(&mut self, location: Location, project: &Path) -> Task<Message> {
        let own = self
            .sidebar_model
            .projects
            .iter()
            .find(|own| own.repository == project);
        let (Some(here), Some(own), Some(row)) =
            (self.elsewhere_links.here, own, self.listed_at(&location))
        else {
            return self.refuse_stale_link();
        };
        let change = Change {
            name: row.name.clone(),
            device: mentioned(&row.computer.target).to_owned(),
            to: Wanted::With {
                listed: self.listed_on(location.device),
                partner: Partner {
                    at: Location {
                        device: here,
                        path: own.repository.clone(),
                    },
                    name: own.name.clone(),
                },
                place: Some("here".into()),
            },
            location,
        };
        save_soon(change)
    }

    /// Ends the link of the project at `location`.
    pub(super) fn separate_elsewhere(&mut self, location: Location) -> Task<Message> {
        let Some(row) = self.listed_at(&location) else {
            return self.refuse_stale_link();
        };
        let shown = row.joined.as_ref().is_some_and(|join| {
            join.shared || join.here.as_ref().is_some_and(|own| self.lists_here(own))
        });
        let change = Change {
            name: row.name.clone(),
            device: mentioned(&row.computer.target).to_owned(),
            location,
            to: Wanted::Alone {
                here: self.elsewhere_links.here,
                shown,
            },
        };
        save_soon(change)
    }

    fn refuse_stale_link(&mut self) -> Task<Message> {
        self.status = Some(TransientNotice::warning(
            Raised::Asked,
            "The list changed meanwhile, so nothing was joined or separated.",
        ));
        Task::none()
    }

    fn undo_separation(&mut self) -> Task<Message> {
        self.resolve_notice(NoticeKey::ProjectSeparated);
        let Some(Separated {
            location,
            name,
            device,
            from,
        }) = self.elsewhere_links.separated.take()
        else {
            return Task::none();
        };
        let place = if self.elsewhere_links.here == Some(from.at.device) {
            self.lists_here(&from.at.path).then(|| "here".into())
        } else {
            self.listed_at(&from.at)
                .map(|project| format!("on {}", mentioned(&project.computer.target)))
        };
        save_soon(Change {
            to: Wanted::With {
                partner: from,
                place,
                listed: self.listed_on(location.device),
            },
            location,
            name,
            device,
        })
    }

    fn link_saved(
        &mut self,
        change: Change,
        saved: Result<Option<Partner>, Failure>,
    ) -> Task<Message> {
        let from = match saved {
            Ok(from) => from,
            Err(failure) => {
                self.status = Some(refusal(&change, &failure));
                return Task::none();
            }
        };
        // What an earlier notice offered may no longer be so.
        self.elsewhere_links.separated = None;
        self.resolve_notice(NoticeKey::ProjectSeparated);
        let Change {
            location,
            name,
            device,
            to,
        } = change;
        match to {
            Wanted::With { partner, place, .. } => {
                let partner = partner.name;
                self.status = Some(TransientNotice::success(
                    Raised::Asked,
                    match place {
                        Some(place) => format!(
                            "{name} on {device} is now shown with {partner} {place}. Files and agents stay on their own computers."
                        ),
                        None => format!(
                            "{name} on {device} is joined with {partner} again, which isn’t listed now."
                        ),
                    },
                ));
            }
            Wanted::Alone { shown, .. } => {
                let notice = TransientNotice::success(
                    Raised::Asked,
                    if shown {
                        format!("{name} on {device} has its own row again.")
                    } else {
                        format!("{name} on {device} is no longer joined with another project.")
                    },
                );
                self.status = Some(match from {
                    Some(from) => {
                        self.elsewhere_links.separated = Some(Separated {
                            location,
                            name,
                            device,
                            from,
                        });
                        notice.with_key(NoticeKey::ProjectSeparated)
                    }
                    None => notice,
                });
            }
        }
        if self.elsewhere_links.watch.is_none() {
            // Nothing is listed that the change could show on.
            return Task::none();
        }
        self.elsewhere_links.answers = true;
        self.elsewhere_links.read()
    }

    /// What the notice of a separation offers.
    pub(super) fn separation_undo(&self) -> Option<NoticeAction> {
        self.elsewhere_links.separated.as_ref()?;
        Some(NoticeAction::new(
            "Undo",
            "Join the two projects again",
            UNDO_ID,
            message(Told::Undo),
        ))
    }

    /// Says where to do what a key on another computer's row asked for.
    pub(super) fn refuse_elsewhere_row(&mut self, row: &ElsewhereFocus) {
        let ElsewhereFocus { device, channel } = row;
        self.status = Some(TransientNotice::warning(
            Raised::Asked,
            if *channel {
                format!("This channel is on {device}. Open it to change it.")
            } else {
                format!("This project is on {device}. Open one of its channels to change it.")
            },
        ));
    }
}

fn save_soon(change: Change) -> Task<Message> {
    cosmic::task::future(async move {
        let asked = change.clone();
        let saved = tokio::task::spawn_blocking(move || {
            let path =
                project_catalog::path().map_err(|error| Failure::Unsaved(error.to_string()))?;
            save(&path, &asked)
        })
        .await
        .unwrap_or_else(|error| Err(Failure::Unsaved(error.to_string())));
        message(Told::Saved(Box::new(change), saved))
    })
}

fn refusal(change: &Change, failure: &Failure) -> TransientNotice {
    let Change {
        name, device, to, ..
    } = change;
    let warning = |message: String| TransientNotice::warning(Raised::Asked, message);
    match (failure, to) {
        (Failure::Refused(Taken::Computer), Wanted::With { partner, .. }) => warning(format!(
            "{} already shows a copy from {device}. List that one separately first.",
            partner.name
        )),
        (Failure::Refused(Taken::Project), _) => warning(format!(
            "{name} on {device} is already joined with another project. Separate it first."
        )),
        (Failure::Refused(Taken::Room | Taken::Computer), _) => warning(
            "cagents can’t keep any more joined or separated projects, so nothing changed.".into(),
        ),
        (Failure::Unsaved(reason), Wanted::With { partner, .. }) => warning(format!(
            "Couldn’t join {name} on {device} with {}. Nothing changed.",
            partner.name
        ))
        .with_details(crate::ui_controls::sentence(reason)),
        (Failure::Unsaved(reason), Wanted::Alone { .. }) => warning(format!(
            "Couldn’t separate {name} on {device}. Nothing changed."
        ))
        .with_details(crate::ui_controls::sentence(reason)),
    }
}

#[cfg(test)]
mod tests;
