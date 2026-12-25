//! A device's folders, listed for a device window as
//! [`crate::repository_widget::load_directory_listing`] lists this
//! computer's: the Files panel of a device folder project, the device files
//! dialog, and a device repository pane's folder tab all read them here.

use crate::device_service::{Entry, Operation, ReadConnection, ReadFailure, Reply, Unanswered};
use crate::repository::{RepositoryReply, RepositoryRequest};
use crate::repository_widget::RepositoryFile;
use std::{
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::Instant,
};

/// The most folders a search lists on a device whose cagents can't search by
/// itself. Each is a request to the device, so a filter over a large tree
/// says it searched only part of it rather than walking all of it.
pub const DEVICE_FOLDER_SEARCH_FOLDERS: usize = 500;

/// As many entries as [`crate::repository_widget::load_directory_listing`]
/// lists from a folder on this computer.
const DEVICE_FOLDER_ENTRIES: usize = 20_000;

/// One connection to the window's device for the folders one read lists,
/// and whether its daemon lists them a page at a time.
pub struct DeviceFolders {
    connection: ReadConnection,
    paged: bool,
    /// The connection to the device failed, so no later folder can be read.
    lost: bool,
}

impl DeviceFolders {
    pub fn open() -> Result<Self, String> {
        // Every daemon lists folders; an older one only in one reply.
        let connection =
            ReadConnection::open_kept().map_err(|failure| read_failure(failure, "reaching it"))?;
        let paged = connection.protocol() >= crate::terminal_ipc::DIRECTORY_PAGE_PROTOCOL;
        Ok(Self {
            connection,
            paged,
            lost: false,
        })
    }

    /// Sends `operation`, noting a lost connection, which no later request
    /// can use.
    fn request(&mut self, operation: Operation) -> Result<Reply, ReadFailure> {
        self.connection.request(operation).inspect_err(|failure| {
            self.lost |= matches!(failure, ReadFailure::Disconnected { .. });
        })
    }
}

/// The device's answer to a read made before the person asks for it, if it has
/// one by the time `cancel` ends it. `asked` is set once the device is being
/// asked.
pub fn repository_ahead(
    request: &RepositoryRequest,
    cancel: &crate::repository::CancellationToken,
    asked: &AtomicBool,
) -> Option<RepositoryReply> {
    let request = serde_json::to_string(request).ok()?;
    match crate::device_service::read_ahead(&Operation::Repository(request), cancel, asked)? {
        Reply::Repository(encoded) => serde_json::from_str(&encoded).ok(),
        _ => None,
    }
}

/// One connection to a device window's device, which a read asks all it
/// needs of: the folders it lists and the source-control requests it makes.
pub trait DeviceSession {
    /// Has what is asked from now on answered by `deadline`, for a read that
    /// has waited already.
    fn answer_by(&mut self, _deadline: Instant) {}

    /// The folder at `path`, as the device names it, and its entries.
    fn entries(&mut self, path: &Path) -> Result<(PathBuf, Vec<Entry>), String>;

    /// The device's answer to `request`, or its refusal in its own words.
    fn repository(&mut self, request: RepositoryRequest) -> Result<RepositoryReply, String>;

    /// Whether the connection to the device failed, so no later request
    /// can be answered through it.
    fn lost(&self) -> bool;

    /// One folder beneath `root`, as
    /// [`crate::repository_widget::load_directory_listing`] lists one on
    /// this computer. A link to a folder is a folder the tree can open,
    /// unless `follow_links` is false.
    fn listing(
        &mut self,
        root: &Path,
        relative: &Path,
        follow_links: bool,
    ) -> Result<Vec<RepositoryFile>, String> {
        let (_, entries) = self.entries(&root.join(relative))?;
        Ok(device_listing_files(relative, entries, follow_links))
    }

    /// Files under `root` whose names contain `query`; see
    /// [`FileMatches`](crate::repository_widget::FileMatches). Links are
    /// listed rather than followed, as on this computer, so a link back up
    /// the tree is not walked again. A folder beneath the top that the
    /// device cannot read is skipped; failing to read the top, or losing the
    /// device, fails the search.
    fn search(
        &mut self,
        root: &Path,
        query: &str,
        cancellation: &crate::repository::CancellationToken,
    ) -> Result<crate::repository_widget::FileMatches, String> {
        search_folder_by_folder(self, root, query, cancellation)
    }
}

