//! On-demand access to content owned by a watched transcript.
use cagents::digest::hex;
use std::{
    io::Cursor,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use cagents_mobile_api as api;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use cagents::{
    chat::{self, step_title},
    terminal::ipc::ServerResponse,
};

const IMAGE_PAGE_BYTES: usize = 192 * 1024;
const MAX_UPLOAD_EDGE: u32 = 2048;
const MAX_UPLOAD_DECODE: usize = 32 * 1024 * 1024;
const MAX_ITEM_BYTES: usize = 64 * 1024;
const MAX_PATH_BYTES: usize = 4 * 1024;
const MAX_CURSOR_BYTES: usize = 512;

pub enum Request {
    Output {
        item: String,
        cursor: Option<String>,
    },
    Diff {
        item: String,
        path: String,
        cursor: Option<String>,
    },
    Image {
        item: String,
        cursor: Option<String>,
    },
}

impl Request {
    fn target(&self) -> (u8, &str, &str, Option<&str>) {
        match self {
            Self::Output { item, cursor } => (0, item, "", cursor.as_deref()),
            Self::Diff { item, path, cursor } => (1, item, path, cursor.as_deref()),
            Self::Image { item, cursor } => (2, item, "", cursor.as_deref()),
        }
    }

    pub fn validate(&self) -> Result<(), api::Error> {
        let (_, item, path, cursor) = self.target();
        if item.len() > MAX_ITEM_BYTES || path.len() > MAX_PATH_BYTES {
            return Err(error(
                api::ErrorCode::BadRequest,
                "This transcript detail has an invalid item or path.",
            ));
        }
        if cursor.is_some_and(|cursor| cursor.len() > MAX_CURSOR_BYTES) {
            return Err(bad_cursor());
        }
        Ok(())
    }
}

/// Each phone connection may queue one detail request and hold one image
/// between pages, even when it follows several conversations.
#[derive(Default)]
pub struct Shared {
    slot: Arc<()>,
    image: Mutex<Option<ImageTransfer>>,
}

impl Shared {
    // Only the bridge's input thread admits requests. The worker keeps the
    // returned lease until it can answer, including while the daemon reads.
    pub fn reserve(&self) -> Option<Arc<()>> {
        (Arc::strong_count(&self.slot) == 1).then(|| self.slot.clone())
    }
}

pub struct Scope {
    identity: Uuid,
    shared: Arc<Shared>,
    /// The watched conversation's directory, which the phone's file paths
    /// are named relative to.
    directory: PathBuf,
}

impl Scope {
    pub fn new(shared: Arc<Shared>, directory: PathBuf) -> Self {
        Self {
            identity: Uuid::new_v4(),
            shared,
            directory,
        }
    }

    fn binding(&self, kind: u8, item: &str, path: &str) -> String {
        let mut hash = Sha256::new();
        hash.update(self.identity.as_bytes());
        hash.update([kind]);
        hash.update((item.len() as u64).to_le_bytes());
        hash.update(item.as_bytes());
        hash.update(path.as_bytes());
        hex(&hash.finalize())
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        let mut image = self
            .shared
            .image
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if image
            .as_ref()
            .is_some_and(|image| image.watch == self.identity)
        {
            *image = None;
        }
    }
}

#[derive(Serialize, Deserialize)]
struct CursorPage {
    binding: String,
    #[serde(flatten)]
    position: Continuation,
}

/// The source and its held prefix stay fixed across output pages. Diff
/// continuations carry the cache's revision, which it validates before reading.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Continuation {
    Output {
        source: chat::TextCopySource,
        offset: u64,
    },
    Diff {
        position: chat::FilePatchCursor,
        revision: u64,
    },
    Image {
        transfer: Uuid,
        offset: usize,
    },
}

impl Continuation {
    fn parse(cursor: Option<&str>, binding: &str) -> Result<Option<Self>, api::Error> {
        cursor
            .map(|cursor| {
                let page: CursorPage = serde_json::from_str(cursor).map_err(|_| bad_cursor())?;
                if page.binding != binding {
                    return Err(bad_cursor());
                }
                Ok(page.position)
            })
            .transpose()
    }

