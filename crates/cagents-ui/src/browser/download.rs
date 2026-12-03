//! Fetches a page Servo could not render as a file.
//!
//! Servo has no downloads, and the document it shows in place of such a page
//! has an opaque origin, so not even the page itself can read the response
//! again. The application fetches the URL once more instead, with a client
//! built as Servo builds its own (hyper over rustls, verified by the
//! platform's certificate store), using Servo's user agent and its cookies
//! for each URL until a redirect crosses origins.
//! It is a plain GET with no proxy, so a page that only a POST or a proxy
//! produced fails here and is left to the system browser. The response goes
//! to a fresh directory under the application's cache, named as the server
//! or the URL names it, so a viewer or another application shows a
//! recognizable name.

use std::{
    fs::{self, File, Permissions},
    io,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use cagents_ui_kit::editor::MAX_DOCUMENT_BYTES;
use cosmic::iced::futures::{SinkExt, Stream, channel::mpsc::Sender};
use http_body_util::{BodyExt, Empty};
use hyper::{
    StatusCode,
    body::Bytes,
    header::{self, HeaderMap},
};
use tokio::{io::AsyncWriteExt, sync::oneshot};
use url::Url;

use super::content::{CookieRequest, UnrenderableDocument, is_pdf_type};
#[cfg(test)]
use crate::browser_cache::{CACHE_LIFETIME, prune};
use crate::browser_cache::{maintain, private_directory};

/// A server may redirect this many times before the fetch stops following.
const MAX_REDIRECTS: usize = 10;

/// How long a server may take to answer, or to send the next part of the
/// file, before the fetch gives up.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// How often a running fetch reports how far it has got.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// The longest file name a fetch writes, in bytes; most file systems allow 255.
const MAX_FILE_NAME: usize = 200;

/// How far into a file a PDF's signature may start.
const PDF_SIGNATURE_WINDOW: u16 = 1024;

/// How a fetch is getting on.
#[derive(Debug, Clone)]
pub enum FetchProgress {
    /// `received` bytes so far, of `total` when the server said.
    Receiving {
        received: u64,
        total: Option<u64>,
    },
    Finished(Result<Fetched, FetchFailure>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchFailure {
    PreviewTooLarge,
    Other(String),
}

impl From<String> for FetchFailure {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&str> for FetchFailure {
    fn from(message: &str) -> Self {
        Self::Other(message.to_owned())
    }
}

/// Only a fetch for the in-pane preview has the renderer's size limit.
#[derive(Debug, Clone, Copy)]
pub enum FetchMode {
    Preview,
    Download,
}

/// A page fetched as a file.
#[derive(Debug, Clone)]
pub struct Fetched {
    pub path: PathBuf,
    pub bytes: u64,
    /// Whether the file starts like a PDF, whatever its server called it.
    pub is_pdf: bool,
    cache: Option<Arc<CachedDownload>>,
}

/// Holds the cache lock through removal or expiry renewal.
#[derive(Debug)]
struct CacheDirectory {
    tempdir: tempfile::TempDir,
    lock: File,
    handed_out: AtomicBool,
}

impl CacheDirectory {
    fn create(cache: &Path) -> io::Result<Self> {
        if let Some(parent) = cache.parent() {
            fs::create_dir_all(parent)?;
        }
        match fs::DirBuilder::new().mode(0o700).create(cache) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        private_directory(cache)?;
        let tempdir = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(cache)?;
        let lock = File::open(tempdir.path())?;
        lock.lock_shared()?;
        Ok(Self {
            tempdir,
            lock,
            handed_out: AtomicBool::new(false),
        })
    }
}

impl Drop for CacheDirectory {
    fn drop(&mut self) {
        // The desktop may outlive us. Renew before releasing the lock even
        // when runtime shutdown cancels the queued cleanup.
        if *self.handed_out.get_mut() {
            self.tempdir.disable_cleanup(true);
            let _ = self.lock.set_modified(SystemTime::now());
        }
    }
}

/// A completed download is shared by the preview and any outstanding work.
#[derive(Debug)]
struct CachedDownload {
    directory: Option<CacheDirectory>,
    runtime: tokio::runtime::Handle,
}

impl Drop for CachedDownload {
    fn drop(&mut self) {
        if let Some(directory) = self.directory.take() {
            // Unlinking a large file can block the UI.
            self.runtime.spawn_blocking(move || drop(directory));
        }
    }
}

impl Fetched {
    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    pub fn begin_external_open(self) -> ExternalOpen {
        ExternalOpen {
            fetched: self,
            may_have_opened: true,
        }
    }

    /// Release this consumer's cache lease after saving when the preview
    /// can use the user's saved copy.
    pub fn use_saved_copy(&mut self, path: &Path) {
        if self.cache.take().is_some() {
            self.path = path.to_owned();
        }
    }
}

/// Owns the file while the request runs. Losing the result can leave a
/// desktop application with the path, just like an acknowledged handoff.
pub struct ExternalOpen {
    fetched: Fetched,
    may_have_opened: bool,
}

impl ExternalOpen {
    pub fn finish(mut self, may_have_opened: bool) {
        self.may_have_opened = may_have_opened;
    }
}

impl Drop for ExternalOpen {
    fn drop(&mut self) {
        if self.may_have_opened
            && let Some(cache) = &self.fetched.cache
            && let Some(directory) = &cache.directory
        {
            directory.handed_out.store(true, Ordering::Relaxed);
        }
    }
}

/// Fetches `document` into a new directory under `cache`, reporting progress.
///
/// Dropping the stream stops the fetch and cleans up the partial file.
pub fn fetch_document(
    document: UnrenderableDocument,
    cache: PathBuf,
    mode: FetchMode,
) -> impl Stream<Item = FetchProgress> {
    let limit = match mode {
        FetchMode::Preview => Some(MAX_DOCUMENT_BYTES),
        FetchMode::Download => None,
    };
    fetch_with_limit(document, cache, limit)
}

fn fetch_with_limit(
    document: UnrenderableDocument,
    cache: PathBuf,
    limit: Option<u64>,
) -> impl Stream<Item = FetchProgress> {
    cosmic::iced::stream::channel(4, async move |mut output| {
        let result = fetch(&document, &cache, limit, &mut output).await;
        let _ = output.send(FetchProgress::Finished(result)).await;
    })
}

async fn fetch(
    document: &UnrenderableDocument,
    cache: &Path,
    limit: Option<u64>,
    output: &mut Sender<FetchProgress>,
) -> Result<Fetched, FetchFailure> {
    if document.url.scheme() == "file" {
        return local_file(&document.url, limit).await;
    }
    maintain(cache.to_owned()).await;

    let client = http_client()?;
    let mut url = document.url.clone();
    let mut send_cookies = true;
    let mut redirects = 0;
    let response = loop {
        let mut request = hyper::Request::get(url.as_str())
            .header(header::USER_AGENT, &document.user_agent)
            .header(header::ACCEPT, "*/*")
            // The bytes are saved as they are, so they must come as they are.
            .header(header::ACCEPT_ENCODING, "identity");
        if send_cookies && let Some(cookie) = document_cookies(document, &url).await? {
            request = request.header(header::COOKIE, cookie);
        }
        let request = request
            .body(
                Empty::<Bytes>::new()
                    .map_err(|never| match never {})
                    .boxed(),
            )
            .map_err(|_| "This address can't be fetched.".to_owned())?;
        let response = tokio::time::timeout(STALL_TIMEOUT, client.request(request))
            .await
            .map_err(|_| "The server didn't answer.".to_owned())?
            .map_err(|error| format!("The connection failed: {}", root_cause(&error)))?;
        if !response.status().is_redirection() {
            break response;
        }
        let Some(next) = redirect_target(&url, response.headers()) else {
            break response;
        };
        redirects += 1;
        if redirects > MAX_REDIRECTS {
            return Err("The server redirected too many times.".into());
        }
        // Once a redirect leaves the original origin, the rest of the chain
        // stays unauthenticated, even if it returns to that origin.
        send_cookies = send_cookies && next.origin() == url.origin();
        url = next;
    };
    let status = response.status();
    if !status.is_success() {
        return Err(status_message(status).into());
    }
    let headers = response.headers();
    if headers
        .get(header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|encoding| !encoding.trim().eq_ignore_ascii_case("identity"))
    {
        return Err("The server sent the file compressed, and it can't be saved as sent.".into());
    }
    let total = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    if let Some(total) = total {
        check_preview_size(total, limit)?;
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or(&document.content_type)
        .to_owned();
    // Quoted parameters may contain non-ASCII bytes. Keep the header's
    // delimiters and other parameters even when those bytes are not UTF-8.
    let disposition = headers
        .get(header::CONTENT_DISPOSITION)
        .map(|value| String::from_utf8_lossy(value.as_bytes()));
    let name = file_name(
        disposition.as_deref(),
        &url,
        document.only_pdf || is_pdf_type(&content_type),
    );

    let cache = cache.to_owned();
    let (directory, path, file) = tokio::task::spawn_blocking(move || {
        // The directory owns the file from creation. Once it is open, only
        // the descriptor is written and the path is published after flush.
        let directory = CacheDirectory::create(&cache)?;
        let path = directory.tempdir.path().join(name);
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        Ok::<_, io::Error>((directory, path, file))
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| write_failure(&error))?;
    let mut file = tokio::io::BufWriter::new(tokio::fs::File::from_std(file));
    let mut body = response.into_body();
    let mut received = 0u64;
    let mut head = Vec::with_capacity(usize::from(PDF_SIGNATURE_WINDOW));
    let mut reported = Instant::now();
    let _ = output
        .send(FetchProgress::Receiving { received, total })
        .await;
    while let Some(frame) = tokio::time::timeout(STALL_TIMEOUT, body.frame())
        .await
        .map_err(|_| "The download stalled.".to_owned())?
    {
        let frame =
            frame.map_err(|error| format!("The download stopped: {}", root_cause(&error)))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        received = received.saturating_add(data.len() as u64);
        check_preview_size(received, limit)?;
        if head.len() < usize::from(PDF_SIGNATURE_WINDOW) {
            let wanted = (usize::from(PDF_SIGNATURE_WINDOW) - head.len()).min(data.len());
            head.extend_from_slice(&data[..wanted]);
        }
        file.write_all(&data)
            .await
            .map_err(|error| write_failure(&error))?;
        if reported.elapsed() >= PROGRESS_INTERVAL {
            reported = Instant::now();
            let _ = output
                .send(FetchProgress::Receiving { received, total })
                .await;
        }
    }
    if total.is_some_and(|total| received < total) {
        return Err("The download stopped before the whole file arrived.".into());
    }
    let is_pdf = is_pdf(&head);
    if document.only_pdf && !is_pdf {
        return Err(
            "The site sent a page instead of the PDF, perhaps one asking to sign in.".into(),
        );
    }
    file.flush().await.map_err(|error| write_failure(&error))?;
    drop(file);
    Ok(Fetched {
        path,
        bytes: received,
        is_pdf,
        cache: Some(Arc::new(CachedDownload {
            directory: Some(directory),
            runtime: tokio::runtime::Handle::current(),
        })),
    })
}

fn check_preview_size(bytes: u64, limit: Option<u64>) -> Result<(), FetchFailure> {
    if limit.is_some_and(|limit| bytes > limit) {
        return Err(FetchFailure::PreviewTooLarge);
    }
    Ok(())
}

async fn document_cookies(
    document: &UnrenderableDocument,
    url: &Url,
) -> Result<Option<String>, String> {
    let unavailable = || "The browser couldn't read the site's cookies.".to_owned();
    let Some(lookup) = &document.cookies else {
        return Ok(None);
    };
    let (reply, cookies) = oneshot::channel();
    lookup
        .try_send(CookieRequest {
            url: url.clone(),
            navigation: document.navigation.clone(),
            reply,
        })
        .map_err(|_| unavailable())?;
    tokio::time::timeout(STALL_TIMEOUT, cookies)
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())
}

/// A client that connects as Servo's does: HTTP/1.1 or 2 over rustls, with
/// the platform's certificate verifier and the same cryptography provider.
fn http_client() -> Result<
    hyper_util::client::legacy::Client<
        hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
        http_body_util::combinators::BoxBody<Bytes, std::convert::Infallible>,
    >,
    String,
> {
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = rustls_platform_verifier::Verifier::new(provider.clone())
        .map_err(|error| format!("Secure connections aren't available: {error}"))?;
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("Secure connections aren't available: {error}"))?
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(verifier))
        .with_no_client_auth();
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .build();
    Ok(
        hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
            .build(connector),
    )
}

/// A `file:` page is already a file, so it is used where it is.
async fn local_file(url: &Url, limit: Option<u64>) -> Result<Fetched, FetchFailure> {
    let path = url
        .to_file_path()
        .map_err(|()| "This file's location can't be read.".to_owned())?;
    tokio::task::spawn_blocking(move || {
        let missing = |_| "The file is no longer there.".to_owned();
        check_preview_size(fs::metadata(&path).map_err(missing)?.len(), limit)?;
        let file = crate::file_read::Reader::open(&path).map_err(missing)?;
        let bytes = file.info.bytes;
        check_preview_size(bytes, limit)?;
        let head = file.read_once(PDF_SIGNATURE_WINDOW).map_err(missing)?;
        Ok(Fetched {
            path,
            bytes,
            is_pdf: is_pdf(&head),
            cache: None,
        })
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Copies a fetched file into `directory` under its own name or the first
/// free variant. Other readers can keep using the source during and after
/// the save, even if the saved copy is edited.
pub fn save_into(fetched: &Fetched, directory: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(directory)?;
    let name = fetched.file_name();
    let (stem, extension) = split_extension(&name);
    let source = crate::file_read::Reader::open(&fetched.path)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    if fetched.cache.is_some() {
        options.mode(0o600);
    }
    for attempt in 0..1000 {
        let candidate = directory.join(if attempt == 0 {
            name.clone()
        } else {
            format!("{stem} ({attempt}){extension}")
        });
        let target = match options.open(&candidate) {
            Ok(target) => target,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        if let Err(error) = source.copy_to(&target) {
            drop(target);
            let _ = fs::remove_file(&candidate);
            return Err(error);
        }
        return Ok(candidate);
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "every name for this file is taken",
    ))
}

fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    }
}

fn redirect_target(from: &Url, headers: &HeaderMap) -> Option<Url> {
    let location = headers.get(header::LOCATION)?.to_str().ok()?;
    let next = from.join(location).ok()?;
    matches!(next.scheme(), "http" | "https").then_some(next)
}

fn status_message(status: StatusCode) -> String {
    match status.canonical_reason() {
        Some(reason) => format!("The server answered {} {reason}.", status.as_u16()),
        None => format!("The server answered {}.", status.as_u16()),
    }
}

fn write_failure(error: &io::Error) -> String {
    format!("The file couldn't be saved: {error}")
}

/// The innermost error, which says what actually went wrong; hyper's own
/// messages only say which layer noticed.
fn root_cause(error: &(dyn std::error::Error + 'static)) -> String {
    let mut cause = error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    cause.to_string()
}

/// Whether `head`, the start of a file, is the start of a PDF.
fn is_pdf(head: &[u8]) -> bool {
    head.windows(5).any(|window| window == b"%PDF-")
}

/// The name a fetched file is saved under: the server's, the URL's last path
/// segment, or the host, made safe for a file system.
fn file_name(disposition: Option<&str>, url: &Url, pdf: bool) -> String {
    let segment = url
        .path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
        .map(percent_decode);
    let mut name = [
        disposition.and_then(disposition_file_name),
        segment,
        url.host_str().map(str::to_owned),
    ]
    .into_iter()
    .flatten()
    .map(|name| sanitize(&name))
    .find(|name| !name.is_empty())
    .unwrap_or_else(|| "download".to_owned());
    if pdf && !name.to_ascii_lowercase().ends_with(".pdf") {
        name.push_str(".pdf");
    }
    name
}

/// The `filename*` or `filename` parameter of a `Content-Disposition` header.
fn disposition_file_name(disposition: &str) -> Option<String> {
    let (_, mut parameters) = disposition.split_once(';')?;
    let mut plain = None;
    while let Some(separator) = parameters.find(['=', ';']) {
        let (key, rest) = parameters.split_at(separator);
        let (delimiter, rest) = rest.split_at(1);
        parameters = rest;
        if delimiter == ";" {
            continue;
        }
        let key = key.trim();
        let value = rest.trim_start();
        if let Some(quoted) = value.strip_prefix('"') {
            let Some((value, tail)) = quoted_parameter(quoted) else {
                break;
            };
            let (trailing, next) = split_parameter(tail);
            if trailing.trim().is_empty() && key.eq_ignore_ascii_case("filename") {
                plain = Some(value);
            }
            parameters = next;
        } else {
            let (value, next) = split_parameter(value);
            let value = value.trim_end();
            if key.eq_ignore_ascii_case("filename*")
                && let Some(name) = extended_filename(value)
            {
                return Some(name);
            }
            if key.eq_ignore_ascii_case("filename") {
                plain = Some(value.to_owned());
            }
            parameters = next;
        }
    }
    plain
}

fn split_parameter(text: &str) -> (&str, &str) {
    text.split_once(';').unwrap_or((text, ""))
}

/// Reads an HTTP quoted-string after its opening quote (RFC 9110 §5.6.4).
fn quoted_parameter(text: &str) -> Option<(String, &str)> {
    let mut chars = text.char_indices();
    let mut value = String::new();
    while let Some((index, character)) = chars.next() {
        match character {
            '"' => return Some((value, &text[index + 1..])),
            '\\' => value.push(chars.next()?.1),
            character => value.push(character),
        }
    }
    None
}

/// RFC 8187 encodes the extended filename as charset'language'value.
fn extended_filename(value: &str) -> Option<String> {
    if !value.is_ascii() {
        return None;
    }
    let (charset, rest) = value.split_once('\'')?;
    let (_, encoded) = rest.split_once('\'')?;
    (charset.eq_ignore_ascii_case("utf-8") && !encoded.is_empty()).then(|| percent_decode(encoded))
}

/// Decodes `%XX` escapes, keeping any that are malformed as written.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escaped = (bytes[index] == b'%')
            .then(|| bytes.get(index + 1..index + 3))
            .flatten()
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                decoded.push(byte);
                index += 3;
            }
            None => {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Whether `character` changes the order text is shown in, which would let a
/// name such as `invoice\u{202E}fdp.exe` display as `invoiceexe.pdf`.
fn reorders(character: char) -> bool {
    matches!(
        character,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Keeps a name to one path component a file system and a file manager both
/// show plainly: no separators, control characters or leading dots, and no
/// more than [`MAX_FILE_NAME`] bytes.
fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|character| match character {
            '/' | '\\' | ':' => '_',
            character if character.is_control() || reorders(character) => '_',
            character => character,
        })
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.').trim();
    let mut end = trimmed.len().min(MAX_FILE_NAME);
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].trim_end().to_owned()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[test]
    fn a_pdf_is_named_after_its_url_and_given_its_extension() {
        assert_eq!(
            file_name(None, &url("https://arxiv.org/pdf/2605.30154"), true),
            "2605.30154.pdf"
        );
        assert_eq!(
            file_name(None, &url("https://example.test/papers/Report.PDF"), true),
            "Report.PDF"
        );
        assert_eq!(
            file_name(None, &url("https://example.test/files/archive.zip"), false),
            "archive.zip"
        );
        assert_eq!(
            file_name(None, &url("https://example.test/a/b/"), false),
            "b",
            "a trailing slash names the last segment"
        );
        assert_eq!(
            file_name(None, &url("https://example.test/"), false),
            "example.test"
        );
        assert_eq!(
            file_name(None, &url("https://example.test/My%20Paper.pdf"), true),
            "My Paper.pdf"
        );
    }

    #[test]
    fn the_server_s_name_wins_and_is_made_safe() {
        let page = url("https://example.test/download?id=7");
        assert_eq!(
            file_name(Some("attachment; filename=\"notes.txt\""), &page, false),
            "notes.txt"
        );
        assert_eq!(
            file_name(
                Some(
                    "attachment; filename=\"fallback.pdf\"; filename*=UTF-8''r%C3%A9sum%C3%A9.pdf"
                ),
                &page,
                true
            ),
            "résumé.pdf"
        );
        assert_eq!(
            file_name(Some("attachment; filename=\"../../.bashrc\""), &page, false),
            "_.._.bashrc",
            "no separator or leading dot survives"
        );
        assert_eq!(
            file_name(Some("attachment; filename=\"...\""), &page, false),
            "download",
            "a name with nothing left falls back to the URL"
        );
    }

    #[test]
    fn quoted_filenames_keep_semicolons_and_unescape_quoted_pairs() {
        let page = url("https://example.test/download");
        for (disposition, expected) in [
            (r#"attachment; filename="a;b.pdf""#, "a;b.pdf"),
            (
                r#"attachment; note="x; filename=wrong"; FILENAME="a\";b\\c.pdf""#,
                "a\";b_c.pdf",
            ),
            (
                r#"attachment; filename="a;b.pdf"; filename*=UTF-8'en'm%C3%A9mo%3B.pdf"#,
                "mémo;.pdf",
            ),
            (
                r#"attachment; filename*=broken; filename="a;b.pdf""#,
                "a;b.pdf",
            ),
            (
                r#"attachment; filename="unterminated; filename=wrong"#,
                "download",
            ),
        ] {
            assert_eq!(file_name(Some(disposition), &page, false), expected);
        }
    }

    #[test]
    fn a_name_cannot_reorder_how_it_reads() {
        assert_eq!(sanitize("invoice\u{202E}fdp.exe"), "invoice_fdp.exe");
    }

    #[test]
    fn a_long_name_is_cut_on_a_character_boundary() {
        let long = "é".repeat(MAX_FILE_NAME);
        let name = sanitize(&long);
        assert!(name.len() <= MAX_FILE_NAME);
        assert!(name.chars().all(|character| character == 'é'));
    }

    #[test]
    fn a_pdf_is_known_by_its_signature_near_the_start() {
        assert!(is_pdf(b"%PDF-1.7\n"));
        assert!(
            is_pdf(b"\xef\xbb\xbf%PDF-1.4"),
            "a prefix before the signature is allowed"
        );
        assert!(!is_pdf(b"<html>"));
        assert!(!is_pdf(b""));
    }

    #[test]
    fn a_redirect_resolves_against_the_page_and_stays_on_the_web() {
        let mut headers = HeaderMap::new();
        headers.insert(header::LOCATION, "/pdf/2605.30154v2".parse().unwrap());
        assert_eq!(
            redirect_target(&url("https://arxiv.org/pdf/2605.30154"), &headers),
            Some(url("https://arxiv.org/pdf/2605.30154v2"))
        );
        headers.insert(header::LOCATION, "file:///etc/passwd".parse().unwrap());
        assert_eq!(
            redirect_target(&url("https://arxiv.org/pdf/1"), &headers),
            None
        );
    }

    #[test]
    fn navigating_away_before_the_save_worker_opens_the_source() {
        let root = tempfile::tempdir().unwrap();
        let runtime = test_runtime();
        let (document, preview) =
            runtime.block_on(fetch_preview_fixture(&root.path().join("cache")));
        drop(document);
        let source = preview.path.clone();
        let downloads = root.path().join("Downloads");
        fs::create_dir(&downloads).unwrap();
        fs::write(downloads.join("paper.pdf"), b"older").unwrap();

        let worker = preview.clone();
        drop(preview);
        let saved = runtime
            .block_on(async move {
                tokio::task::spawn_blocking(move || save_into(&worker, &downloads))
                    .await
                    .unwrap()
            })
            .unwrap();

        assert_eq!(saved.file_name().unwrap(), "paper (1).pdf");
        assert_eq!(fs::read(&saved).unwrap(), b"%PDF-");
        assert_eq!(
            fs::read(saved.with_file_name("paper.pdf")).unwrap(),
            b"older"
        );
        drop(runtime);
        assert!(!source.parent().unwrap().exists());
    }

    #[test]
    fn an_open_overlapping_save_keeps_the_handed_out_path_until_expiry() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let runtime = test_runtime();
        let (document, mut preview) = runtime.block_on(fetch_preview_fixture(&cache));
        drop(document);
        let worker = preview.clone();
        let handed_out = preview.path.clone();
        let opener = preview.clone().begin_external_open();
        let cache_dir = handed_out.parent().unwrap();
        let now = SystemTime::now();
        File::open(cache_dir)
            .unwrap()
            .set_modified(now - CACHE_LIFETIME * 2)
            .unwrap();

        let saved = save_into(&worker, &root.path().join("Downloads")).unwrap();
        preview.use_saved_copy(&saved);
        assert_eq!(preview.path, saved);
        drop(preview);
        drop(worker);
        prune(&cache, now);
        fs::write(&saved, b"edited").unwrap();
        assert_eq!(fs::read(&handed_out).unwrap(), b"%PDF-");

        // Shutdown can discard the queued release without running its worker.
        drop(runtime);
        opener.finish(true);
        prune(&cache, now + CACHE_LIFETIME / 2);
        assert_eq!(fs::read(&handed_out).unwrap(), b"%PDF-");
        prune(&cache, now + CACHE_LIFETIME * 2);
        assert!(!cache_dir.exists());
        assert_eq!(fs::read(saved).unwrap(), b"edited");
    }

    #[test]
    fn a_definite_open_failure_releases_the_in_flight_copy() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let runtime = test_runtime();
        let (_, preview) = runtime.block_on(fetch_preview_fixture(&cache));
        let path = preview.path.clone();
        let open = preview.begin_external_open();
        prune(&cache, SystemTime::now() + CACHE_LIFETIME * 2);
        assert!(path.exists());

        open.finish(false);
        drop(runtime);
        assert!(!path.exists());
    }

    #[test]
    fn an_unconfirmed_open_can_leave_the_copy_with_the_desktop() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let runtime = test_runtime();
        let (_, preview) = runtime.block_on(fetch_preview_fixture(&cache));
        let path = preview.path.clone();
        drop(preview.begin_external_open());
        drop(runtime);
        assert_eq!(fs::read(path).unwrap(), b"%PDF-");
    }

    #[test]
    fn a_local_pdf_is_probed_and_saved_as_a_copy() {
        let root = tempfile::tempdir().unwrap();
        let own = root.path().join("own.pdf");
        fs::write(&own, b"%PDF-").unwrap();
        let url = Url::from_file_path(&own).unwrap();
        let runtime = test_runtime();
        assert!(matches!(
            runtime.block_on(local_file(&url, Some(4))),
            Err(FetchFailure::PreviewTooLarge)
        ));
        let fetched = runtime.block_on(local_file(&url, Some(5))).unwrap();
        assert!(fetched.is_pdf);
        assert_eq!(fetched.bytes, 5);

        let downloads = root.path().join("Downloads");
        let first = save_into(&fetched, &downloads).unwrap();
        let second = save_into(&fetched, &downloads).unwrap();
        assert_eq!(first, downloads.join("own.pdf"));
        assert_eq!(second, downloads.join("own (1).pdf"));
        for path in [own, first, second] {
            assert_eq!(fs::read(path).unwrap(), b"%PDF-");
        }
    }

    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    pub(crate) async fn fetch_preview_fixture(cache: &Path) -> (UnrenderableDocument, Fetched) {
        let (base, served) = serve(vec![
            "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: 5\r\nConnection: close\r\n\r\n%PDF-",
        ])
        .await;
        let document = document(base.join("paper.pdf").unwrap(), |_| Some("session=1"));
        let fetched = finish(fetch_document(
            document.clone(),
            cache.to_owned(),
            FetchMode::Preview,
        ))
        .await
        .unwrap();
        served.await.unwrap();
        (document, fetched)
    }

    async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut head = Vec::new();
        let mut buffer = [0; 1024];
        while !head.ends_with(b"\r\n\r\n") {
            let read = stream.read(&mut buffer).await.unwrap();
            assert!(read > 0, "the client hung up mid-request");
            head.extend_from_slice(&buffer[..read]);
        }
        String::from_utf8(head).unwrap()
    }

    /// Serves `responses` in order, one per connection, and returns each
    /// request's head as it arrived.
    async fn serve(
        responses: Vec<impl AsRef<[u8]> + Send + 'static>,
    ) -> (Url, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        (
            Url::parse(&format!("http://{address}/")).unwrap(),
            serve_on(listener, responses),
        )
    }

    fn serve_on(
        listener: tokio::net::TcpListener,
        responses: Vec<impl AsRef<[u8]> + Send + 'static>,
    ) -> tokio::task::JoinHandle<Vec<String>> {
        tokio::spawn(async move {
            let mut requests = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                requests.push(read_request(&mut stream).await);
                stream.write_all(response.as_ref()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
            requests
        })
    }

    fn document(
        url: Url,
        cookie_for_url: impl Fn(&Url) -> Option<&'static str> + Send + 'static,
    ) -> UnrenderableDocument {
        let (cookies, requests) = crossbeam_channel::bounded::<CookieRequest>(1);
        tokio::task::spawn_blocking(move || {
            for request in requests {
                let _ = request
                    .reply
                    .send(cookie_for_url(&request.url).map(str::to_owned));
            }
        });
        UnrenderableDocument {
            url,
            content_type: "application/pdf".into(),
            user_agent: "TestAgent/1".into(),
            navigation: None,
            cookies: Some(cookies),
            only_pdf: false,
        }
    }

    async fn finish(stream: impl Stream<Item = FetchProgress>) -> Result<Fetched, FetchFailure> {
        use cosmic::iced::futures::StreamExt;
        let mut stream = std::pin::pin!(stream);
        while let Some(progress) = stream.next().await {
            if let FetchProgress::Finished(result) = progress {
                return result;
            }
        }
        panic!("the fetch ended without finishing");
    }

    #[tokio::test]
    async fn a_pdf_redirect_uses_the_cookies_for_each_hop() {
        let body = "%PDF-1.4\n%%EOF\n";
        let (base, served) = serve(vec![
            "HTTP/1.1 302 Found\r\nLocation: /files/paper\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"a;b.pdf\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        ])
        .await;
        let cache = tempfile::tempdir().unwrap();

        let fetched = finish(fetch_document(
            document(base.join("pdf/paper").unwrap(), |url| match url.path() {
                "/pdf/paper" => Some("page=1; session=1"),
                "/files/paper" => Some("files=1; session=1"),
                path => panic!("unexpected cookie lookup for {path}"),
            }),
            cache.path().to_owned(),
            FetchMode::Preview,
        ))
        .await
        .unwrap();

        assert_eq!(fetched.file_name(), "a;b.pdf");
        assert!(fetched.is_pdf);
        assert!(fetched.cache.is_some());
        assert!(fetched.path.starts_with(cache.path()));
        assert_private(&fetched.path, 0o600);
        assert_eq!(std::fs::read_to_string(&fetched.path).unwrap(), body);
        let requests = served.await.unwrap();
        assert_eq!(requests.len(), 2);
        for (request, cookies) in requests
            .iter()
            .zip(["page=1; session=1", "files=1; session=1"])
        {
            let request = request.to_ascii_lowercase();
            assert!(request.contains("user-agent: testagent/1"), "{request}");
            assert_eq!(
                request
                    .lines()
                    .find_map(|line| line.strip_prefix("cookie: ")),
                Some(cookies)
            );
            assert!(request.contains("accept-encoding: identity"), "{request}");
        }
    }

    #[tokio::test]
    async fn a_download_keeps_quoted_filenames_when_the_header_contains_non_ascii_bytes() {
        let cache = tempfile::tempdir().unwrap();
        let cases: &[(&[u8], &str)] = &[
            (b"attachment; note=\"caf\xe9\"; filename=\"a;b.zip\"", "a;b.zip"),
            (r#"attachment; filename="mémo;.zip""#.as_bytes(), "mémo;.zip"),
            (
                r#"attachment; filename*=UTF-8''mémo.zip; filename="a;b.zip""#.as_bytes(),
                "a;b.zip",
            ),
            (
                b"attachment; note=\"caf\xe9\"; filename=\"a;b.zip\"; filename*=UTF-8''m%C3%A9mo%3B.zip",
                "mémo;.zip",
            ),
        ];
        for &(disposition, expected) in cases {
            let mut response =
                b"HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Disposition: "
                    .to_vec();
            response.extend_from_slice(disposition);
            response.extend_from_slice(b"\r\nContent-Length: 2\r\nConnection: close\r\n\r\nPK");
            let (base, served) = serve(vec![response]).await;
            let fetched = finish(fetch_document(
                document(base.join("fallback.zip").unwrap(), |_| None),
                cache.path().to_owned(),
                FetchMode::Download,
            ))
            .await
            .unwrap();

            assert_eq!(fetched.file_name(), expected);
            served.await.unwrap();
        }
    }

    #[tokio::test]
    async fn an_agent_s_pdf_is_fetched_without_cookies_and_named_as_a_pdf() {
        let (base, served) = serve(vec![
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 9\r\nConnection: close\r\n\r\n%PDF-1.7\n",
        ])
        .await;
        let cache = tempfile::tempdir().unwrap();

        let fetched = finish(fetch_document(
            UnrenderableDocument::agent_pdf(
                base.join("get").unwrap(),
                "application/pdf".into(),
                "AgentAgent/1".into(),
            ),
            cache.path().to_owned(),
            FetchMode::Preview,
        ))
        .await
        .unwrap();

        assert!(fetched.is_pdf);
        assert_eq!(fetched.file_name(), "get.pdf");
        let request = served.await.unwrap().remove(0).to_ascii_lowercase();
        assert!(!request.contains("cookie:"), "{request}");
        assert!(request.contains("user-agent: agentagent/1"), "{request}");
    }

    #[tokio::test]
    async fn an_agent_s_pdf_that_comes_back_a_page_fails_and_keeps_nothing() {
        let page = "<html>Sign in</html>";
        let (base, served) = serve(vec![format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
            page.len()
        )])
        .await;
        let cache = tempfile::tempdir().unwrap();

        let failure = finish(fetch_document(
            UnrenderableDocument::agent_pdf(
                base.join("doc.pdf").unwrap(),
                "application/pdf".into(),
                "AgentAgent/1".into(),
            ),
            cache.path().to_owned(),
            FetchMode::Preview,
        ))
        .await
        .unwrap_err();

        assert!(
            matches!(&failure, FetchFailure::Other(message) if message.contains("instead of the PDF")),
            "{failure:?}"
        );
        assert_eq!(fs::read_dir(cache.path()).unwrap().count(), 0);
        served.await.unwrap();
    }

    #[tokio::test]
    async fn cookies_are_dropped_after_an_origin_change_even_on_return() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = url(&format!("http://{}/", listener.local_addr().unwrap()));
        let (elsewhere, elsewhere_served) = serve(vec![format!(
            "HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            base.join("archive.zip").unwrap()
        )])
        .await;
        let served = serve_on(
            listener,
            vec![
                format!(
                    "HTTP/1.1 302 Found\r\nLocation: {elsewhere}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ),
                "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: 2\r\nConnection: close\r\n\r\nPK".into(),
            ],
        );
        let cache = tempfile::tempdir().unwrap();

        let fetched = finish(fetch_document(
            document(base.join("get").unwrap(), |url| {
                assert_eq!(url.path(), "/get");
                Some("session=1")
            }),
            cache.path().to_owned(),
            FetchMode::Download,
        ))
        .await
        .unwrap();

        assert_eq!(fetched.file_name(), "archive.zip");
        assert!(!fetched.is_pdf);
        let requests = served.await.unwrap();
        assert!(requests[0].contains("cookie: session=1"));
        let elsewhere_requests = elsewhere_served.await.unwrap();
        for request in [&elsewhere_requests[0], &requests[1]] {
            assert!(
                !request.to_ascii_lowercase().contains("cookie:"),
                "{request}"
            );
        }
    }

    #[tokio::test]
    async fn a_cut_off_download_leaves_nothing_in_the_cache() {
        let (base, served) = serve(vec![
            "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: 100\r\nConnection: close\r\n\r\n%PDF-",
        ])
        .await;
        let cache = tempfile::tempdir().unwrap();
        let result = finish(fetch_document(
            document(base.join("paper.pdf").unwrap(), |_| None),
            cache.path().to_owned(),
            FetchMode::Download,
        ))
        .await;
        assert!(result.is_err(), "{result:?}");
        served.await.unwrap();
        assert_eq!(std::fs::read_dir(cache.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn cancelling_a_fetch_removes_its_private_partial_file() {
        use cosmic::iced::futures::StreamExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let page = url(&format!(
            "http://{}/paper.pdf",
            listener.local_addr().unwrap()
        ));
        let (close, closed) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(
                read_request(&mut stream)
                    .await
                    .contains("cookie: session=1")
            );
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n%PDF-")
                .await
                .unwrap();
            let _ = closed.await;
        });
        let cache = tempfile::tempdir().unwrap();
        let mut stream = Box::pin(fetch_document(
            document(page, |_| Some("session=1")),
            cache.path().to_owned(),
            FetchMode::Preview,
        ));

        assert!(matches!(
            stream.next().await,
            Some(FetchProgress::Receiving { .. })
        ));
        let directory = fs::read_dir(cache.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_private(&directory, 0o700);
        assert_private(&directory.join("paper.pdf"), 0o600);
        drop(stream);
        assert_eq!(fs::read_dir(cache.path()).unwrap().count(), 0);
        close.send(()).unwrap();
        server.await.unwrap();
    }

    fn assert_private(path: &Path, owner_mode: u32) {
        let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode & !owner_mode,
            0,
            "{} has mode {mode:o}",
            path.display()
        );
    }

    #[tokio::test]
    async fn a_preview_with_an_oversized_content_length_never_creates_a_cache_entry() {
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            MAX_DOCUMENT_BYTES + 1
        );
        let (base, served) = serve(vec![response.clone(), response]).await;
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let url = base.join("paper.pdf").unwrap();
        let result = finish(fetch_document(
            document(url.clone(), |_| None),
            cache.clone(),
            FetchMode::Preview,
        ))
        .await;

        assert_eq!(result.unwrap_err(), FetchFailure::PreviewTooLarge);
        assert!(!cache.exists());

        // An explicit download reaches the body even with the same header,
        // so the truncated response fails as a connection error.
        let download = finish(fetch_document(
            document(url, |_| None),
            cache.clone(),
            FetchMode::Download,
        ))
        .await;
        assert!(matches!(download, Err(FetchFailure::Other(_))));
        assert_eq!(std::fs::read_dir(cache).unwrap().count(), 0);

        served.await.unwrap();
    }

    #[tokio::test]
    async fn a_chunked_preview_discards_its_partial_file_at_the_limit() {
        let response = |tail: &str| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\n%PDF-\r\n{tail}0\r\n\r\n"
            )
        };
        let (base, served) = serve(vec![response("1\r\n1\r\n"), response("")]).await;
        let cache = tempfile::tempdir().unwrap();
        let url = base.join("paper.pdf").unwrap();
        let preview = || {
            fetch_with_limit(
                document(url.clone(), |_| None),
                cache.path().to_owned(),
                Some(5),
            )
        };

        assert_eq!(
            finish(preview()).await.unwrap_err(),
            FetchFailure::PreviewTooLarge
        );
        assert_eq!(std::fs::read_dir(cache.path()).unwrap().count(), 0);

        let exact = finish(preview()).await.unwrap();
        assert_eq!(std::fs::read(&exact.path).unwrap(), b"%PDF-");
        served.await.unwrap();
    }

    #[tokio::test]
    async fn a_refused_fetch_says_what_the_server_answered() {
        let (base, served) = serve(vec![
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ])
        .await;
        let cache = tempfile::tempdir().unwrap();
        let result = finish(fetch_document(
            document(base.join("missing.pdf").unwrap(), |_| None),
            cache.path().to_owned(),
            FetchMode::Download,
        ))
        .await;
        assert_eq!(
            result.unwrap_err(),
            "The server answered 404 Not Found.".into()
        );
        let requests = served.await.unwrap();
        assert!(!requests[0].to_ascii_lowercase().contains("cookie:"));
    }

    #[test]
    fn pruning_removes_only_old_fetches() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("recent")).unwrap();
        prune(root.path(), SystemTime::now() + CACHE_LIFETIME / 2);
        assert!(root.path().join("recent").exists());
        prune(root.path(), SystemTime::now() + CACHE_LIFETIME * 2);
        assert!(!root.path().join("recent").exists());
    }

    #[test]
    fn pruning_passes_by_a_fetch_still_in_use() {
        let root = tempfile::tempdir().unwrap();
        let lease = CacheDirectory::create(root.path()).unwrap();
        let open = lease.tempdir.path().to_owned();
        fs::write(open.join("paper.pdf"), b"%PDF-").unwrap();
        let later = SystemTime::now() + CACHE_LIFETIME * 2;
        prune(root.path(), later);
        assert!(
            open.join("paper.pdf").exists(),
            "an open document keeps its file"
        );
        drop(lease);
        assert!(!open.exists());
    }
}