fn search_folder_by_folder<Session: DeviceSession + ?Sized>(
    session: &mut Session,
    root: &Path,
    query: &str,
    cancellation: &crate::repository::CancellationToken,
) -> Result<crate::repository_widget::FileMatches, String> {
    crate::repository_widget::search_listed_files(
        query,
        cancellation,
        DEVICE_FOLDER_SEARCH_FOLDERS,
        |relative| match session.listing(root, relative, false) {
            Ok(files) => Ok(Some(files)),
            Err(error) if session.lost() || relative.as_os_str().is_empty() => Err(error),
            Err(_) => Ok(None),
        },
    )
}

impl DeviceSession for DeviceFolders {
    fn answer_by(&mut self, deadline: Instant) {
        self.connection.answer_by(deadline);
    }

    fn entries(&mut self, path: &Path) -> Result<(PathBuf, Vec<Entry>), String> {
        let paged = self.paged;
        device_folder_entries(path, paged, |operation| {
            self.request(operation).map_err(|failure| match failure {
                ReadFailure::Unserved { message, .. } | ReadFailure::Failed(message) => {
                    folder_refusal(path, &message)
                }
                lost => read_failure(lost, "listing this folder"),
            })
        })
    }

    fn repository(&mut self, request: RepositoryRequest) -> Result<RepositoryReply, String> {
        let request = serde_json::to_string(&request).map_err(|error| error.to_string())?;
        match self
            .request(Operation::Repository(request))
            .map_err(|failure| read_failure(failure, "reading from it"))?
        {
            Reply::Repository(encoded) => serde_json::from_str(&encoded)
                .map_err(|error| format!("The device's answer could not be read: {error}")),
            _ => Err("The device answered with something else.".into()),
        }
    }

    fn lost(&self) -> bool {
        self.lost
    }

    /// The device walks the tree itself, honoring its ignore files as this
    /// computer does. An older one is walked from here.
    fn search(
        &mut self,
        root: &Path,
        query: &str,
        cancellation: &crate::repository::CancellationToken,
    ) -> Result<crate::repository_widget::FileMatches, String> {
        let found = crate::file_search::names_on_device(
            root,
            query,
            crate::sidebar::MAX_VISIBLE_FILE_ROWS,
            cancellation,
        );
        match found {
            Ok(found) => Ok(found.into()),
            Err(Unanswered::Outdated(_)) => {
                search_folder_by_folder(self, root, query, cancellation)
            }
            Err(error) => Err(error.into()),
        }
    }
}

fn read_failure(failure: ReadFailure, doing: &str) -> String {
    match failure {
        ReadFailure::Disconnected { device, detail } => {
            tracing::warn!(%detail, "lost the device while {doing}");
            format!("Lost the connection to {device} while {doing}.")
        }
        ReadFailure::Unserved { message, .. } | ReadFailure::Failed(message) => message,
    }
}

/// Why the device wouldn't list the folder at `path`, in a person's terms.
/// The device sends the filesystem's own words; those are in the log, and an
/// error a folder doesn't usually give keeps them here too.
fn folder_refusal(path: &Path, message: &str) -> String {
    tracing::warn!(path = %path.display(), %message, "the device could not list a folder");
    // The number is the same on every device the daemon runs on, whatever
    // language its words are in.
    let failed = |error: &str| message.ends_with(error);
    if failed("(os error 2)") {
        "This folder can't be found. It may have been moved or deleted.".to_owned()
    } else if failed("(os error 13)") || failed("(os error 1)") {
        "You don't have permission to open this folder.".to_owned()
    } else if failed("(os error 20)") {
        "This is a file, not a folder.".to_owned()
    } else {
        format!("This folder can't be opened: {message}")
    }
}

