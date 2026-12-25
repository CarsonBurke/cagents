//! Reuses a parsed PDF while the scrolling viewer is open.

use std::{fs::Metadata, future::Future, io, os::unix::fs::MetadataExt, sync::Arc, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, ChildStdout},
    sync::Mutex,
    task::JoinHandle,
    time::{Instant, sleep_until, timeout},
};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{
    DocumentPage, FRAME_HEADER_BYTES, MAX_HELPER_CPU_SECONDS, MAX_PDF_PAGES, MAX_STDERR_BYTES,
    MAX_ZOOM_FACTOR, MIN_ZOOM_FACTOR, PAGE_SIZE_BYTES, PDF_PAGE_SCALE, PageHeader, PageSize,
    ParsedDocument, Path, PdfTone, REAP_GRACE, RENDER_TIMEOUT, Read, Stdio, Write, decode_sizes,
    helper_command, helper_failure, read_document, restrict_helper_resources, u64_at, write_frame,
};

pub(super) const SESSION_ARG: &str = "--session";

const REQUEST_BYTES: usize = 16;
// Hidden panes can retain their viewer state, including its page cache.
const HELPER_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
// Leave room for decoding the next page and for its raster under the helper's
// address-space limit. A single unusually large page may use more during render.
const RETAINED_PAGE_STREAM_BYTES: usize = 32 * 1024 * 1024;
const TIMED_OUT: &str = "This document could not be rendered in time.";

#[derive(Debug, PartialEq)]
struct PageRequest {
    index: usize,
    tone: PdfTone,
    zoom: f32,
}

impl PageRequest {
    fn at(index: usize, tone: PdfTone, pixels_per_point: f32) -> Self {
        let zoom = if pixels_per_point.is_finite() {
            (pixels_per_point / PDF_PAGE_SCALE).clamp(MIN_ZOOM_FACTOR, MAX_ZOOM_FACTOR)
        } else {
            1.0
        };
        // Match the previous page helper's four-decimal scale.
        let zoom = (zoom * 10_000.0).round() / 10_000.0;
        Self { index, tone, zoom }
    }

    fn encode(&self) -> [u8; REQUEST_BYTES] {
        let mut bytes = [0; REQUEST_BYTES];
        bytes[..8].copy_from_slice(&(self.index as u64).to_le_bytes());
        bytes[8..12].copy_from_slice(&self.zoom.to_le_bytes());
        if let PdfTone::Inverted { paper } = self.tone {
            bytes[12] = 1;
            bytes[13..].copy_from_slice(&paper);
        }
        bytes
    }

    fn decode(bytes: [u8; REQUEST_BYTES]) -> Option<Self> {
        let index = usize::try_from(u64_at(&bytes, 0)).ok()?;
        let zoom = f32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        if index >= MAX_PDF_PAGES || !(MIN_ZOOM_FACTOR..=MAX_ZOOM_FACTOR).contains(&zoom) {
            return None;
        }
        let tone = match bytes[12] {
            0 => PdfTone::Original,
            1 => PdfTone::Inverted {
                paper: [bytes[13], bytes[14], bytes[15]],
            },
            _ => return None,
        };
        Some(Self { index, tone, zoom })
    }
}

pub(super) fn serve(path: &Path) -> Result<(), String> {
    restrict_helper_resources().map_err(safety_error)?;
    enable_cpu_signal().map_err(safety_error)?;
    serve_pages(
        path,
        &mut io::stdin().lock(),
        &mut io::stdout().lock(),
        arm_cpu_limit,
        RETAINED_PAGE_STREAM_BYTES,
    )
}

fn serve_pages(
    path: &Path,
    input: &mut impl Read,
    output: &mut impl Write,
    reset_cpu_budget: impl Fn() -> io::Result<()>,
    stream_budget: usize,
) -> Result<(), String> {
    let mut session = None;
    let mut bytes = [0; REQUEST_BYTES];
    loop {
        // EOF before a request means the reader has closed its document.
        let first = input.read(&mut bytes[..1]).map_err(request_error)?;
        if first == 0 {
            return Ok(());
        }
        input.read_exact(&mut bytes[1..]).map_err(request_error)?;
        let request = PageRequest::decode(bytes)
            .ok_or_else(|| "The document render request was not understood.".to_owned())?;
        reset_cpu_budget().map_err(safety_error)?;
        let include_sizes = session.is_none();
        let session = match &mut session {
            Some(session) => session,
            slot => slot.insert(PageSession {
                bytes: Arc::new(read_document(path)?),
                parsed: None,
            }),
        };
        let page = session.render(&request, stream_budget)?;
        write_frame(output, &page, include_sizes)?;
    }
}