    fn encode(self, binding: String) -> String {
        serde_json::to_string(&CursorPage {
            binding,
            position: self,
        })
        .expect("mobile detail cursor encodes as JSON")
    }
}

pub enum Read {
    Output {
        source: chat::TextCopySource,
        offset: u64,
        binding: String,
    },
    Diff {
        key: chat::FileChangeKey,
        position: Option<chat::FilePatchCursor>,
        revision: u64,
        binding: String,
    },
}

impl Read {
    pub fn command(&self) -> chat::Command {
        match self {
            Self::Output { source, offset, .. } => chat::Command::ReadTextCopy {
                source: source.clone(),
                offset: *offset,
            },
            Self::Diff {
                key,
                position,
                revision,
                ..
            } => chat::Command::LoadFileChangePatches {
                request_id: 0,
                key: key.clone(),
                cursor: position.clone(),
                revision: *revision,
            },
        }
    }

    pub fn finish(self, response: ServerResponse) -> Result<api::DetailPage, api::Error> {
        match (self, response) {
            (
                Self::Output {
                    source,
                    offset,
                    binding,
                },
                ServerResponse::ChatTextCopy { page, .. },
            ) if page.source == source && page.offset == offset => {
                let next = (!page.done).then(|| {
                    Continuation::Output {
                        source,
                        offset: offset + page.text.len() as u64,
                    }
                    .encode(binding)
                });
                Ok(api::DetailPage {
                    next,
                    body: api::DetailBody::Output { text: page.text },
                })
            }
            (
                Self::Diff { key, binding, .. },
                ServerResponse::ChatFileChangePatches { page, .. },
            ) if page.key == key => {
                if let Some(message) = page.error {
                    return Err(error(api::ErrorCode::Unavailable, &message));
                }
                let next = page.next.map(|position| {
                    Continuation::Diff {
                        position,
                        revision: page.revision,
                    }
                    .encode(binding)
                });
                let patches = page
                    .patches
                    .into_iter()
                    .map(|patch| api::DiffPart {
                        item: patch.item_id,
                        offset: patch.offset,
                        text: patch.diff,
                    })
                    .collect();
                Ok(api::DetailPage {
                    next,
                    body: api::DetailBody::Diff { patches },
                })
            }
            _ => Err(error(
                api::ErrorCode::Internal,
                "The computer returned an unexpected transcript page.",
            )),
        }
    }
}

pub enum Page {
    Daemon(Read),
    Local(api::DetailPage),
}

/// The single image held between pages for a phone connection.
struct ImageTransfer {
    watch: Uuid,
    id: Uuid,
    receipt: Uuid,
    bytes: Vec<u8>,
    next: usize,
}

pub fn read(
    request: Request,
    snapshot: &chat::Snapshot,
    scope: &Scope,
) -> Result<Page, api::Error> {
    let (kind, id, path, cursor) = request.target();
    let binding = scope.binding(kind, id, path);
    let cursor = Continuation::parse(cursor, &binding)?;
    let (index, item) = snapshot
        .items
        .iter()
        .enumerate()
        .find(|(_, item)| item.id == id)
        .ok_or_else(|| {
            error(
                api::ErrorCode::NotFound,
                "This item is no longer in the watched transcript.",
            )
        })?;
    match (request, &item.content) {
        (
            Request::Output { .. },
            chat::ItemContent::Command { .. } | chat::ItemContent::Tool { .. },
        ) => {
            let source = snapshot
                .text_copy_sources
                .conversation
                .get(index)
                .and_then(Option::as_ref)
                .ok_or_else(|| {
                    error(
                        api::ErrorCode::Unavailable,
                        "The computer no longer has the complete saved output.",
                    )
                })?;
            let (source, offset) = match cursor {
                None => (source.clone(), 0),
                Some(Continuation::Output {
                    source: prefix,
                    offset,
                }) if prefix.cache == source.cache
                    && prefix.scope == source.scope
                    && prefix.token == source.token
                    && prefix.revision == source.revision
                    && prefix.bytes <= source.bytes
                    && offset < prefix.bytes =>
                {
                    (prefix, offset)
                }
                _ => return Err(bad_cursor()),
            };
            Ok(Page::Daemon(Read::Output {
                source,
                offset,
                binding,
            }))
        }
        (Request::Diff { path, .. }, chat::ItemContent::Changes { changes, .. }) => {
            let change = changed_file(changes, &path, &scope.directory).ok_or_else(no_detail)?;
            let (position, revision) = match cursor {
                None => (None, 0),
                Some(Continuation::Diff { position, revision }) => (Some(position), revision),
                _ => return Err(bad_cursor()),
            };
            Ok(Page::Daemon(Read::Diff {
                key: chat::FileChangeKey {
                    source: chat::FileChangeSource::Conversation,
                    path: change.path.clone(),
                },
                position,
                revision,
                binding,
            }))
        }
        (
            Request::Image { .. },
            chat::ItemContent::Image {
                reference: Some(reference),
                ..
            },
        ) => scope
            .image_page(reference, binding, cursor)
            .map(Page::Local),
        _ => Err(no_detail()),
    }
}

