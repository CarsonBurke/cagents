//! Bots written to a file the person picks, and added from one.
//!
//! The file and what may be in it are [`share`]'s; what a file holds is
//! reviewed on [`crate::automation_ui::import_review`]'s page, which alone says
//! what is added.
use super::automation_ui::transport;
use super::request_failure::{Activity, message};
use super::*;
use crate::{
    agent_execution::Target,
    automation_ui::import_review::{
        self, Found, Message as Review, Place, SavedCommand, Step, Unsaved,
    },
    automations::{
        Definition, MAX_HISTORY_PAGE, Request, Response, Summary,
        share::{self, OpenProject, Shared},
    },
    chat::{ImageReference, attachment_assets},
    commands,
    device_service::image_upload::SendError,
    hidden_text::shown_line,
};
use cosmic::dialog::file_chooser::{self, FileFilter};
use std::io::{Read as _, Write as _};
use uuid::Uuid;

const UNEXPECTED: &str = "The background service sent an unexpected reply.";

/// What came of an export.
#[derive(Debug, Clone)]
pub struct Exported {
    file: PathBuf,
    count: usize,
    /// The name of each bot a file can't hold, and why.
    left_out: Vec<(String, String)>,
}

impl Exported {
    /// One line, with the rest of what there is to know under Details.
    fn notice(&self) -> TransientNotice {
        let file = self.file.file_name().unwrap_or(self.file.as_os_str());
        let said = format!(
            "Exported {} to {}.",
            bots(self.count),
            shown_line(&file.to_string_lossy())
        );
        let details = format!("{}\n{}", display_path(&self.file), share::HOLDS_AS_WRITTEN);
        if self.left_out.is_empty() {
            TransientNotice::success(
                Raised::Asked,
                format!(
                    "{said} It has instructions, with their images, and commands as written: read it before you share it."
                ),
            )
            .with_details(details)
        } else {
            let left_out = bots(self.left_out.len());
            TransientNotice::warning(
                Raised::Asked,
                format!("{said} {left_out} couldn't be exported."),
            )
            .with_details(format!("{}\n{details}", reasons(&self.left_out)))
        }
    }
}

/// That something wasn't done, and why. The reason is what the person needs,
/// unless it is about the connection, or longer than a line.
fn refusal(what: &str, why: String) -> TransientNotice {
    if crate::daemon_health::is_transport_failure(&why) || why.contains('\n') {
        return TransientNotice::failure(Raised::Asked, what, why);
    }
    let end = if why.ends_with('.') { "" } else { "." };
    TransientNotice::error(Raised::Asked, format!("{what} {why}{end}"))
}

/// What a file holds, and where that can go.
#[derive(Debug, Clone)]
pub struct Read {
    found: Vec<Found>,
    places: Vec<Place>,
    /// The names of the bots there are.
    taken: Vec<String>,
}

/// A project open here, as the window knows it.
struct Open {
    name: String,
    repository: PathBuf,
    directory: PathBuf,
    /// Whether Git can be asked for its remotes: it would answer for the
    /// repository a plain folder is in, and a device's is not here.
    git: bool,
}

impl Open {
    fn remotes(&self) -> Vec<String> {
        if self.git {
            share::remotes_of(&self.repository)
        } else {
            Vec::new()
        }
    }
}

/// "1 bot", "2 bots".
fn bots(count: usize) -> String {
    match count {
        1 => "1 bot".into(),
        _ => format!("{count} bots"),
    }
}

/// Does `work`, which may wait, away from the window.
async fn away<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|error| Err(error.to_string()))
}

fn json_files() -> FileFilter {
    let files = FileFilter::new("Exported bots");
    #[cfg(target_os = "macos")]
    let files = files.extension("json");
    #[cfg(not(target_os = "macos"))]
    let files = files.glob("*.json");
    files
}

/// What to call the file of the bot named `name`, which may hold anything.
fn file_name(name: &str) -> String {
    let kept: String = name
        .chars()
        .map(|character| match character {
            character if character.is_alphanumeric() => character,
            ' ' | '-' | '_' => character,
            _ => ' ',
        })
        .take(60)
        .collect();
    let words: Vec<_> = kept.split_whitespace().collect();
    if words.is_empty() {
        "bot.json".into()
    } else {
        format!("{}.json", words.join(" "))
    }
}

