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

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{device::DeviceId, github_identity::GitHubRepoKey};

const FILE_NAME: &str = "project-locations.json";
const MAX_FILE_BYTES: usize = 256 * 1024;
const MAX_PROJECTS: usize = 1024;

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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogProject {
    pub id: CatalogProjectId,
    pub name: String,
    /// At most one per device.
    pub locations: Vec<Location>,
    #[serde(flatten)]
    unknown: BTreeMap<String, serde_json::Value>,
}

impl CatalogProject {
    /// This project's checkout on `device`. Never another device's path.
    pub fn location_on(&self, device: DeviceId) -> Option<&Location> {
        self.locations
            .iter()
            .find(|location| location.device == device)
    }

    /// Whether the project's checkouts span more than one device, which is
    /// when its channels name their device.
    pub fn spans_devices(&self) -> bool {
        self.locations.len() > 1
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    #[serde(default)]
    projects: Vec<CatalogProject>,
    #[serde(flatten)]
    unknown: BTreeMap<String, serde_json::Value>,
}

/// What identifies a checkout's repository across devices.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RepositoryIdentity {
    pub forge: Option<GitHubRepoKey>,
    /// The repository's first root commit, as a full object ID.
    pub root_commit: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchReason {
    Forge,
    RootCommit,
}

impl RepositoryIdentity {
    /// Why two checkouts are the same repository. Forks share a root commit,
    /// so two checkouts that both name a forge repository match only by it.
    pub fn matches(&self, other: &Self) -> Option<MatchReason> {
        match (&self.forge, &other.forge) {
            (Some(a), Some(b)) => a.same_repository(b).then_some(MatchReason::Forge),
            _ => match (&self.root_commit, &other.root_commit) {
                (Some(a), Some(b)) if a == b => Some(MatchReason::RootCommit),
                _ => None,
            },
        }
    }
}

/// A suggestion to add an unclaimed location to an existing project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeProposal {
    pub location: Location,
    pub into: CatalogProjectId,
    pub reason: MatchReason,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CatalogError {
    #[error("That project is no longer in the catalog.")]
    UnknownProject,
    #[error("This project already has a checkout on that device. Detach it first.")]
    DeviceTaken,
    #[error("That checkout already belongs to another project. Detach it first.")]
    LocationTaken,
    #[error("A project keeps at least one checkout.")]
    LastLocation,
    #[error("The catalog holds at most {MAX_PROJECTS} projects.")]
    Full,
}

impl Catalog {
    pub fn projects(&self) -> &[CatalogProject] {
        &self.projects
    }

    pub fn project(&self, id: CatalogProjectId) -> Option<&CatalogProject> {
        self.projects.iter().find(|project| project.id == id)
    }

    /// The project that claims `location`, if a person organized it.
    pub fn claimed(&self, location: &Location) -> Option<&CatalogProject> {
        self.projects
            .iter()
            .find(|project| project.locations.contains(location))
    }