fn no_detail() -> api::Error {
    error(api::ErrorCode::NotFound, "This item has no such detail.")
}

/// The change among `changes` that `path` names: as the daemon wrote it,
/// which older phones send, or as the phone is now sent it, relative to
/// `directory`.
fn changed_file<'a>(
    changes: &'a [chat::FileChange],
    path: &str,
    directory: &std::path::Path,
) -> Option<&'a chat::FileChange> {
    changes
        .iter()
        .find(|change| change.path == path)
        .or_else(|| {
            changes
                .iter()
                .find(|change| step_title::edited_file(&change.path, directory) == path)
        })
}

impl Scope {
    fn image_page(
        &self,
        reference: &chat::ImageReference,
        binding: String,
        cursor: Option<Continuation>,
    ) -> Result<api::DetailPage, api::Error> {
        let mut transfer = match cursor {
            None => {
                // Release the previous transfer before opening a new file.
                *self.shared.image.lock().unwrap() = None;
                let bytes = chat::attachment_assets::read(reference, api::MAX_DOWNLOAD_IMAGE_BYTES)
                    .map_err(|failure| error(api::ErrorCode::Unavailable, &failure.to_string()))?;
                ImageTransfer {
                    watch: self.identity,
                    id: Uuid::new_v4(),
                    receipt: reference.id,
                    bytes,
                    next: 0,
                }
            }
            Some(Continuation::Image { transfer, offset }) => {
                let mut held = self.shared.image.lock().unwrap();
                if !held.as_ref().is_some_and(|image| {
                    image.watch == self.identity
                        && image.id == transfer
                        && image.receipt == reference.id
                        && image.next == offset
                }) {
                    return Err(bad_cursor());
                }
                held.take().expect("contiguous image transfer")
            }
            _ => return Err(bad_cursor()),
        };
        let end = (transfer.next + IMAGE_PAGE_BYTES).min(transfer.bytes.len());
        let base64 = STANDARD.encode(&transfer.bytes[transfer.next..end]);
        let next = (end < transfer.bytes.len()).then(|| {
            transfer.next = end;
            let cursor = Continuation::Image {
                transfer: transfer.id,
                offset: end,
            }
            .encode(binding);
            *self.shared.image.lock().unwrap() = Some(transfer);
            cursor
        });
        Ok(api::DetailPage {
            next,
            body: api::DetailBody::Image { base64 },
        })
    }
}