/// The text of the file with bots `ids`, or with every one, and what to say
/// of it.
struct Written {
    text: String,
    name: String,
    count: usize,
    left_out: Vec<(String, String)>,
}

/// The whole list, of which the window may have read only the start.
fn every_bot(
    mut ask: impl FnMut(Request) -> Result<Response, String>,
) -> Result<Vec<Summary>, String> {
    let mut bots: Vec<Summary> = Vec::new();
    loop {
        let Response::Listed(page) = ask(Request::List {
            after: bots.last().map(|bot| bot.id),
            limit: MAX_HISTORY_PAGE,
        })?
        else {
            return Err(UNEXPECTED.into());
        };
        let full = page.len() >= MAX_HISTORY_PAGE;
        bots.extend(page);
        if !full {
            return Ok(bots);
        }
    }
}

/// What `image` holds, in the image store of the computer the bots are on.
fn image_in_file(image: &ImageReference) -> Result<Vec<u8>, String> {
    if crate::device::is_remote() {
        use crate::device_service::stored_image::{Failure, read};
        read(image).map_err(|failure| match failure {
            Failure::Store(why) => why.to_string(),
            Failure::Unexpected => "Its computer couldn't send an image of it.".into(),
            Failure::Failed(why) => why,
        })
    } else {
        attachment_assets::read(image, attachment_assets::MAX_IMAGE_BYTES as usize)
            .map_err(Into::into)
    }
}

/// Keeps the images of `shared` in that store.
fn keep_images(shared: &Shared) -> Result<Vec<ImageReference>, String> {
    let keep = |image: &share::Image| {
        let kept = if crate::device::is_remote() {
            crate::device_service::image_upload::send(
                &image.data,
                &image.name,
                shared.provider(),
                |_| Ok(()),
                &Default::default(),
            )
            .map_err(|error| match error {
                SendError::Refused(why) | SendError::Failed(why) => why,
            })
        } else {
            attachment_assets::stage_once(&image.data, &image.name)
        };
        kept?
            .reference
            .ok_or_else(|| "Its images couldn't be kept.".to_owned())
    };
    shared.images.iter().map(keep).collect()
}

fn write(ids: Option<Vec<Uuid>>, open: &[Open]) -> Result<Written, String> {
    let context = transport::Context::capture();
    let scoped = context.is_scoped();
    let activity = Activity::ViewAutomations;
    let mut service = context.connect(activity)?;
    let mut ask = |request| {
        service
            .request_with_visibility(request)
            .map_err(|error| message(error, activity, scoped))
    };
    let ids = match ids {
        Some(ids) => ids,
        None => every_bot(&mut ask)?.into_iter().map(|bot| bot.id).collect(),
    };
    if ids.len() > share::MAX_AUTOMATIONS {
        return Err(format!(
            "A file holds up to {} bots, and these are {}. Search the list, and what it shows is exported.",
            share::MAX_AUTOMATIONS,
            ids.len()
        ));
    }
    let mut definitions = Vec::with_capacity(ids.len());
    for id in ids {
        let Response::Automation(bot) = ask(Request::Show { id })? else {
            return Err(UNEXPECTED.into());
        };
        definitions.push((id, bot.definition));
    }
    let gathered = share::gather(
        definitions.iter().map(|(id, definition)| (*id, definition)),
        |repository| {
            let open = open.iter().find(|open| open.repository == repository)?;
            Some(share::Project {
                name: open.name.clone(),
                remote: open.remotes().into_iter().next(),
            })
        },
        image_in_file,
    );
    let count = gathered.shared.len();
    if count == 0 {
        return Err(match gathered.left_out.as_slice() {
            [] => "There are no bots to export.".into(),
            left_out => reasons(left_out),
        });
    }
    let name = match gathered.shared.as_slice() {
        [only] => file_name(&only.name),
        _ => "bots.json".into(),
    };
    Ok(Written {
        text: share::write(gathered.shared)?,
        name,
        count,
        left_out: gathered.left_out,
    })
}

/// "“Review”: why", each on a line.
fn reasons(left_out: &[(String, String)]) -> String {
    let lines: Vec<_> = left_out
        .iter()
        .map(|(name, why)| format!("“{}”: {}", shown_line(name), shown_line(why)))
        .collect();
    lines.join("\n")
}

