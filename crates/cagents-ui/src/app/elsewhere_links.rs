//! Which projects of the person's computers are listed as one (#5592).
//!
//! Projects that are certainly clones of one repository are matched, by what
//! each computer tells of its own ([`elsewhere_origins`]). The person links a
//! project on another computer with any here, and takes two apart again, for
//! good. What they said is kept on this computer, in [`project_catalog`], by
//! each project's device ID and path, so linking asks no other computer
//! anything. Being listed together changes only where rows are: each still
//! acts on its own computer.
//!
//! [`elsewhere_origins`]: super::elsewhere_origins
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
    project_catalog::{self, CatalogError, Checkout, Location},
    sidebar::{ElsewhereFocus, ElsewhereJoin, ElsewhereKey, ElsewhereProject},
};

use super::*;
use super::{
    elsewhere_origins::{self, Origins},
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
    /// What each computer tells of where its projects come from.
    pub(super) origins: Origins,
    /// The list that the computers asked for them were last chosen for.
    asked_for: Option<AskedFor>,
}

/// The list's revision, this window's computer, and whether the links can be
/// read: without them nobody knows what the person keeps apart.
type AskedFor = (u64, Option<DeviceId>, bool);

/// Which projects are listed together, as read from the links and what the
/// computers told.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Listed {
    groups: Vec<BTreeSet<Location>>,
    /// Those whose history would tell whether they belong together.
    needed: BTreeSet<Location>,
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
    from: Left,
}

/// What a project was taken away from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Left {
    partner: Partner,
    /// Whether the person had linked the two, rather than both being clones
    /// of one repository.
    linked: bool,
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
        /// One the window has it with, which the links may not know of.
        with: Option<Partner>,
    },
    /// No longer kept apart from this project, which it was matched with.
    Again(Partner),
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
        listed: Result<Listed, String>,
    },
    Origins(elsewhere_origins::Arrived),
    Saved(Box<Change>, Result<Option<Left>, Failure>),
    Undo,
}

impl Event {
    /// Whether it changes only the rows of other computers, which it sets
    /// itself.
    pub(super) fn is_background(&self) -> bool {
        matches!(
            self.0,
            Told::Changed(_) | Told::Read { .. } | Told::Origins(_)
        )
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
        let evidence = self.origins.evidence();
        cosmic::task::future(async move {
            let id = watch.id();
            let (armed, listed) = tokio::task::spawn_blocking(move || {
                let observed: Vec<Checkout> = evidence
                    .iter()
                    .flat_map(|told| told.iter().cloned())
                    .collect();
                arm_and_load(project_catalog::path(), armed, &watch, &observed)
            })
            .await
            .unwrap_or_else(|error| (armed, Err(std::io::Error::other(error))));
            message(Told::Read {
                watch: id,
                answers,
                armed,
                listed: listed.map_err(|error| error.to_string()),
            })
        })
    }