/// The message with `images` and then `files`, which are already on this
/// computer, as the conversation takes it, after each image is stored here.
/// `conversation.send_image` is a list of one image. What would refuse the message is checked, and every image decoded,
/// before any is stored, so a message refused as malformed or unsendable
/// leaves nothing behind.
pub fn upload(
    snapshot: &chat::Snapshot,
    text: String,
    images: Vec<api::ImageUpload>,
    files: Vec<chat::Attachment>,
    mode: api::SendMode,
) -> Result<chat::Command, api::Error> {
    if snapshot.exited || snapshot.read_only_reason.is_some() {
        return Err(error(
            api::ErrorCode::NotAllowed,
            "This conversation is read-only.",
        ));
    }
    if !snapshot.capabilities.attachments {
        return Err(error(
            api::ErrorCode::NotAllowed,
            if files.is_empty() {
                "This conversation cannot receive images."
            } else {
                "This conversation cannot receive files."
            },
        ));
    }
    if (images.is_empty() && files.is_empty()) || images.len() > api::MAX_UPLOAD_IMAGES {
        return Err(error(
            api::ErrorCode::BadRequest,
            &format!(
                "Send 1 to {} images with a message.",
                api::MAX_UPLOAD_IMAGES
            ),
        ));
    }
    if text.len() > api::MAX_IMAGE_TEXT_BYTES
        || images
            .iter()
            .any(|image| image.name.len() > api::MAX_IMAGE_NAME_BYTES)
    {
        return Err(error(
            api::ErrorCode::BadRequest,
            "The message or an image name is too long.",
        ));
    }
    let mode = match mode {
        api::SendMode::Send => chat::PromptMode::Send,
        api::SendMode::Steer => chat::PromptMode::Steer,
        api::SendMode::Queue => chat::PromptMode::Queue,
        api::SendMode::Unknown => {
            return Err(error(
                api::ErrorCode::BadRequest,
                "The sending mode is unsupported.",
            ));
        }
    };
    let placeholders: Vec<_> = images
        .iter()
        .map(|image| chat::Attachment::file(&image.name))
        .chain(files.iter().cloned())
        .collect();
    super::conversation::submission(snapshot, &text, &placeholders, mode)?;
    let decoded = images
        .iter()
        .map(|image| decode_upload(&image.png_base64))
        .collect::<Result<Vec<_>, _>>()?;
    // A store that fails part way leaves the images before it stored, as
    // a message the daemon refuses leaves its images: stored images are
    // removed only by the person, on the computer.
    let mut attachments = images
        .iter()
        .zip(&decoded)
        .map(|(image, bytes)| {
            chat::attachment_assets::stage_validated(
                bytes,
                &image.name,
                "png",
                api::MAX_UPLOAD_IMAGE_BYTES as u64,
            )
            .map_err(|message| error(api::ErrorCode::Unavailable, &message))
        })
        .collect::<Result<Vec<_>, _>>()?;
    attachments.extend(files);
    Ok(chat::Command::Prompt {
        text: attachments.iter().fold(text, with_reference),
        attachments,
        mode,
    })
}

/// The daemon sends an image where the text names it, and refuses text that
/// leaves an attached image unnamed. The phone cannot know the number the
/// computer's image store assigns, so the bridge, which stages each image,
/// names it: after the text, unless the text already does.
fn with_reference(mut text: String, attachment: &chat::Attachment) -> String {
    let Some(reference) = &attachment.reference else {
        return text;
    };
    let token = reference.token();
    if !text.contains(&token) {
        if !text.is_empty() && !text.ends_with(char::is_whitespace) {
            // On a line of its own, it cannot fall on a closing code fence.
            text.push(if text.contains('\n') { '\n' } else { ' ' });
        }
        text.push_str(&token);
    }
    text
}

fn decode_upload(encoded: &str) -> Result<Vec<u8>, api::Error> {
    let invalid = || {
        error(
            api::ErrorCode::BadRequest,
            "Choose a valid PNG no larger than 512 KiB and 2048 × 2048 pixels.",
        )
    };
    if encoded.len() > api::MAX_UPLOAD_IMAGE_BYTES.div_ceil(3) * 4 {
        return Err(invalid());
    }
    let bytes = STANDARD.decode(encoded).map_err(|_| invalid())?;
    if bytes.len() > api::MAX_UPLOAD_IMAGE_BYTES {
        return Err(invalid());
    }
    let mut decoder = png::Decoder::new(Cursor::new(&bytes));
    decoder.set_limits(png::Limits {
        bytes: MAX_UPLOAD_DECODE,
    });
    let header = decoder.read_header_info().map_err(|_| invalid())?;
    if header.width > MAX_UPLOAD_EDGE || header.height > MAX_UPLOAD_EDGE {
        return Err(invalid());
    }
    let mut reader = decoder.read_info().map_err(|_| invalid())?;
    if reader.info().animation_control.is_some() {
        return Err(invalid());
    }
    let size = reader
        .output_buffer_size()
        .filter(|size| *size <= MAX_UPLOAD_DECODE)
        .ok_or_else(invalid)?;
    reader
        .next_frame(&mut vec![0; size])
        .map_err(|_| invalid())?;
    reader.finish().map_err(|_| invalid())?;
    Ok(bytes)
}