/// Why a file couldn't be read or written, in words of its own where the
/// system's are only a name and a number.
fn plainly(error: std::io::Error) -> String {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::NotFound => "It isn't there any more.".into(),
        ErrorKind::PermissionDenied => "You don't have permission.".into(),
        ErrorKind::ReadOnlyFilesystem => "Its disk is read-only.".into(),
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => "There is no space left.".into(),
        _ => error.to_string(),
    }
}

/// Writes `text` to the file at `path`, which is as it was if that fails.
fn replace(path: &Path, text: &[u8]) -> std::io::Result<()> {
    // One reached by a link is the file it leads to.
    let path = &match std::fs::canonicalize(path) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(error) => return Err(error),
    };
    let folder = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    let existing = match std::fs::metadata(path) {
        Ok(existing) if !existing.is_file() => {
            return Err(std::io::Error::other("It isn't a file."));
        }
        Ok(existing) => {
            // One the person made read-only isn't to be replaced.
            std::fs::OpenOptions::new().write(true).open(path)?;
            Some(existing.permissions())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut beside = tempfile::Builder::new();
    beside.prefix(".bots-");
    if existing.is_none() {
        // As any new file is made, less what the person's umask keeps back.
        beside.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666));
    }
    let mut beside = beside.tempfile_in(folder)?;
    // Before the text, which whoever can't read the old file may not either.
    if let Some(permissions) = existing {
        beside.as_file().set_permissions(permissions)?;
    }
    beside.write_all(text)?;
    beside.as_file().sync_all()?;
    beside.persist(path)?;
    Ok(())
}

