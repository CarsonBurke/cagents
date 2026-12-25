//! Projects as the person organizes them, each with a checkout on one or more
//! devices.
//!
//! Every daemon keeps its own path-keyed projects. A window that spans devices
//! maps each (device, path) it sees onto a catalog project, so one repository
//! checked out on several devices is listed once. The catalog lives on this
//! computer beside `devices.json` and is written only when a person adds,
//! merges or detaches a location. Until then a project is implicit: each
//! unmapped (device, path) is its own project, with an ID derived from that
//! location, so today's projects need no migration.
//!
//! Resolution never crosses devices: a project's location on a device is the
//! path recorded for that device or nothing.
//!
//! [`Catalog::groups`] says what to list together, from what the person said
//! here and from each checkout's [`origin`].

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::device::DeviceId;

mod grouping;
pub mod origin;
pub use grouping::{Checkout, History};

const FILE_NAME: &str = "project-locations.json";
const MAX_FILE_BYTES: usize = 256 * 1024;
const MAX_PROJECTS: usize = 1024;
const MAX_DECLINED: usize = 1024;

/// A catalog project's stable identity.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CatalogProjectId(Uuid);

impl CatalogProjectId {
    /// The implicit project of a location no catalog entry claims. Stable
    /// across processes, so an implicit project keeps its ID until a person
    /// organizes it.
    pub fn implicit(location: &Location) -> Self {
        let mut hash = Sha256::new();
        hash.update(b"cagents-implicit-project-v1\0");
        hash.update(location.device.to_string().as_bytes());
        hash.update(b"\0");
        hash.update(location.path.as_os_str().as_encoded_bytes());
        let digest = hash.finalize();
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&digest[..16]);
        Self(uuid::Builder::from_custom_bytes(bytes).into_uuid())
    }

    #[cfg(test)]
    fn fresh() -> Self {
        Self(Uuid::new_v4())
    }
}

impl std::fmt::Display for CatalogProjectId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Where a project is checked out on one device.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct Location {
    pub device: DeviceId,
    /// The daemon's project key on that device: an absolute path there.
    pub path: PathBuf,
}

/// A location as the catalog records it, keeping fields a newer build adds,
/// such as its worktrees.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SavedLocation {
    #[serde(flatten)]
    at: Location,
    #[serde(flatten)]
    unknown: BTreeMap<String, serde_json::Value>,
}