struct PageSession {
    bytes: Arc<Vec<u8>>,
    parsed: Option<ParsedPages>,
}

struct ParsedPages {
    document: ParsedDocument,
    rendered: Vec<bool>,
    stream_bytes: usize,
}

impl PageSession {
    fn render(
        &mut self,
        request: &PageRequest,
        stream_budget: usize,
    ) -> Result<DocumentPage, String> {
        let parsed = match &mut self.parsed {
            Some(parsed) => parsed,
            slot => {
                let document = ParsedDocument::parse(Arc::clone(&self.bytes))?;
                let rendered = vec![false; document.sizes.len()];
                slot.insert(ParsedPages {
                    document,
                    rendered,
                    stream_bytes: 0,
                })
            }
        };
        let page = parsed
            .document
            .render(request.index, request.tone, request.zoom)?;
        if !std::mem::replace(&mut parsed.rendered[page.page.index], true) {
            // Hayro keeps the decoded stream with the page. Once rendering
            // has used it, reading its length needs no additional decoding.
            let bytes = parsed.document.pdf.pages()[page.page.index]
                .page_stream()
                .map_or(0, <[u8]>::len);
            parsed.stream_bytes = parsed.stream_bytes.saturating_add(bytes);
            if parsed.stream_bytes >= stream_budget {
                // Keep the original file bytes for the next parse. The frame
                // already owns its raster and the parent has the geometry.
                self.parsed = None;
            }
        }
        Ok(page)
    }
}

fn request_error(error: io::Error) -> String {
    format!("The document render request could not be read: {error}.")
}

fn safety_error(error: impl std::fmt::Display) -> String {
    format!("This document could not be rendered safely: {error}.")
}