async fn export(ids: Option<Vec<Uuid>>, open: Vec<Open>) -> Result<Option<Exported>, String> {
    // Before a file is picked, so that none is for nothing.
    let written = away(move || write(ids, &open)).await?;
    let dialog = file_chooser::save::Dialog::new()
        .title(format!("Export {}", bots(written.count)))
        .file_name(written.name)
        .filter(json_files());
    let file = match dialog.save_file().await {
        Ok(response) => match response.url() {
            Some(url) => url
                .to_file_path()
                .map_err(|()| "It isn't on this computer.".to_owned())?,
            None => return Ok(None),
        },
        Err(file_chooser::Error::Cancelled) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let to = file.clone();
    away(move || replace(&to, written.text.as_bytes()).map_err(plainly)).await?;
    Ok(Some(Exported {
        file,
        count: written.count,
        left_out: written.left_out,
    }))
}

/// What the file at `path` holds, which may be anything of any size.
fn read_file(path: &Path) -> Result<Vec<Shared>, String> {
    let read = || -> std::io::Result<Option<Vec<u8>>> {
        // Opening a pipe would wait for whoever writes to it.
        if !std::fs::metadata(path)?.is_file() {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(share::MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    };
    let bytes = read().map_err(plainly)?.ok_or("It isn't a file.")?;
    share::read(&bytes)
}

/// What there is here of the command `shared` ran, if it ran one.
fn saved_command(
    shared: &Shared,
    find: impl FnOnce(commands::Request) -> Result<commands::Response, String>,
) -> Result<SavedCommand, String> {
    let Some(named) = &shared.command else {
        return Ok(SavedCommand::Missing);
    };
    let why = match find(commands::Request::Find {
        name: named.name.clone(),
    }) {
        Ok(commands::Response::Command(command)) => {
            return Ok(match shared.follows(&command) {
                Some(choice) => SavedCommand::Followed(choice),
                None => SavedCommand::Different,
            });
        }
        Ok(commands::Response::Refused(commands::RunError::CommandUnavailable { .. })) => {
            return Ok(SavedCommand::Missing);
        }
        // Any other answer doesn't say that there is none.
        Ok(commands::Response::Refused(refusal)) => refusal.to_string(),
        Ok(_) => UNEXPECTED.to_owned(),
        Err(why) => why,
    };
    Err(format!(
        "Couldn't look up your saved command “{}”. {why}",
        shown_line(&named.name)
    ))
}

fn read(path: &Path, open: Vec<Open>) -> Result<Read, String> {
    let file = read_file(path)?;
    let activity = Activity::ViewAutomations;
    let context = transport::Context::capture();
    let scoped = context.is_scoped();
    let mut list = context.connect(activity)?;
    let bots = every_bot(|request| {
        list.request_with_visibility(request)
            .map_err(|error| message(error, activity, scoped))
    })?;
    let mut found = Vec::with_capacity(file.len());
    let mut service = None;
    for shared in file {
        let command = saved_command(&shared, |request| {
            let activity = Activity::command(&request);
            let context = transport::Context::capture();
            let scoped = context.is_scoped();
            let service = match &mut service {
                Some(service) => service,
                none => none.insert(context.connect(activity)?),
            };
            service
                .command(request)
                .map_err(|error| message(error, activity, scoped))
        })?;
        let images = shared.unkept_images().into_iter().zip(&shared.images);
        let pictures = images.map(|(reference, image)| {
            let preview = super::chat_ui::shelf::preview(&image.data);
            (reference.id, preview)
        });
        found.push(Found {
            pictures: pictures.collect(),
            shared,
            command,
        });
    }
    Ok(Read {
        places: places(open),
        found,
        taken: bots.into_iter().map(|bot| bot.name).collect(),
    })
}

/// Each of the `open` projects, told apart by its folder where its name isn't
/// its own.
fn places(open: Vec<Open>) -> Vec<Place> {
    let twice: Vec<bool> = open
        .iter()
        .map(|one| open.iter().filter(|other| other.name == one.name).count() > 1)
        .collect();
    open.into_iter()
        .zip(twice)
        .map(|(project, twice)| Place {
            label: if twice {
                format!("{} ({})", project.name, display_path(&project.directory))
            } else {
                project.name.clone()
            },
            open: OpenProject {
                remotes: project.remotes(),
                name: project.name,
            },
            target: Target {
                repository: project.repository,
                directory: project.directory,
                placement: None,
            },
        })
        .collect()
}

async fn import(open: Vec<Open>) -> Result<Option<Read>, String> {
    let dialog = file_chooser::open::Dialog::new()
        .title("Import bots")
        .filter(json_files());
    let file = match dialog.open_file().await {
        Ok(response) => response
            .url()
            .to_file_path()
            .map_err(|()| "It isn't on this computer.".to_owned())?,
        Err(file_chooser::Error::Cancelled) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    away(move || read(&file, open)).await.map(Some)
}

/// Adds one bot, saying whether nothing answered.
fn save(id: Uuid, definition: Definition, shared: &Shared) -> Result<(), Unsaved> {
    let kept = keep_images(shared).map_err(|why| Unsaved {
        why,
        unanswered: false,
    })?;
    let request = Request::Create {
        id: Some(id),
        definition: shared.with_images(definition, kept),
    };
    let activity = Activity::automation(&request);
    let context = transport::Context::capture();
    let scoped = context.is_scoped();
    let mut service = context.connect(activity).map_err(|why| Unsaved {
        why,
        unanswered: true,
    })?;
    match service.request_with_visibility(request) {
        Ok(Response::Automation(_)) => Ok(()),
        Ok(_) => Err(Unsaved {
            why: UNEXPECTED.into(),
            unanswered: false,
        }),
        Err(error) => Err(Unsaved {
            unanswered: error.is_transport_loss(),
            why: message(error, activity, scoped),
        }),
    }
}

impl Cagents {
    fn projects_for_bots(&self) -> Vec<Open> {
        self.automation_projects()
            .map(|project| Open {
                name: project.name.clone(),
                repository: project.repository.clone(),
                directory: project.primary_worktree().to_path_buf(),
                git: project.kind == ProjectKind::Git && !crate::device::is_remote(),
            })
            .collect()
    }

    /// Writes bots `ids`, or every one, to a file the person picks.
    pub(super) fn export_bots(&mut self, ids: Option<Vec<Uuid>>) -> Task<Message> {
        let open = self.projects_for_bots();
        cosmic::task::future(async move { Message::BotsExported(export(ids, open).await) })
    }

    pub(super) fn bots_exported(
        &mut self,
        result: Result<Option<Exported>, String>,
    ) -> Task<Message> {
        let notice = match result {
            Ok(None) => return Task::none(),
            Ok(Some(exported)) => exported.notice(),
            Err(why) => refusal("Couldn't export.", why),
        };
        self.say_of_bot_file(notice);
        Task::none()
    }

    /// Says `notice` instead of what was last said of a file of bots.
    fn say_of_bot_file(&mut self, notice: TransientNotice) {
        self.resolve_notice(NoticeKey::BotFile);
        self.status = Some(notice.with_key(NoticeKey::BotFile));
    }

    /// Reads a file the person picks, to be reviewed.
    pub(super) fn import_bots(&mut self) -> Task<Message> {
        // Its page says how that goes.
        if self.automation_ui.importing() {
            return self.open_bots_page(super::bot_place::BotPlace::Shared);
        }
        self.update_automation_ui(crate::automation_ui::Action::PickImport)
    }

    /// Asks for the file, nothing unsaved being in the way.
    pub(super) fn pick_import(&mut self) -> Task<Message> {
        let open = self.projects_for_bots();
        cosmic::task::future(async move { Message::BotsRead(import(open).await) })
    }

    /// Whether a file being reviewed keeps a form from opening, having said so.
    pub(super) fn import_is_in_the_way(&mut self) -> bool {
        if self.automation_ui.import_makes_way() {
            return false;
        }
        self.say_of_bot_file(TransientNotice::warning(
            Raised::Asked,
            "Finish or cancel the import first.",
        ));
        true
    }

    pub(super) fn bots_read(&mut self, result: Result<Option<Read>, String>) -> Task<Message> {
        match result {
            Ok(None) => Task::none(),
            Ok(Some(read)) => {
                // What it holds is no one bot's, and opens apart from them.
                self.automation_ui
                    .review_import(read.found, read.places, &read.taken);
                self.come_to_make();
                let open = self.open_automations();
                self.resolve_notice(NoticeKey::BotFile);
                if self.modal_is_open() {
                    return open;
                }
                // Return in the sidebar would open a bot there instead.
                let focus = iced::widget::operation::focus(import_review::focus_id())
                    .map(cosmic::Action::App);
                Task::batch([open, focus])
            }
            Err(why) => {
                self.say_of_bot_file(refusal("Couldn't import that file.", why));
                Task::none()
            }
        }
    }

    pub(super) fn review_import(&mut self, message: Review) -> Task<Message> {
        match self.automation_ui.update_import(message) {
            None => Task::none(),
            Some(Step::OpenImages { images, at }) => self.open_unkept_images(images, at),
            Some(Step::Save {
                id,
                definition,
                shared,
            }) => cosmic::task::future(async move {
                let saved = tokio::task::spawn_blocking(move || save(id, *definition, &shared))
                    .await
                    .unwrap_or_else(|error| {
                        Err(Unsaved {
                            why: error.to_string(),
                            unanswered: false,
                        })
                    });
                Message::AutomationUi(crate::automation_ui::Action::Import(Review::Saved(
                    id, saved,
                )))
            }),
            Some(Step::Done { first, count }) => {
                self.automation_ui.close_import();
                self.say_of_bot_file(TransientNotice::success(
                    Raised::Asked,
                    format!("Imported {}, paused", bots(count)),
                ));
                self.open_automation(first)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_named_for_its_bot_whatever_that_is_called() {
        for (name, file) in [
            ("Nightly review", "Nightly review.json"),
            ("../../etc/passwd", "etc passwd.json"),
            (".bashrc\u{202e}", "bashrc.json"),
            ("Übersetzung/täglich", "Übersetzung täglich.json"),
            ("…", "bot.json"),
        ] {
            assert_eq!(file_name(name), file);
        }
    }

    #[test]
    fn only_a_file_of_bots_of_a_bounded_size_is_read() {
        let folder = tempfile::tempdir().unwrap();
        assert_eq!(read_file(folder.path()).unwrap_err(), "It isn't a file.");
        let path = folder.path().join("bots.json");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(1 << 40)
            .unwrap();
        assert!(read_file(&path).unwrap_err().contains("larger than 96 MiB"));
        std::fs::write(&path, "{}").unwrap();
        assert!(read_file(&path).is_err());
    }

    #[test]
    fn an_export_that_fails_leaves_the_file_there_was() {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().unwrap();
        let (file, link) = (folder.path().join("a.json"), folder.path().join("b.json"));
        replace(&file, b"first").unwrap();
        std::fs::set_permissions(&file, PermissionsExt::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        replace(&link, b"second").unwrap();
        assert!(link.is_symlink());
        assert_eq!(std::fs::read(&file).unwrap(), b"second");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        // Neither a folder nor a read-only file is one to replace, and nothing
        // is left beside them.
        assert!(replace(folder.path(), b"third").is_err());
        std::fs::set_permissions(&file, PermissionsExt::from_mode(0o400)).unwrap();
        let refused = replace(&link, b"third").map_err(plainly);
        assert_eq!(refused, Err("You don't have permission.".into()));
        assert_eq!(std::fs::read(&file).unwrap(), b"second");
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 2);
    }

    #[test]
    fn what_was_said_of_one_file_goes_once_the_next_is_read() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.bots_read(Err("cagents didn't export this file".into())));
        let said = app.status.as_ref().expect("a refusal says why");
        assert_eq!(
            said.message,
            "Couldn't import that file. cagents didn't export this file."
        );
        let read = Read {
            found: Vec::new(),
            places: Vec::new(),
            taken: Vec::new(),
        };
        drop(app.bots_read(Ok(Some(read))));
        assert!(app.status.is_none());
        assert_eq!(app.automation_ui.title(), "Import bots");
        // Nothing else of the bots is what shows, and it is again once left.
        assert!(app.focused_bots_page().is_none());
        // Commands may be looked at meanwhile, and is then what shows.
        app.automation_ui.show_commands();
        assert_eq!(app.automation_ui.title(), "Commands");
        assert_eq!(
            app.focused_bots_page(),
            Some(crate::sidebar::BotsPage::Commands)
        );
        app.automation_ui.leave_commands();
        assert!(app.automation_ui.shows_import());
        drop(app.update_automation_ui(crate::automation_ui::Action::Import(Review::Close)));
        assert_eq!(
            app.focused_bots_page(),
            Some(crate::sidebar::BotsPage::History)
        );
    }

    #[test]
    fn an_export_says_what_the_file_holds_and_what_it_leaves_out() {
        let mut exported = Exported {
            file: "/a/bots.json".into(),
            count: 5,
            left_out: Vec::new(),
        };
        let notice = exported.notice();
        assert!(
            notice
                .message
                .starts_with("Exported 5 bots to bots.json. It has instructions")
        );
        assert!(notice.details.unwrap().contains("Git remotes"));
        exported.left_out = vec![("Old".into(), "It has no name".into())];
        let notice = exported.notice();
        assert!(notice.message.ends_with("1 bot couldn't be exported."));
        let details = notice.details.unwrap();
        assert!(details.contains("“Old”: It has no name"), "{details}");
        assert!(details.contains("Git remotes"), "{details}");
    }

    #[test]
    fn projects_of_one_name_are_told_apart_by_their_folders() {
        let open = |name: &str, directory: &str| Open {
            name: name.into(),
            repository: directory.into(),
            directory: directory.into(),
            git: false,
        };
        let labels: Vec<_> = places(vec![
            open("web", "/a/web"),
            open("docs", "/a/docs"),
            open("web", "/b/web"),
        ])
        .into_iter()
        .map(|place| place.label)
        .collect();
        assert_eq!(labels, ["web (/a/web)", "docs", "web (/b/web)"]);
    }

    #[test]
    fn a_command_that_cant_be_looked_up_stops_the_import() {
        let file = r#"{"format":"cagents-automations","version":1,"automations":[{
            "name":"Review","triggers":[{"schedule":{
            "pattern":{"hourly":{"minute":5}},"timezone":"UTC"}}],"instructions":"Look.",
            "provider":"claude","command":{"name":"Look into"}}]}"#;
        let shared = share::read(file.as_bytes()).unwrap().remove(0);
        let none = commands::RunError::CommandUnavailable {
            command: Uuid::nil(),
        };
        assert_eq!(
            saved_command(&shared, |_| Ok(commands::Response::Refused(none))),
            Ok(SavedCommand::Missing)
        );
        let locked = commands::RunError::InvalidRequest("The database is locked".into());
        let why = saved_command(&shared, |_| Ok(commands::Response::Refused(locked))).unwrap_err();
        assert!(why.contains("“Look into”. The database is locked"), "{why}");
    }
}