    /// The project `location` belongs to: its catalog entry, or an implicit
    /// project of its own named `name`.
    pub fn resolve(&self, location: &Location, name: &str) -> CatalogProject {
        self.claimed(location)
            .cloned()
            .unwrap_or_else(|| CatalogProject {
                id: CatalogProjectId::implicit(location),
                name: name.to_owned(),
                locations: vec![location.clone()],
                unknown: BTreeMap::new(),
            })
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

    /// Proposals to merge each unclaimed location in `observed` into a
    /// project with a checkout of the same repository on another device.
    /// `identities` gives what is known of each observed location's
    /// repository, including those already in projects.
    pub fn propose_merges(
        &self,
        observed: &[(Location, &str)],
        identities: &BTreeMap<Location, RepositoryIdentity>,
    ) -> Vec<MergeProposal> {
        let projects = self.arrange(observed.iter().map(|(location, name)| (location, *name)));
        // Each pair is proposed once: a checkout is offered to a project that
        // already spans devices, or else only to one observed before its own,
        // usually the primary's. A project receiving a checkout isn't also
        // offered to move.
        let mut moving = std::collections::HashSet::new();
        let mut receiving = std::collections::HashSet::new();
        let mut proposals = Vec::new();
        for (location, _) in observed {
            let Some(identity) = identities.get(location) else {
                continue;
            };
            let own = self.resolve(location, "");
            // Only a location still alone in its project is offered a home.
            if own.locations.len() > 1 || receiving.contains(&own.id) || moving.contains(&own.id) {
                continue;
            }
            let earlier = projects
                .iter()
                .position(|project| project.id == own.id)
                .unwrap_or(projects.len());
            let candidate = projects
                .iter()
                .enumerate()
                .filter(|(index, project)| *index < earlier || project.spans_devices())
                .map(|(_, project)| project)
                .filter(|project| !moving.contains(&project.id))
                .filter(|project| project.location_on(location.device).is_none())
                .find_map(|project| {
                    project.locations.iter().find_map(|other| {
                        let reason = identities.get(other)?.matches(identity)?;
                        Some(MergeProposal {
                            location: location.clone(),
                            into: project.id,
                            reason,
                        })
                    })
                });
            if let Some(proposal) = candidate {
                moving.insert(own.id);
                receiving.insert(proposal.into);
                proposals.push(proposal);
            }
        }
        proposals
    }

    /// Record `into` as an organized project, materializing an implicit one.
    fn entry(&mut self, into: &CatalogProject) -> Result<usize, CatalogError> {
        if let Some(index) = self.projects.iter().position(|p| p.id == into.id) {
            return Ok(index);
        }
        if self.projects.len() >= MAX_PROJECTS {
            return Err(CatalogError::Full);
        }
        self.projects.push(into.clone());
        Ok(self.projects.len() - 1)
    }

    /// Add `location` to `into`, which `resolve` produced. The location
    /// leaves the project that claimed it only if that project held nothing
    /// else.
    pub fn add_location(
        &mut self,
        into: &CatalogProject,
        location: Location,
    ) -> Result<(), CatalogError> {
        if into.location_on(location.device).is_some() {
            return Err(CatalogError::DeviceTaken);
        }
        if let Some(owner) = self.claimed(&location) {
            if owner.locations.len() > 1 {
                return Err(CatalogError::LocationTaken);
            }
            let owner = owner.id;
            self.projects.retain(|project| project.id != owner);
        }
        let index = self.entry(into)?;
        self.projects[index].locations.push(location);
        Ok(())
    }

    /// Detach `project`'s checkout on `device`, which becomes a project of
    /// its own again. Returns that location.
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
        let entry = &mut self.projects[index];
        let position = entry
            .locations
            .iter()
            .position(|location| location.device == device)
            .ok_or(CatalogError::UnknownProject)?;
        if entry.locations.len() == 1 {
            return Err(CatalogError::LastLocation);
        }
        let location = entry.locations.remove(position);
        // A project left with one location needs no entry: its implicit
        // project is the same checkout. Keep the entry so its ID and name,
        // which channels and the person know, survive.
        Ok(location)
    }

    /// Rename `project`, materializing it when implicit.
    pub fn rename(&mut self, project: &CatalogProject, name: String) -> Result<(), CatalogError> {
        let index = self.entry(project)?;
        self.projects[index].name = name;
        Ok(())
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
            || project.locations.iter().any(|location| {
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

/// Apply `change` to the catalog at `path` under the configuration lock that
/// other windows use, and publish the result atomically. Nothing is written
/// when `change` fails.
pub fn update<T>(
    path: &Path,
    change: impl FnOnce(&mut Catalog) -> Result<T, CatalogError>,
) -> io::Result<Result<T, CatalogError>> {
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
    write(path, directory, &catalog)?;
    Ok(Ok(result))
}

fn write(path: &Path, directory: &Path, catalog: &Catalog) -> io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut bytes = serde_json::to_vec_pretty(catalog).map_err(io::Error::other)?;
    bytes.push(b'\n');
    if bytes.len() > MAX_FILE_BYTES {
        return Err(io::Error::other(format!(
            "This change would make {FILE_NAME} larger than 256 KiB."
        )));
    }
    let temporary = directory.join(format!(".{FILE_NAME}-{}", Uuid::new_v4().simple()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(&bytes)?;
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
            locations,
            unknown: BTreeMap::new(),
        }
    }
}

#[cfg(test)]
mod tests;