/// Every entry of the device folder at `path`, read a page at a time from a
/// daemon that pages, or in its one listing from an older one, and the path
/// as the device names it.
pub fn device_folder_entries(
    path: &Path,
    paged: bool,
    mut request: impl FnMut(Operation) -> Result<Reply, String>,
) -> Result<(PathBuf, Vec<Entry>), String> {
    let unexpected = || "The device answered a folder listing with something else.".to_owned();
    if !paged {
        return match request(Operation::List {
            path: path.to_owned(),
        })? {
            Reply::Directory { path, entries } => Ok((path, entries)),
            _ => Err(unexpected()),
        };
    }
    let mut entries = Vec::new();
    let mut after = None;
    loop {
        let Reply::DirectoryPage {
            path: named,
            entries: page,
            more,
        } = request(Operation::ListPage {
            path: path.to_owned(),
            after: after.take(),
        })?
        else {
            return Err(unexpected());
        };
        after = page.last().map(|entry| entry.name.clone());
        entries.extend(page);
        if entries.len() > DEVICE_FOLDER_ENTRIES {
            return Err("This folder has more than 20,000 entries; open a narrower folder.".into());
        }
        if !more || after.is_none() {
            return Ok((named, entries));
        }
    }
}

/// A device folder's entries as the rows of the folder `relative`, leaving
/// out `.git` and any name that isn't a worktree path.
pub fn device_listing_files(
    relative: &Path,
    entries: Vec<Entry>,
    follow_links: bool,
) -> Vec<RepositoryFile> {
    let mut files = entries
        .into_iter()
        .filter(|entry| entry.name != ".git")
        .filter_map(|entry| {
            let path = relative.join(&entry.name);
            crate::repository::RepoPath::parse(&path).ok()?;
            Some(RepositoryFile {
                path,
                directory: entry.directory && (follow_links || !entry.symlink),
                ..Default::default()
            })
        })
        .collect::<Vec<_>>();
    files.sort_by(|left, right| left.path.cmp(&right.path));
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> Entry {
        Entry {
            name: name.into(),
            directory: false,
            symlink: false,
        }
    }

    /// A folder the device can't list says why without naming the request
    /// or its code; only an unusual error keeps the device's own words.
    #[test]
    fn a_folder_the_device_cannot_list_says_why_plainly() {
        for (message, shown) in [
            (
                "No such file or directory (os error 2)",
                "This folder can't be found. It may have been moved or deleted.",
            ),
            (
                "Permission denied (os error 13)",
                "You don't have permission to open this folder.",
            ),
            (
                "Not a directory (os error 20)",
                "This is a file, not a folder.",
            ),
            (
                "Input/output error (os error 5)",
                "This folder can't be opened: Input/output error (os error 5)",
            ),
            (
                "directory has more than 4096 entries; open a narrower path",
                "This folder can't be opened: directory has more than 4096 entries; open a narrower path",
            ),
        ] {
            assert_eq!(folder_refusal(Path::new("/device/project"), message), shown);
        }
    }

    /// A device folder is read page after page from the last name, and a
    /// daemon that predates pages is asked for its single listing instead.
    #[test]
    fn device_folders_are_read_a_page_at_a_time() {
        let folder = Path::new("/device/project");
        let mut asked = Vec::new();
        let (named, entries) = device_folder_entries(folder, true, |operation| {
            let Operation::ListPage { after, .. } = &operation else {
                panic!("a paging device is asked for pages: {operation:?}");
            };
            asked.push(after.clone());
            Ok(match after.as_deref() {
                None => Reply::DirectoryPage {
                    path: "/device/real".into(),
                    entries: vec![entry("a"), entry("b")],
                    more: true,
                },
                Some("b") => Reply::DirectoryPage {
                    path: "/device/real".into(),
                    entries: vec![entry("c")],
                    more: false,
                },
                Some(other) => panic!("asked after {other}"),
            })
        })
        .unwrap();
        assert_eq!(asked, [None, Some("b".to_owned())]);
        assert_eq!(named, Path::new("/device/real"));
        assert_eq!(entries, [entry("a"), entry("b"), entry("c")]);

        let (_, entries) = device_folder_entries(folder, false, |operation| match operation {
            Operation::List { .. } => Ok(Reply::Directory {
                path: folder.into(),
                entries: vec![entry("only")],
            }),
            other => panic!("an older device is asked for its one listing: {other:?}"),
        })
        .unwrap();
        assert_eq!(entries, [entry("only")]);

        let error = device_folder_entries(folder, true, |operation| match operation {
            Operation::ListPage { after: None, .. } => Ok(Reply::DirectoryPage {
                path: folder.into(),
                entries: vec![entry("a")],
                more: true,
            }),
            Operation::ListPage { .. } => Err("Permission denied".into()),
            other => panic!("unexpected {other:?}"),
        })
        .unwrap_err();
        assert_eq!(error, "Permission denied");
    }
}