fn bad_cursor() -> api::Error {
    error(
        api::ErrorCode::BadRequest,
        "This page is no longer available. Open the detail again.",
    )
}

fn error(code: api::ErrorCode, message: &str) -> api::Error {
    api::Error {
        open_url: None,
        code,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut writer = png::Encoder::new(&mut bytes, width, height)
            .write_header()
            .unwrap();
        writer
            .write_image_data(&vec![0; width as usize * height as usize])
            .unwrap();
        writer.finish().unwrap();
        bytes
    }

    fn photo(name: &str) -> api::ImageUpload {
        api::ImageUpload {
            name: name.into(),
            png_base64: STANDARD.encode(png(1, 1)),
        }
    }

    fn attachable() -> chat::Snapshot {
        chat::Snapshot {
            capabilities: chat::Capabilities {
                attachments: true,
                compact: true,
                ..chat::Capabilities::default()
            },
            ..chat::Snapshot::default()
        }
    }

    /// The prompt's text and its images' references, in order.
    fn sent(command: chat::Command) -> (String, Vec<String>) {
        let chat::Command::Prompt {
            text, attachments, ..
        } = command
        else {
            panic!("an upload is a prompt");
        };
        let references = attachments
            .iter()
            .map(|attachment| attachment.reference.as_ref().unwrap().token())
            .collect();
        (text, references)
    }

    #[test]
    fn several_images_go_in_one_prompt_each_named_unless_the_text_names_it() {
        let snapshot = attachable();
        chat::attachment_assets::with_test_image(|_| {
            let images = vec![photo("a.png"), photo("b.png"), photo("c.png")];
            assert_eq!(
                sent(
                    upload(
                        &snapshot,
                        "Compare these".into(),
                        images,
                        Vec::new(),
                        api::SendMode::Queue
                    )
                    .unwrap()
                ),
                (
                    "Compare these [Image 2] [Image 3] [Image 4]".into(),
                    vec!["[Image 2]".into(), "[Image 3]".into(), "[Image 4]".into()]
                )
            );
            let images = vec![photo("a.png"), photo("b.png")];
            assert_eq!(
                sent(
                    upload(
                        &snapshot,
                        "Is [Image 6] like this?\n".into(),
                        images,
                        Vec::new(),
                        api::SendMode::Send
                    )
                    .unwrap()
                ),
                (
                    "Is [Image 6] like this?\n[Image 5]".into(),
                    vec!["[Image 5]".into(), "[Image 6]".into()]
                )
            );
            let most = vec![photo("a.png"); api::MAX_UPLOAD_IMAGES];
            let (_, references) = sent(
                upload(
                    &snapshot,
                    String::new(),
                    most,
                    Vec::new(),
                    api::SendMode::Send,
                )
                .unwrap(),
            );
            assert_eq!(references.len(), api::MAX_UPLOAD_IMAGES);
        });
    }

    #[test]
    fn files_follow_the_images_and_need_no_mention_in_the_text() {
        let file = || chat::Attachment::file("/fixture/uploads/build.log");
        chat::attachment_assets::with_test_image(|_| {
            let send = |text: &str, images, mode| {
                upload(&attachable(), text.into(), images, vec![file()], mode)
            };
            let Ok(chat::Command::Prompt {
                text, attachments, ..
            }) = send(
                "Why does it fail?",
                vec![photo("a.png")],
                api::SendMode::Queue,
            )
            else {
                panic!("an upload is a prompt");
            };
            assert_eq!(text, "Why does it fail? [Image 2]");
            assert_eq!(attachments.len(), 2);
            assert_eq!(attachments[1], file());
            let Ok(chat::Command::Prompt {
                text, attachments, ..
            }) = send("", Vec::new(), api::SendMode::Queue)
            else {
                panic!("an upload is a prompt");
            };
            assert_eq!((text.as_str(), attachments), ("", vec![file()]));
            assert_eq!(
                send("/compact", Vec::new(), api::SendMode::Send)
                    .unwrap_err()
                    .code,
                api::ErrorCode::BadRequest
            );
        });
    }

    #[test]
    fn a_refused_message_stores_none_of_its_images() {
        let snapshot = attachable();
        chat::attachment_assets::with_test_image(|_| {
            let refused = |text: &str, images: Vec<api::ImageUpload>| {
                upload(
                    &snapshot,
                    text.into(),
                    images,
                    Vec::new(),
                    api::SendMode::Send,
                )
                .unwrap_err()
                .code
            };
            assert_eq!(refused("", Vec::new()), api::ErrorCode::BadRequest);
            assert_eq!(
                refused("", vec![photo("a.png"); api::MAX_UPLOAD_IMAGES + 1]),
                api::ErrorCode::BadRequest
            );
            let long_name = "a".repeat(api::MAX_IMAGE_NAME_BYTES + 1);
            assert_eq!(
                refused("", vec![photo("a.png"), photo(&long_name)]),
                api::ErrorCode::BadRequest
            );
            assert_eq!(
                refused(
                    &"a".repeat(api::MAX_IMAGE_TEXT_BYTES + 1),
                    vec![photo("a.png")]
                ),
                api::ErrorCode::BadRequest
            );
            // A command with images, and a later image that isn't a PNG,
            // refuse the message before the earlier images are stored.
            assert_eq!(
                refused("/compact", vec![photo("a.png"), photo("b.png")]),
                api::ErrorCode::BadRequest
            );
            let broken = api::ImageUpload {
                name: "b.png".into(),
                png_base64: STANDARD.encode(b"not a png"),
            };
            assert_eq!(
                refused("Look", vec![photo("a.png"), broken]),
                api::ErrorCode::BadRequest
            );
            let read_only = chat::Snapshot {
                read_only_reason: Some("Closed".into()),
                ..attachable()
            };
            assert_eq!(
                upload(
                    &read_only,
                    String::new(),
                    vec![photo("a.png")],
                    Vec::new(),
                    api::SendMode::Send
                )
                .unwrap_err()
                .code,
                api::ErrorCode::NotAllowed
            );
            // The store numbered only the image it started with.
            assert_eq!(
                sent(
                    upload(
                        &snapshot,
                        String::new(),
                        vec![photo("a.png")],
                        Vec::new(),
                        api::SendMode::Send
                    )
                    .unwrap()
                ),
                ("[Image 2]".into(), vec!["[Image 2]".into()])
            );
        });
    }

    #[test]
    fn upload_verifies_png_bytes_and_refuses_dimensions_before_decoding_pixels() {
        let valid = png(1, 1);
        assert_eq!(decode_upload(&STANDARD.encode(&valid)).unwrap(), valid);
        assert!(decode_upload(&STANDARD.encode(png(MAX_UPLOAD_EDGE + 1, 1))).is_err());
        assert!(decode_upload(&STANDARD.encode(&valid[..valid.len() / 2])).is_err());
        assert!(decode_upload(&STANDARD.encode(vec![0; api::MAX_UPLOAD_IMAGE_BYTES + 1])).is_err());
    }

    #[test]
    fn upload_names_the_staged_image_in_text_that_does_not() {
        let snapshot = chat::Snapshot {
            capabilities: chat::Capabilities {
                attachments: true,
                ..chat::Capabilities::default()
            },
            ..chat::Snapshot::default()
        };
        let send = |text: &str| {
            let chat::Command::Prompt {
                text, attachments, ..
            } = upload(
                &snapshot,
                text.into(),
                vec![photo("photo.png")],
                Vec::new(),
                api::SendMode::Send,
            )
            .unwrap()
            else {
                panic!("an upload is a prompt");
            };
            let [attachment] = attachments.as_slice() else {
                panic!("an upload carries one image");
            };
            (text, attachment.reference.as_ref().unwrap().token())
        };
        // The store has already numbered one image, so the phone's would-be
        // `[Image 1]` names another image and the upload's own is appended.
        chat::attachment_assets::with_test_image(|_| {
            assert_eq!(
                send("What is wrong here? [Image 1]"),
                (
                    "What is wrong here? [Image 1] [Image 2]".into(),
                    "[Image 2]".into()
                )
            );
            assert_eq!(
                send("See [Image 3], the left edge."),
                ("See [Image 3], the left edge.".into(), "[Image 3]".into())
            );
            assert_eq!(send(""), ("[Image 4]".into(), "[Image 4]".into()));
        });
    }

    #[test]
    fn a_reference_follows_the_text_without_joining_its_last_line() {
        let attachment = chat::attachment_assets::with_test_image(|image| image);
        let token = attachment.reference.as_ref().unwrap().token();
        let appended = |text: &str| with_reference(text.into(), &attachment);
        assert_eq!(appended("Look"), format!("Look {token}"));
        assert_eq!(appended("Look\n"), format!("Look\n{token}"));
        assert_eq!(
            appended("```\ncode\n```"),
            format!("```\ncode\n```\n{token}")
        );
        assert_eq!(
            appended(&format!("{token} first")),
            format!("{token} first")
        );
        let file = chat::Attachment::file("/tmp/notes.txt");
        assert_eq!(with_reference("Look".into(), &file), "Look");
    }

    #[test]
    fn output_continuations_read_the_original_prefix_and_refuse_replacements() {
        let mut source = chat::TextCopySource {
            cache: Uuid::new_v4(),
            scope: chat::TextCopyScope::Conversation,
            token: 9,
            revision: 13,
            bytes: 20,
        };
        let prefix = source.clone();
        let scope = Scope::new(Arc::default(), PathBuf::new());
        let offset = 4;
        let cursor = Continuation::Output {
            source: prefix.clone(),
            offset,
        }
        .encode(scope.binding(0, "tool", ""));
        source.bytes = 25;
        let mut snapshot = chat::Snapshot {
            items: vec![Arc::new(chat::Item {
                id: "tool".into(),
                role: chat::Role::Assistant,
                started_at: None,
                at: None,
                content: chat::ItemContent::Tool {
                    name: "test".into(),
                    input: String::new(),
                    output: String::new(),
                    status: chat::ToolStatus::Running,
                },
            })],
            ..Default::default()
        };
        snapshot.text_copy_sources.conversation = vec![Some(source.clone())];
        let request = || Request::Output {
            item: "tool".into(),
            cursor: Some(cursor.clone()),
        };
        assert!(matches!(
            read(request(), &snapshot, &scope),
            Ok(Page::Daemon(Read::Output { source, offset: 4, .. })) if source == prefix
        ));
        assert!(
            read(
                request(),
                &snapshot,
                &Scope::new(Arc::default(), PathBuf::new())
            )
            .is_err()
        );
        source.revision += 1;
        snapshot.text_copy_sources.conversation = vec![Some(source)];
        assert!(read(request(), &snapshot, &scope).is_err());
    }

    #[test]
    fn diff_cursors_belong_to_the_original_item_path_and_watch() {
        let shared = Arc::new(Shared::default());
        let scope = Scope::new(shared.clone(), PathBuf::new());
        let replacement = Scope::new(shared, PathBuf::new());
        let first = "src/first.rs";
        let second = "src/second.rs";
        let item = |id: &str| {
            Arc::new(chat::Item {
                id: id.into(),
                role: chat::Role::Assistant,
                at: None,
                started_at: None,
                content: chat::ItemContent::Changes {
                    status: chat::ToolStatus::Succeeded,
                    changes: [first, second]
                        .into_iter()
                        .map(|path| chat::FileChange {
                            path: path.into(),
                            kind: chat::ChangeKind::Updated,
                            diff: String::new(),
                            lines: chat::LineOrigin::File,
                            patch_too_large: false,
                        })
                        .collect(),
                },
            })
        };
        let snapshot = chat::Snapshot {
            items: vec![item("first"), item("second")],
            ..Default::default()
        };
        let cursor = Continuation::Diff {
            position: chat::FilePatchCursor {
                ordinal: 5,
                file_index: 1,
                offset: 10,
            },
            revision: 3,
        }
        .encode(scope.binding(1, "first", first));
        let request = |item: &str, path: &str| Request::Diff {
            item: item.into(),
            path: path.into(),
            cursor: Some(cursor.clone()),
        };

        assert!(matches!(
            read(request("first", first), &snapshot, &scope),
            Ok(Page::Daemon(Read::Diff { .. }))
        ));
        assert!(read(request("first", second), &snapshot, &scope).is_err());
        assert!(read(request("second", first), &snapshot, &scope).is_err());
        assert!(read(request("first", first), &snapshot, &replacement).is_err());
    }

    /// The phone is sent a changed file's path relative to the
    /// conversation's directory, and an older one the daemon's own path;
    /// either opens the change, read by the daemon's path.
    #[test]
    fn a_diff_is_found_by_the_path_the_phone_was_sent() {
        let scope = Scope::new(Arc::default(), PathBuf::from("/home/person/project"));
        let absolute = "/home/person/project/src/lib.rs";
        let snapshot = chat::Snapshot {
            items: vec![Arc::new(chat::Item {
                id: "edit".into(),
                role: chat::Role::Assistant,
                at: None,
                started_at: None,
                content: chat::ItemContent::Changes {
                    status: chat::ToolStatus::Succeeded,
                    changes: vec![chat::FileChange {
                        path: absolute.into(),
                        kind: chat::ChangeKind::Updated,
                        diff: String::new(),
                        lines: chat::LineOrigin::File,
                        patch_too_large: false,
                    }],
                },
            })],
            ..Default::default()
        };
        let key = |path: &str| match read(
            Request::Diff {
                item: "edit".into(),
                path: path.into(),
                cursor: None,
            },
            &snapshot,
            &scope,
        ) {
            Ok(Page::Daemon(Read::Diff { key, .. })) => Ok(key.path),
            Ok(_) => panic!("a diff reads from the daemon"),
            Err(error) => Err(error.code),
        };
        assert_eq!(key("src/lib.rs"), Ok(absolute.to_owned()));
        assert_eq!(key(absolute), Ok(absolute.to_owned()));
        assert_eq!(key("src/main.rs"), Err(api::ErrorCode::NotFound));
    }

    #[test]
    fn validates_detail_sizes_before_queueing() {
        assert!(
            Request::Output {
                item: "a".repeat(MAX_ITEM_BYTES + 1),
                cursor: None,
            }
            .validate()
            .is_err()
        );
        assert!(
            Request::Diff {
                item: "item".into(),
                path: "a".repeat(MAX_PATH_BYTES + 1),
                cursor: None,
            }
            .validate()
            .is_err()
        );
        assert!(
            Request::Image {
                item: "item".into(),
                cursor: Some("a".repeat(MAX_CURSOR_BYTES + 1)),
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn images_without_owned_receipts_are_only_described() {
        let snapshot = chat::Snapshot {
            items: vec![Arc::new(chat::Item {
                id: "image".into(),
                role: chat::Role::Assistant,
                at: None,
                started_at: None,
                content: chat::ItemContent::Image {
                    path: "chat-1/image.png".into(),
                    description: "An image".into(),
                    reference: None,
                    steered: false,
                },
            })],
            ..Default::default()
        };
        let scope = Scope::new(Arc::default(), PathBuf::new());
        assert!(matches!(
            read(
                Request::Image {
                    item: "image".into(),
                    cursor: None
                },
                &snapshot,
                &scope
            ),
            Err(api::Error {
                code: api::ErrorCode::NotFound,
                ..
            }),
        ));
    }
}