// exec preserves the signal mask and ignored dispositions from the parent.
fn enable_cpu_signal() -> io::Result<()> {
    // SAFETY: the helper runs this before opening the PDF or starting work.
    // sigemptyset initializes the mask before any call reads it.
    unsafe {
        let mut mask = std::mem::MaybeUninit::uninit();
        if libc::signal(libc::SIGPROF, libc::SIG_DFL) == libc::SIG_ERR
            || libc::sigemptyset(mask.as_mut_ptr()) != 0
            || libc::sigaddset(mask.as_mut_ptr(), libc::SIGPROF) != 0
            || libc::sigprocmask(libc::SIG_UNBLOCK, mask.as_ptr(), std::ptr::null_mut()) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Give each request its own CPU allowance, including the parse on the first.
/// ITIMER_PROF counts user and system CPU and terminates the helper with
/// SIGPROF if it spins, even if the parent's wall-clock timer cannot run.
fn arm_cpu_limit() -> io::Result<()> {
    let limit = libc::itimerval {
        it_interval: libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
        it_value: libc::timeval {
            tv_sec: MAX_HELPER_CPU_SECONDS as _,
            tv_usec: 0,
        },
    };
    // SAFETY: the timer is initialized and setitimer need not return the previous value.
    if unsafe { libc::setitimer(libc::ITIMER_PROF, &limit, std::ptr::null_mut()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The viewer owns the helper. Its outstanding task can finish on a runtime
/// thread without keeping the helper alive after the viewer has been dropped.
#[derive(Debug)]
pub(crate) struct DocumentRenderer {
    path: Arc<Path>,
    cancellation: DropGuard,
    session: Arc<Mutex<Option<Session>>>,
}

impl DocumentRenderer {
    pub(crate) fn new(path: &Path) -> Self {
        Self {
            path: Arc::from(path),
            cancellation: CancellationToken::new().drop_guard(),
            session: Arc::default(),
        }
    }

    pub(crate) fn render(
        &self,
        index: usize,
        tone: PdfTone,
        pixels_per_point: f32,
    ) -> impl Future<Output = Result<DocumentPage, String>> + use<> {
        self.render_with(
            PageRequest::at(index, tone, pixels_per_point),
            |path, version| {
                // The installed file may since have been replaced by an update.
                let image = crate::process::own_image()?;
                Session::spawn(image.path(), path, version)
            },
            RENDER_TIMEOUT,
        )
    }

    fn render_with<F>(
        &self,
        request: PageRequest,
        start: F,
        deadline: Duration,
    ) -> impl Future<Output = Result<DocumentPage, String>> + use<F>
    where
        F: FnOnce(&Path, Option<FileVersion>) -> io::Result<Session> + Send + 'static,
    {
        let cancellation = self.cancellation.token().clone();
        let session = Arc::clone(&self.session);
        let path = Arc::clone(&self.path);
        async move {
            tokio::select! {
                biased;
                () = cancellation.cancelled() => Err("The document was closed.".to_owned()),
                result = timeout(deadline, async {
                    let mut slot = session.lock().await;
                    // A local PDF can be atomically replaced or edited in place.
                    // If its version changed, the next raster uses the new file.
                    let version = tokio::fs::metadata(&path).await.ok().map(FileVersion::from);
                    let mut helper = if let Some(mut helper) = slot.take()
                        && version.is_some()
                        && helper.version == version
                        && helper.is_running()
                    {
                        helper
                    } else {
                        start(&path, version).map_err(start_error)?
                    };
                    // A cancelled or failed exchange drops the helper. The next
                    // page starts with a fresh stream and a clean frame boundary.
                    helper.cancel_idle_timeout();
                    let page = helper.render(&request).await?;
                    let parked = Arc::downgrade(&session);
                    let expires = Instant::now() + HELPER_IDLE_TIMEOUT;
                    helper.idle = Some(tokio::spawn(async move {
                        sleep_until(expires).await;
                        if let Some(parked) = parked.upgrade() {
                            let id = tokio::task::id();
                            parked.lock().await.take_if(|helper| {
                                helper.idle.as_ref().is_some_and(|idle| idle.id() == id)
                            });
                        }
                    }));
                    *slot = Some(helper);
                    Ok(page)
                }) => result.map_err(|_| TIMED_OUT.to_owned())?,
            }
        }
    }
}

fn start_error(error: io::Error) -> String {
    format!("This document could not be rendered: {error}.")
}

#[derive(Debug, PartialEq, Eq)]
struct FileVersion {
    identity: (u64, u64),
    len: u64,
    changed: (i64, i64),
}

impl From<Metadata> for FileVersion {
    fn from(metadata: Metadata) -> Self {
        Self {
            identity: (metadata.dev(), metadata.ino()),
            len: metadata.len(),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

#[derive(Debug)]
struct Session {
    version: Option<FileVersion>,
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    stderr: JoinHandle<Vec<u8>>,
    sizes: Option<Arc<[PageSize]>>,
    idle: Option<JoinHandle<()>>,
}

impl Session {
    fn spawn(executable: &Path, path: &Path, version: Option<FileVersion>) -> io::Result<Self> {
        let mut child = tokio::process::Command::from(helper_command(executable, path))
            .arg(SESSION_ARG)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut stderr = child.stderr.take().unwrap().take(MAX_STDERR_BYTES);
        Ok(Self {
            version,
            input: child.stdin.take().unwrap(),
            output: child.stdout.take().unwrap(),
            child,
            stderr: tokio::spawn(async move {
                let mut text = Vec::new();
                let _ = stderr.read_to_end(&mut text).await;
                text
            }),
            sizes: None,
            idle: None,
        })
    }

    fn cancel_idle_timeout(&mut self) {
        if let Some(idle) = self.idle.take() {
            idle.abort();
        }
    }

    fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn render(&mut self, request: &PageRequest) -> Result<DocumentPage, String> {
        match self.exchange(request).await {
            Ok(page) => Ok(page),
            Err(problem) => {
                // The helper can report a refusal or crash on stderr. Bound the
                // wait even when it sent a malformed reply and kept running.
                let (status, stderr) = timeout(REAP_GRACE, async {
                    let status = self.child.wait().await.ok();
                    (status, (&mut self.stderr).await.unwrap_or_default())
                })
                .await
                .unwrap_or_default();
                Err(helper_failure(status, &stderr, Some(problem)))
            }
        }
    }

    async fn exchange(&mut self, request: &PageRequest) -> Result<DocumentPage, String> {
        self.input
            .write_all(&request.encode())
            .await
            .map_err(|error| error.to_string())?;
        let mut header = [0; FRAME_HEADER_BYTES];
        self.output
            .read_exact(&mut header)
            .await
            .map_err(|error| format!("the page header was incomplete: {error}"))?;
        let header = PageHeader::decode(&header, request.index)?;
        let sizes = match &mut self.sizes {
            Some(sizes) if sizes.len() == header.pages => sizes,
            Some(_) => return Err("the document changed its page count".to_owned()),
            slot => {
                let mut sizes = vec![0; header.pages * PAGE_SIZE_BYTES];
                self.output
                    .read_exact(&mut sizes)
                    .await
                    .map_err(|error| format!("the page sizes were incomplete: {error}"))?;
                slot.insert(decode_sizes(&sizes)?)
            }
        };
        let mut rgba = vec![0; header.rgba_len];
        self.output
            .read_exact(&mut rgba)
            .await
            .map_err(|error| format!("the page pixels were incomplete: {error}"))?;
        Ok(header.page(Arc::clone(sizes), rgba.into()))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.cancel_idle_timeout();
        // Tokio owns reaping the child when its kill-on-drop handle goes away.
        self.stderr.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use tempfile::tempdir;

    use super::*;
    use crate::{
        document_render::{
            frame_header, frame_sizes,
            tests::{helper, one_page_pdf, pdf_from_objects},
        },
        editor::PdfPage,
    };

    #[test]
    fn the_helper_serves_multiple_renders_from_one_parse() {
        struct RemoveOnFirstFlush {
            path: Option<PathBuf>,
            frames: Vec<u8>,
        }

        impl Write for RemoveOnFirstFlush {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.frames.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                if let Some(path) = self.path.take() {
                    fs::remove_file(path)?;
                }
                Ok(())
            }
        }

        let directory = tempdir().unwrap();
        let path = directory.path().join("report.pdf");
        fs::write(&path, one_page_pdf()).unwrap();
        let original = PageRequest::at(0, PdfTone::Original, PDF_PAGE_SCALE);
        let inverted = PageRequest::at(0, PdfTone::Inverted { paper: [0; 3] }, PDF_PAGE_SCALE);
        let requests = [original.encode(), inverted.encode()].concat();
        let mut output = RemoveOnFirstFlush {
            path: Some(path.clone()),
            frames: Vec::new(),
        };
        let budgets = std::cell::Cell::new(0);
        serve_pages(
            &path,
            &mut requests.as_slice(),
            &mut output,
            || {
                budgets.set(budgets.get() + 1);
                Ok(())
            },
            RETAINED_PAGE_STREAM_BYTES,
        )
        .unwrap();
        assert_eq!(budgets.get(), 2);

        let (first, rest) = output
            .frames
            .split_first_chunk::<FRAME_HEADER_BYTES>()
            .unwrap();
        let first = PageHeader::decode(first, 0).unwrap();
        assert_eq!(first.pages, 1);
        assert_eq!(&rest[PAGE_SIZE_BYTES..][..4], &[0, 0, 0, 255]);

        let (second, pixels) = rest[PAGE_SIZE_BYTES + first.rgba_len..]
            .split_first_chunk::<FRAME_HEADER_BYTES>()
            .unwrap();
        let second = PageHeader::decode(second, 0).unwrap();
        assert_eq!(
            pixels.len(),
            second.rgba_len,
            "the page sizes travel only once"
        );
        assert_eq!(&pixels[..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn the_helper_releases_decoded_streams_at_the_budget_without_changing_frames() {
        use std::cell::Cell;

        let black = "0 0 0 rg 0 0 10 11 re f\n";
        let red = "1 0 0 rg 0 0 10 11 re f\n";
        let stream = |text: &str| format!("<< /Length {} >>\nstream\n{text}endstream", text.len());
        let bytes = pdf_from_objects(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 21 11] /Contents 5 0 R >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 11 21] /Contents 6 0 R >>",
            &stream(black),
            &stream(red),
        ]);
        let budget = black.len() + red.len();
        let mut session = PageSession {
            bytes: Arc::new(bytes),
            parsed: None,
        };
        let first = PageRequest::at(0, PdfTone::Original, PDF_PAGE_SCALE);
        let second = PageRequest::at(1, PdfTone::Original, PDF_PAGE_SCALE);
        let original = session.render(&first, budget).unwrap();
        let repeat = session.render(&first, budget).unwrap();
        let parsed = session.parsed.as_ref().unwrap();
        assert_eq!(parsed.stream_bytes, black.len());
        assert!(Arc::ptr_eq(&original.sizes, &repeat.sizes));
        session.render(&second, budget).unwrap();
        assert!(session.parsed.is_none());
        assert_eq!(session.render(&first, budget).unwrap(), original);

        let directory = tempdir().unwrap();
        let path = directory.path().join("report.pdf");
        let requests = [
            first.encode(),
            first.encode(),
            second.encode(),
            first.encode(),
        ]
        .concat();
        let render = |stream_budget| {
            fs::write(&path, session.bytes.as_slice()).unwrap();
            let mut frames = Vec::new();
            let requests_seen = Cell::new(0);
            serve_pages(
                &path,
                &mut requests.as_slice(),
                &mut frames,
                || {
                    // Reopening a changed pathname after rotation would fail.
                    if requests_seen.replace(requests_seen.get() + 1) == 1 {
                        fs::remove_file(&path)?;
                    }
                    Ok(())
                },
                stream_budget,
            )
            .unwrap();
            frames
        };
        assert_eq!(render(budget), render(usize::MAX));
    }

    #[tokio::test]
    async fn the_parent_reuses_geometry_and_recovers_after_a_helper_failure() {
        let directory = tempdir().unwrap();
        let path = directory.path();
        let sizes: Arc<_> = vec![
            PageSize {
                width: 21.0,
                height: 11.0
            };
            2
        ]
        .into();
        for index in 0..2 {
            let page = DocumentPage {
                pages: 2,
                sizes: Arc::clone(&sizes),
                page: PdfPage {
                    index,
                    width: 1,
                    height: 1,
                    points_wide: 21.0,
                    rgba: vec![index as u8, 0, 0, 255].into(),
                },
            };
            let mut frame = frame_header(&page);
            if index == 0 {
                frame.extend(frame_sizes(&page));
            }
            frame.extend_from_slice(&page.page.rgba);
            fs::write(path.join(format!("page{index}")), frame).unwrap();
        }
        let executable = helper(
            path,
            "session",
            &format!(
                r#"head -c {REQUEST_BYTES} >/dev/null
fixture=${{2%/*}}
cat "$fixture/page0"
head -c {REQUEST_BYTES} >/dev/null
cat "$fixture/page1"
head -c {REQUEST_BYTES} >/dev/null
echo 'The next page could not be drawn.' >&2
exit {}"#,
                super::super::EXIT_DOCUMENT_REFUSED,
            ),
        );
        let document = path.join("report.pdf");
        fs::write(&document, b"version one").unwrap();
        let renderer = DocumentRenderer::new(&document);
        let render = |index| {
            let executable = executable.clone();
            renderer.render_with(
                PageRequest::at(index, PdfTone::Original, PDF_PAGE_SCALE),
                move |path, version| Session::spawn(&executable, path, version),
                Duration::from_secs(5),
            )
        };

        let first = render(0).await.unwrap();
        let second = render(1).await.unwrap();
        assert!(Arc::ptr_eq(&first.sizes, &second.sizes));
        assert_eq!(second.page.rgba[0], 1);
        assert_eq!(
            render(0).await.unwrap_err(),
            "The next page could not be drawn."
        );
        assert!(renderer.session.lock().await.is_none());

        let restarted = render(0).await.unwrap();
        assert_eq!(restarted, first);
        assert!(!Arc::ptr_eq(&first.sizes, &restarted.sizes));

        let replacement = path.join("replacement.pdf");
        fs::write(&replacement, b"version two").unwrap();
        fs::rename(replacement, document).unwrap();
        // A still-running helper is tied to the prior file's identity.
        let refreshed = render(0).await.unwrap();
        assert_eq!(refreshed, first);
        assert!(!Arc::ptr_eq(&refreshed.sizes, &restarted.sizes));

        tokio::time::pause();
        tokio::time::sleep(HELPER_IDLE_TIMEOUT + Duration::from_millis(10)).await;
        assert!(renderer.session.lock().await.is_none());
    }

    #[tokio::test]
    async fn a_stalled_exchange_is_discarded_and_a_closed_viewer_cancels_its_task() {
        let directory = tempdir().unwrap();
        let executable = helper(directory.path(), "silent", "exec sleep 120");
        let renderer = DocumentRenderer::new(directory.path());
        let render = |deadline| {
            let executable = executable.clone();
            renderer.render_with(
                PageRequest::at(0, PdfTone::Original, PDF_PAGE_SCALE),
                move |path, version| Session::spawn(&executable, path, version),
                deadline,
            )
        };
        assert_eq!(
            render(Duration::from_millis(100)).await.unwrap_err(),
            TIMED_OUT
        );
        assert!(renderer.session.lock().await.is_none());

        let outstanding = render(Duration::from_secs(5));
        let mut outstanding = std::pin::pin!(outstanding);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                outstanding.as_mut().poll(cx).is_pending()
            ))
            .await
        );
        drop(renderer);
        assert_eq!(outstanding.await.unwrap_err(), "The document was closed.");
    }
}