impl From<Location> for SavedLocation {
    fn from(at: Location) -> Self {
        Self {
            at,
            unknown: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogProject {
    pub id: CatalogProjectId,
    pub name: String,
    /// At most one per device.
    locations: Vec<SavedLocation>,
    #[serde(flatten)]
    unknown: BTreeMap<String, serde_json::Value>,
}

impl CatalogProject {
    fn implicit(location: &Location, name: &str) -> Self {
        Self {
            id: CatalogProjectId::implicit(location),
            name: name.to_owned(),
            locations: vec![location.clone().into()],
            unknown: BTreeMap::new(),
        }
    }

    pub fn locations(&self) -> impl Iterator<Item = &Location> {
        self.locations.iter().map(|saved| &saved.at)
    }

    /// This project's checkout on `device`. Never another device's path.
    pub fn location_on(&self, device: DeviceId) -> Option<&Location> {
        self.locations().find(|location| location.device == device)
    }

    /// Whether the project's checkouts span more than one device, which is
    /// when its channels name their device.
    pub fn spans_devices(&self) -> bool {
        self.locations.len() > 1
    }

    fn holds(&self, location: &Location) -> bool {
        self.locations().any(|held| held == location)
    }
}

/// A checkout the person took out of a project. It joins none by itself again,
/// whatever its `origin` becomes, until they add it to one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Declined {
    location: Location,
    project: CatalogProjectId,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    #[serde(default)]
    projects: Vec<CatalogProject>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    declined: Vec<Declined>,
    #[serde(flatten)]
    unknown: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CatalogError {
    #[error("That project is no longer in the catalog.")]
    UnknownProject,
    #[error("That project has no checkout on that device.")]
    NoLocation,
    #[error("This project already has a checkout on that device. Detach it first.")]
    DeviceTaken,
    #[error("That checkout belongs to a project on other devices too. Detach it first.")]
    LocationTaken,
    #[error("A project keeps at least one checkout.")]
    LastLocation,
    #[error("Project names are 1 to {MAX_NAME_CHARACTERS} characters.")]
    InvalidName,
    #[error("The catalog holds at most {MAX_PROJECTS} projects.")]
    Full,
    /// Past the bound on separations or on the size of the file, whichever
    /// comes first.
    #[error("The catalog has no room for more joined or separated checkouts.")]
    OutOfRoom,
}

const MAX_NAME_CHARACTERS: usize = 256;

impl Catalog {
    pub fn projects(&self) -> &[CatalogProject] {
        &self.projects
    }

    pub fn project(&self, id: CatalogProjectId) -> Option<&CatalogProject> {
        self.projects.iter().find(|project| project.id == id)
    }

    /// The saved project that claims `location`, if a person organized it.
    pub fn claimed(&self, location: &Location) -> Option<&CatalogProject> {
        self.projects.iter().find(|project| project.holds(location))
    }

    /// The project `location` belongs to: its saved entry, or an implicit
    /// project of its own named `name`.
    pub fn resolve(&self, location: &Location, name: &str) -> CatalogProject {
        self.claimed(location)
            .cloned()
            .unwrap_or_else(|| CatalogProject::implicit(location, name))
    }

    /// Every project the observed locations belong to, each once, in the
    /// order its first location was observed. `observed` pairs each location
    /// with the name its daemon gives it.
    pub fn arrange<'a>(
        &self,
        observed: impl IntoIterator<Item = (&'a Location, &'a str)>,
    ) -> Vec<CatalogProject> {
        let mut seen = std::collections::HashSet::new();
        observed
            .into_iter()
            .map(|(location, name)| self.resolve(location, name))
            .filter(|project| seen.insert(project.id))
            .collect()
    }

    /// The saved entry of the project `anchor` belongs to, saving it first
    /// when implicit under the name its daemon gives it.
    fn entry(&mut self, anchor: &Location, name: &str) -> Result<usize, CatalogError> {
        if let Some(index) = self.projects.iter().position(|p| p.holds(anchor)) {
            return Ok(index);
        }
        if self.projects.len() >= MAX_PROJECTS {
            return Err(CatalogError::Full);
        }
        self.projects.push(CatalogProject::implicit(anchor, name));
        Ok(self.projects.len() - 1)
    }

    /// Add the checkout `location` to the project `anchor` belongs to.
    /// `anchor_name` is the daemon's name for `anchor`, which the project
    /// keeps if this saves it.
    ///
    /// A saved project whose only checkout is `location` is folded in and
    /// its name dropped; the caller confirms that first, naming
    /// [`Catalog::claimed`]. A checkout in a project that spans devices is
    /// refused until it is detached.
    ///
    /// The person's last word counts, so this also forgets that any two of
    /// the project's checkouts were separated.
    pub fn add_location(
        &mut self,
        anchor: &Location,
        anchor_name: &str,
        location: Location,
    ) -> Result<CatalogProjectId, CatalogError> {
        if self
            .resolve(anchor, anchor_name)
            .location_on(location.device)
            .is_some()
        {
            return Err(CatalogError::DeviceTaken);
        }
        // The owner cannot be the anchor's project, which has no checkout
        // on this device.
        let absorbed = match self.projects.iter().position(|p| p.holds(&location)) {
            Some(index) if self.projects[index].spans_devices() => {
                return Err(CatalogError::LocationTaken);
            }
            Some(index) => Some(self.projects.remove(index)),
            None => None,
        };
        // Folding a project in frees the slot a newly saved anchor needs.
        let index = self.entry(anchor, anchor_name)?;
        let project = &mut self.projects[index];
        let absorbed = absorbed.map(|mut absorbed| {
            project.locations.push(absorbed.locations.remove(0));
            absorbed.id
        });
        if absorbed.is_none() {
            project.locations.push(location.clone().into());
        }
        let id = project.id;
        let members: Vec<Location> = project.locations().cloned().collect();
        let projects: Vec<CatalogProjectId> = members
            .iter()
            .map(CatalogProjectId::implicit)
            .chain([id])
            .chain(absorbed)
            .collect();
        self.declined.retain(|declined| {
            !(members.contains(&declined.location) && projects.contains(&declined.project))
        });
        Ok(id)
    }

    /// Take `location` out of the project it is listed in with `from`,
    /// whether the person linked the two or they were only matched. It joins
    /// nothing by itself again: not after a restart, with another `origin`,
    /// or while `from`'s device is away.
    pub fn separate(&mut self, location: &Location, from: &Location) -> Result<(), CatalogError> {
        let linked = self
            .claimed(location)
            .filter(|project| project.holds(from))
            .map(|project| project.id);
        if let Some(project) = linked {
            return self.detach(project, location.device).map(drop);
        }
        let declined = Declined {
            location: location.clone(),
            project: CatalogProjectId::implicit(from),
        };
        self.check_room_for(&declined)?;
        self.remember_declined(declined);
        Ok(())
    }

    /// Forgets that the person took `location` away from `from`, for one that
    /// was only matched with it: they are together again as long as they
    /// match. Linking the two instead would keep them so whatever they become.
    pub fn forget_separation(&mut self, location: &Location, from: &Location) {
        let project = CatalogProjectId::implicit(from);
        self.declined
            .retain(|declined| !(declined.location == *location && declined.project == project));
    }

    /// Refuses a separation past the bound. Forgetting an older one instead
    /// would put back together what the person took apart.
    fn check_room_for(&self, declined: &Declined) -> Result<(), CatalogError> {
        if self.declined.len() >= MAX_DECLINED && !self.declined.contains(declined) {
            return Err(CatalogError::OutOfRoom);
        }
        Ok(())
    }

    fn remember_declined(&mut self, declined: Declined) {
        if !self.declined.contains(&declined) {
            self.declined.push(declined);
        }
    }

    /// Detach `project`'s checkout on `device`, which becomes a project of
    /// its own again and joins none by itself. The project keeps its ID and
    /// name, which its channels and the person know.
    pub fn detach(
        &mut self,
        project: CatalogProjectId,
        device: DeviceId,
    ) -> Result<Location, CatalogError> {
        let index = self
            .projects
            .iter()
            .position(|p| p.id == project)
            .ok_or(CatalogError::UnknownProject)?;
        let entry = &self.projects[index];
        let position = entry
            .locations
            .iter()
            .position(|saved| saved.at.device == device)
            .ok_or(CatalogError::NoLocation)?;
        if entry.locations.len() == 1 {
            return Err(CatalogError::LastLocation);
        }
        let declined = Declined {
            location: entry.locations[position].at.clone(),
            project,
        };
        self.check_room_for(&declined)?;
        let detached = self.projects[index].locations.remove(position);
        // The checkout a saved project grew from would resolve back to that
        // project's ID, wherever it has travelled since. Give it an entry and
        // an ID of its own instead.
        let implicit = CatalogProjectId::implicit(&detached.at);
        if self.projects.iter().any(|saved| saved.id == implicit) {
            if self.projects.len() >= MAX_PROJECTS {
                self.projects[index].locations.insert(position, detached);
                return Err(CatalogError::Full);
            }
            let name = self.projects[index].name.clone();
            self.projects.push(CatalogProject {
                id: CatalogProjectId(Uuid::new_v4()),
                name,
                locations: vec![detached.clone()],
                unknown: BTreeMap::new(),
            });
        }
        self.remember_declined(declined);
        Ok(detached.at)
    }

    /// Rename the project `anchor` belongs to, saving it when implicit.
    pub fn rename(
        &mut self,
        anchor: &Location,
        name: String,
    ) -> Result<CatalogProjectId, CatalogError> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > MAX_NAME_CHARACTERS {
            return Err(CatalogError::InvalidName);
        }
        let index = self.entry(anchor, name)?;
        self.projects[index].name = name.to_owned();
        Ok(self.projects[index].id)
    }
}

/// The catalog file beside `devices.json` in this computer's configuration.
pub fn path() -> io::Result<PathBuf> {
    Ok(crate::device::configuration_path()?.with_file_name(FILE_NAME))
}

/// Read the catalog. A missing file is an empty catalog.
pub fn load(path: &Path) -> io::Result<Catalog> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Catalog::default()),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{FILE_NAME} must be a regular file"),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(io::Error::other(format!("{FILE_NAME} exceeds 256 KiB")));
    }
    let catalog: Catalog = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    validate(&catalog)?;
    Ok(catalog)
}