    fn subscription(&self) -> Option<Subscription<Message>> {
        let watch = self.watch.as_ref()?;
        let origins = self.origins.subscriptions().into_iter();
        Some(Subscription::batch(
            std::iter::once(Subscription::run_with(Changes(watch.clone()), changes))
                .chain(origins.map(|told| told.map(|arrived| message(Told::Origins(arrived))))),
        ))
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
    observed: &[Checkout],
) -> (bool, std::io::Result<Listed>) {
    let path = match path {
        Ok(path) => path,
        Err(error) => return (armed, Err(error)),
    };
    // First, so that no change falls between the two.
    if !armed {
        watch.arm(watched(&path));
    }
    (true, load(&path, observed))
}

fn load(path: &Path, observed: &[Checkout]) -> std::io::Result<Listed> {
    let catalog = project_catalog::load(path)?;
    Ok(Listed {
        groups: catalog.groups(observed),
        needed: catalog.needs_history(observed),
    })
}

/// Saves `change`, and says what it took the project away from.
fn save(path: &Path, change: &Change) -> Result<Option<Left>, Failure> {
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
        Wanted::Alone { here, with, .. } => {
            let linked = catalog.claimed(location).and_then(|project| {
                let others = || project.locations().filter(|at| *at != location);
                let at = others()
                    .find(|at| Some(at.device) == *here)
                    .or_else(|| others().next())?;
                Some(Left {
                    partner: Partner {
                        at: at.clone(),
                        name: project.name.clone(),
                    },
                    linked: true,
                })
            });
            let matched = || {
                with.clone().map(|partner| Left {
                    partner,
                    linked: false,
                })
            };
            let Some(from) = linked.or_else(matched) else {
                return Ok(None);
            };
            catalog.separate(location, &from.partner.at)?;
            Ok(Some(from))
        }
        Wanted::Again(partner) => {
            catalog.forget_separation(location, &partner.at);
            Ok(None)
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

/// What each of `projects` is listed with, if it is in a group at all: a
/// partner that isn't listed now can still be separated. `here` is this window's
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
        let forgot = self.ask_for_origins();
        let read = if self.elsewhere_links.watch.is_none() {
            // The experiment may have been turned on since the window opened.
            crate::device::offer_local_identity();
            self.elsewhere_links.read()
        } else if forgot {
            self.elsewhere_links.read()
        } else {
            Task::none()
        };
        self.place_linked_projects();
        read
    }

    /// Has each listed computer that answers, and this window's own, say where
    /// its projects come from. What one no longer listed told is forgotten,
    /// and the answer is whether any was.
    fn ask_for_origins(&mut self) -> bool {
        let links = &self.elsewhere_links;
        let listed = &self.sidebar_model.elsewhere;
        let now = (
            sidebar::SharedRevisioned::revision(listed),
            links.here,
            links.unreadable,
        );
        if links.asked_for == Some(now) {
            return false;
        }
        let mut endpoints = if links.unreadable {
            Vec::new()
        } else {
            self.answering_elsewhere()
        };
        // This computer's projects matter only beside another's.
        let own = crate::device::registry().primary();
        if !endpoints.is_empty() {
            endpoints.push(own);
        }
        let links = &mut self.elsewhere_links;
        links.asked_for = Some(now);
        links.origins.ask(&endpoints, own);
        links
            .origins
            .keep(links.here, &self.sidebar_model.elsewhere)
    }

    /// Lists each project with those it belongs with. Rows move only while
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
                listed,
            } if self.elsewhere_links.is(watch) => {
                self.elsewhere_links.armed = armed;
                let outrun = std::mem::take(&mut self.elsewhere_links.reading) == Reading::Outrun;
                self.elsewhere_links.asked |= answers;
                self.links_read(listed);
                if outrun {
                    self.elsewhere_links.read()
                } else {
                    Task::none()
                }
            }
            Told::Origins(arrived) => {
                if self.elsewhere_links.origins.hear(arrived) {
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

    fn links_read(&mut self, listed: Result<Listed, String>) {
        match listed {
            Ok(Listed { groups, needed }) => {
                if std::mem::take(&mut self.elsewhere_links.unreadable) {
                    self.resolve_notice(NoticeKey::ProjectLinks);
                }
                let links = &mut self.elsewhere_links;
                links.origins.want(needed);
                if links.groups != groups {
                    links.groups = groups;
                    links.owed = true;
                }
            }
            // The rows stay as they are: what was listed together is still so.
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
                        format!(
                            "cagents can’t read which projects you joined or separated, so {shown}."
                        ),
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

    /// One of those the project at `location` is listed with now, this
    /// window's own before another.
    fn partner_of(&self, location: &Location) -> Option<Partner> {
        let links = &self.elsewhere_links;
        let group = links.groups.iter().find(|group| group.contains(location))?;
        let others = || group.iter().filter(|at| *at != location);
        let at = others()
            .find(|at| Some(at.device) == links.here)
            .or_else(|| others().next())?;
        let name = if Some(at.device) == links.here {
            self.sidebar_model
                .projects
                .iter()
                .find(|own| own.repository == at.path)
                .map(|own| own.name.clone())
        } else {
            self.listed_at(at).map(|row| row.name.clone())
        };
        Some(Partner {
            at: at.clone(),
            // One that isn't listed now has no other name here.
            name: name.unwrap_or_else(|| {
                at.path.file_name().map_or_else(
                    || at.path.display().to_string(),
                    |name| name.to_string_lossy().into_owned(),
                )
            }),
        })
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

    /// Lists the project at `location` on its own from now on.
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
            to: Wanted::Alone {
                here: self.elsewhere_links.here,
                shown,
                with: self.partner_of(&location),
            },
            location,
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
            from: Left { partner, linked },
        }) = self.elsewhere_links.separated.take()
        else {
            return Task::none();
        };
        let to = if linked {
            let place = if self.elsewhere_links.here == Some(partner.at.device) {
                self.lists_here(&partner.at.path).then(|| "here".into())
            } else {
                self.listed_at(&partner.at)
                    .map(|project| format!("on {}", mentioned(&project.computer.target)))
            };
            Wanted::With {
                partner,
                place,
                listed: self.listed_on(location.device),
            }
        } else {
            Wanted::Again(partner)
        };
        save_soon(Change {
            to,
            location,
            name,
            device,
        })
    }

    fn link_saved(
        &mut self,
        change: Change,
        saved: Result<Option<Left>, Failure>,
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
            // Whether they still match is known only once the links are read.
            Wanted::Again(_) => {
                self.status = Some(TransientNotice::success(
                    Raised::Asked,
                    format!("{name} on {device} can be shown with its other copies again."),
                ));
            }
            Wanted::Alone { shown, .. } => {
                let said = if shown {
                    format!("{name} on {device} has its own row again.")
                } else {
                    format!("{name} on {device} is no longer joined with another project.")
                };
                let notice = TransientNotice::success(
                    Raised::Asked,
                    if from.is_some() {
                        format!("{said} cagents won’t join it again by itself.")
                    } else {
                        said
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
        (Failure::Unsaved(reason), Wanted::Again(_)) => warning(format!(
            "Couldn’t undo that. {name} on {device} is still listed separately."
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
