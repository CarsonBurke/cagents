//! Show a page in the calling conversation or remove a kept page by ID.
use super::*;
use cagents::artifact::{self, MAX_PAGE_BYTES};
use cagents::terminal_ipc::named::ArtifactShow;
use std::os::unix::fs::OpenOptionsExt;

pub(super) fn execute(command: ArtifactCommand) -> Result<CommandOutput, AppError> {
    match command {
        ArtifactCommand::Show { file, title } => show(&file, title.as_deref()),
        ArtifactCommand::Remove { id } => remove(id),
    }
}

fn remove(id: uuid::Uuid) -> Result<CommandOutput, AppError> {
    let storage_error = |message: String| AppError::new("artifact_storage", message);
    let directory = artifact::store_directory()
        .ok_or_else(|| storage_error("This account has no artifact storage directory.".into()))?;
    let removed = artifact::store::remove(&directory, id).map_err(storage_error)?;
    let human = if removed {
        format!("Removed saved page {id}.")
    } else {
        format!("There is no saved page {id}.")
    };
    Ok(CommandOutput {
        command: "artifact.remove",
        human,
        data: json!({ "id": id, "removed": removed }),
    })
}

fn show(file: &Path, title: Option<&str>) -> Result<CommandOutput, AppError> {
    let authority = Authority::from_environment();
    if authority.token().is_none() {
        return Err(AppError::new(
            "permission_denied",
            "A page is shown in the chat of the agent that runs this command. Run it from a chat in cagents.",
        ));
    }
    if cagents::device::is_remote() {
        return Err(AppError::new(
            "daemon_local_only",
            "A page is shown in the chat of the agent that runs this command, which is on this computer. Omit --device or select local.",
        ));
    }
    if !artifact::is_page_name(file) {
        return Err(AppError::new(
            "invalid_page",
            format!(
                "{} isn't an HTML page; give a .html file. For prose, lists and small tables, write Markdown in your reply instead.",
                file.display()
            ),
        ));
    }
    let page = read_page(file)?;
    let source = file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let title = title
        .map(artifact::clean_title)
        .filter(|title| !title.is_empty())
        .or_else(|| artifact::html_title(&page))
        .unwrap_or_else(|| {
            artifact::clean_title(
                &file
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            )
        });
    let mut client = control_daemon_client()?;
    let shown = client
        .show_artifact(ArtifactShow {
            authority,
            title,
            source,
            page,
        })
        .map_err(protocol_error)?
        .ok_or_else(|| {
            AppError::new(
                "unsupported",
                "The running cagents background service predates pages in chats. Restart cagents to update it.",
            )
        })?;
    Ok(CommandOutput {
        command: "artifact.show",
        human: artifact::shown_lines(&shown),
        data: json!({ "artifact": shown }),
    })
}

/// The file's bytes, refused past the page limit without reading on.
fn read_page(file: &Path) -> Result<Vec<u8>, AppError> {
    let unreadable = |error: io::Error| {
        AppError::new(
            "invalid_page",
            format!("Can't read {}: {error}", file.display()),
        )
    };
    // Without O_NONBLOCK, opening a FIFO would wait for a writer before the
    // check below could refuse it; a regular file reads the same either way.
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(file)
        .map_err(unreadable)?;
    let metadata = opened.metadata().map_err(unreadable)?;
    if !metadata.is_file() {
        return Err(AppError::new(
            "invalid_page",
            format!("{} isn't a file.", file.display()),
        ));
    }
    let too_large = || {
        AppError::new(
            "invalid_page",
            format!(
                "{} is larger than a page may be ({}). Keep it self-contained but smaller, such as by drawing fewer points or leaving out unused libraries.",
                file.display(),
                artifact::size_label(MAX_PAGE_BYTES)
            ),
        )
    };
    if metadata.len() > MAX_PAGE_BYTES {
        return Err(too_large());
    }
    let mut page = Vec::with_capacity(metadata.len() as usize);
    opened
        .take(MAX_PAGE_BYTES + 1)
        .read_to_end(&mut page)
        .map_err(unreadable)?;
    if page.len() as u64 > MAX_PAGE_BYTES {
        return Err(too_large());
    }
    if page.is_empty() {
        return Err(AppError::new(
            "invalid_page",
            format!("{} is empty.", file.display()),
        ));
    }
    Ok(page)
}