fn validate(catalog: &Catalog) -> io::Result<()> {
    if catalog.projects.len() > MAX_PROJECTS {
        return Err(io::Error::other(format!(
            "{FILE_NAME} holds more than {MAX_PROJECTS} projects"
        )));
    }
    let mut ids = std::collections::HashSet::new();
    let mut locations = std::collections::HashSet::new();
    for project in &catalog.projects {
        let mut devices = std::collections::HashSet::new();
        if !ids.insert(project.id)
            || project.locations.is_empty()
            || project.locations().any(|location| {
                !location.path.is_absolute()
                    || !devices.insert(location.device)
                    || !locations.insert(location)
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{FILE_NAME} lists project {} with a repeated, missing or relative location",
                    project.id
                ),
            ));
        }
    }
    Ok(())
}

/// Apply `change` to the catalog at `path` under the catalog's own lock,
/// which every window's writes take, and publish the result atomically. Nothing is written
/// when `change` fails.
pub fn update<T>(
    path: &Path,
    change: impl FnOnce(&mut Catalog) -> Result<T, CatalogError>,
) -> io::Result<Result<T, CatalogError>> {
    // A symlinked configuration keeps its link: write through to its target.
    // A dangling link is replaced, as with devices.json, rather than
    // creating a file wherever it points.
    let target = match path.canonicalize() {
        Ok(target) => target,
        Err(error) if error.kind() == io::ErrorKind::NotFound => path.to_path_buf(),
        Err(error) => return Err(error),
    };
    let path = target.as_path();
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("the catalog has no parent directory"))?;
    crate::secure_file::prepare_private_directory(directory)?;
    let _lock =
        crate::instance::owned_lock(&directory.join(format!("{FILE_NAME}.lock")), libc::LOCK_EX)?;
    let mut catalog = load(path)?;
    let result = match change(&mut catalog) {
        Ok(value) => value,
        Err(error) => return Ok(Err(error)),
    };
    validate(&catalog)?;
    let mut bytes = serde_json::to_vec_pretty(&catalog).map_err(io::Error::other)?;
    bytes.push(b'\n');
    if bytes.len() > MAX_FILE_BYTES {
        return Ok(Err(CatalogError::OutOfRoom));
    }
    write(path, directory, &bytes)?;
    Ok(Ok(result))
}

fn write(path: &Path, directory: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let temporary = directory.join(format!(".{FILE_NAME}-{}", Uuid::new_v4().simple()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        fs::File::open(directory)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

impl CatalogProject {
    #[cfg(test)]
    fn new(name: &str, locations: Vec<Location>) -> Self {
        Self {
            id: CatalogProjectId::fresh(),
            name: name.into(),
            locations: locations.into_iter().map(Into::into).collect(),
            unknown: BTreeMap::new(),
        }
    }
}

#[cfg(test)]
mod tests;
