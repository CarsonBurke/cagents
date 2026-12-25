//! Host-side fetches of PDFs opened in an agent's CEF pane.
//!
//! An agent's pane refuses Chromium's built-in PDF viewer (an extension page)
//! and shows the PDF in the app's own viewer instead. Fetching the PDF here
//! through [`cef::urlrequest_create`] with the pane's own [`RequestContext`]
//! carries the agent profile's cookies, redirects and user agent, while
//! keeping every byte out of the UI process until it is written to the
//! private cache path the UI reserved.
//!
//! CEF runs these callbacks, and the host handles the UI's requests, on the
//! browser process's UI thread. No call into CEF is made while either
//! [`FETCHES`] or a fetch's own state is borrowed.

use std::{
    cell::RefCell,
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{BufWriter, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

use cagents_browser::{
    agent,
    panes::{Event, PaneId},
    protocol::PdfFetchState,
};
use cef::*;

use crate::host;

/// How often an active fetch reports progress to the UI.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

/// How far into a file a PDF's `%PDF-` signature may start.
const PDF_SIGNATURE_WINDOW: usize = 1024;

struct Active {
    job: u64,
    request: Urlrequest,
    state: Rc<RefCell<FetchState>>,
}

struct FetchState {
    pane: PaneId,
    job: u64,
    path: PathBuf,
    max_bytes: Option<u64>,
    file: Option<BufWriter<File>>,
    created: bool,
    head: Vec<u8>,
    received: u64,
    total: Option<u64>,
    reported: Option<Instant>,
    response_checked: bool,
    finished: bool,
    cancelled: bool,
}

impl FetchState {
    fn cleanup_file(&mut self) {
        self.file = None;
        if self.created {
            self.created = false;
            let _ = fs::remove_file(&self.path);
        }
    }

    fn ensure_file(&mut self) -> Result<&mut BufWriter<File>, &'static str> {
        if self.file.is_none() {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(0o600)
                .open(&self.path)
                .map_err(|_| "The file couldn't be written.")?;
            self.created = true;
            self.file = Some(BufWriter::new(file));
        }
        Ok(self.file.as_mut().expect("opened above"))
    }
}

thread_local! {
    /// At most one active PDF fetch per agent pane.
    static FETCHES: RefCell<HashMap<PaneId, Active>> = RefCell::new(HashMap::new());
}

fn with_fetches<R>(f: impl FnOnce(&mut HashMap<PaneId, Active>) -> R) -> R {
    FETCHES.with(|fetches| f(&mut fetches.borrow_mut()))
}

fn report(pane: PaneId, job: u64, state: PdfFetchState) {
    host::send(Event::PdfFetch { pane, job, state }, Vec::new());
}

fn is_pdf(head: &[u8]) -> bool {
    head.windows(5).any(|window| window == b"%PDF-")
}

fn http_error(status: i32) -> String {
    match status {
        401 => "The site asks you to sign in first.".to_owned(),
        403 => "The site refused the file.".to_owned(),
        404 => "The site doesn't have this file.".to_owned(),
        code if code >= 500 => format!("The site returned an error ({code})."),
        code => format!("The site answered with HTTP {code}."),
    }
}

fn network_error(code: Errorcode) -> &'static str {
    match code {
        Errorcode::TIMED_OUT | Errorcode::CONNECTION_TIMED_OUT => "The server stopped answering.",
        Errorcode::INTERNET_DISCONNECTED | Errorcode::ADDRESS_UNREACHABLE => {
            "The computer went offline."
        }
        Errorcode::CERT_COMMON_NAME_INVALID
        | Errorcode::CERT_DATE_INVALID
        | Errorcode::CERT_AUTHORITY_INVALID
        | Errorcode::CERT_REVOKED
        | Errorcode::CERT_INVALID
        | Errorcode::CERT_WEAK_SIGNATURE_ALGORITHM
        | Errorcode::CERT_NON_UNIQUE_NAME
        | Errorcode::CERT_WEAK_KEY
        | Errorcode::CERT_NAME_CONSTRAINT_VIOLATION
        | Errorcode::CERT_VALIDITY_TOO_LONG => "The site's certificate isn't valid.",
        Errorcode::TOO_MANY_REDIRECTS => "The site redirected too many times.",
        Errorcode::NAME_NOT_RESOLVED => "The site's address couldn't be found.",
        Errorcode::CONNECTION_REFUSED
        | Errorcode::CONNECTION_RESET
        | Errorcode::CONNECTION_CLOSED => "The connection failed.",
        _ => "The site failed to send the file.",
    }
}

fn check_response(response: Option<Response>) -> Result<(), String> {
    let Some(response) = response else {
        return Ok(());
    };
    let status = response.status();
    if status != 0 && !(200..=299).contains(&status) {
        return Err(http_error(status));
    }
    let final_url = CefString::from(&response.url()).to_string();
    if !final_url.is_empty() && agent::web_origin(&final_url).is_none() {
        return Err("The site redirected the file somewhere this browser won't load.".to_owned());
    }
    Ok(())
}

fn cancel_active(active: Active) {
    {
        let mut state = active.state.borrow_mut();
        state.cancelled = true;
        state.finished = true;
        state.cleanup_file();
    }
    active.request.cancel();
}

fn finish_with(pane: PaneId, job: u64, request: Option<&mut Urlrequest>, outcome: PdfFetchState) {
    let removed = with_fetches(|fetches| {
        if fetches.get(&pane).is_some_and(|active| active.job == job) {
            fetches.remove(&pane)
        } else {
            None
        }
    });
    if let Some(request) = request {
        request.cancel();
    }
    drop(removed);
    report(pane, job, outcome);
}

wrap_urlrequest_client! {
    struct FetchClient {
        state: Rc<RefCell<FetchState>>,
    }

    impl UrlrequestClient {
        fn on_download_progress(&self, request: Option<&mut Urlrequest>, current: i64, total: i64) {
            let response = request.as_ref().and_then(|req| req.response());
            let response_err = check_response(response).err();
            enum Next {
                Nothing,
                Progress(PaneId, u64, u64, Option<u64>),
                TooLarge(PaneId, u64),
                Fail(PaneId, u64, String),
            }
            let next = {
                let mut state = self.state.borrow_mut();
                if state.finished {
                    Next::Nothing
                } else if let Some(reason) = response_err {
                    state.finished = true;
                    state.cleanup_file();
                    Next::Fail(state.pane, state.job, reason)
                } else {
                    let total = u64::try_from(total).ok().filter(|value| *value > 0);
                    state.total = total.or(state.total);
                    if let (Some(limit), Some(expected)) = (state.max_bytes, state.total)
                        && expected > limit
                    {
                        state.finished = true;
                        state.cleanup_file();
                        Next::TooLarge(state.pane, state.job)
                    } else if state
                        .reported
                        .is_some_and(|at| at.elapsed() < PROGRESS_INTERVAL)
                    {
                        Next::Nothing
                    } else {
                        state.reported = Some(Instant::now());
                        let received = u64::try_from(current).unwrap_or(0).max(state.received);
                        Next::Progress(state.pane, state.job, received, state.total)
                    }
                }
            };
            match next {
                Next::Nothing => {}
                Next::Progress(pane, job, received, total) => {
                    report(pane, job, PdfFetchState::Progress { received, total });
                }
                Next::TooLarge(pane, job) => {
                    finish_with(pane, job, request, PdfFetchState::TooLarge);
                }
                Next::Fail(pane, job, reason) => {
                    finish_with(pane, job, request, PdfFetchState::Failed { reason });
                }
            }
        }

        fn on_download_data(
            &self,
            request: Option<&mut Urlrequest>,
            data: *const u8,
            data_length: usize,
        ) {
            if data.is_null() || data_length == 0 {
                return;
            }
            // SAFETY: CEF passes a valid buffer of `data_length` bytes for the
            // duration of `on_download_data`.
            let chunk = unsafe { std::slice::from_raw_parts(data, data_length) };
            let response_check = if self.state.borrow().response_checked {
                Ok(())
            } else {
                check_response(request.as_ref().and_then(|req| req.response()))
            };
            enum Next {
                Nothing,
                Progress(PaneId, u64, u64, Option<u64>),
                TooLarge(PaneId, u64),
                Fail(PaneId, u64, String),
            }
            let next = {
                let mut state = self.state.borrow_mut();
                if state.finished {
                    Next::Nothing
                } else {
                    let mut outcome = None;
                    if !state.response_checked {
                        state.response_checked = true;
                        if let Err(reason) = response_check {
                            outcome = Some(Next::Fail(state.pane, state.job, reason));
                        }
                    }
                    if outcome.is_none()
                        && let Some(limit) = state.max_bytes
                        && state.received.saturating_add(chunk.len() as u64) > limit
                    {
                        outcome = Some(Next::TooLarge(state.pane, state.job));
                    }
                    if outcome.is_none() && state.head.len() < PDF_SIGNATURE_WINDOW {
                        let take = (PDF_SIGNATURE_WINDOW - state.head.len()).min(chunk.len());
                        state.head.extend_from_slice(&chunk[..take]);
                        if state.head.len() >= PDF_SIGNATURE_WINDOW && !is_pdf(&state.head) {
                            outcome = Some(Next::Fail(
                                state.pane,
                                state.job,
                                "The site didn't send a PDF.".to_owned(),
                            ));
                        }
                    }
                    if outcome.is_none() {
                        match state.ensure_file().and_then(|file| {
                            file.write_all(chunk)
                                .map_err(|_| "The file couldn't be written.")
                        }) {
                            Ok(()) => {
                                state.received = state.received.saturating_add(chunk.len() as u64);
                            }
                            Err(reason) => {
                                outcome = Some(Next::Fail(state.pane, state.job, reason.to_owned()));
                            }
                        }
                    }
                    match outcome {
                        Some(failure) => {
                            state.finished = true;
                            state.cleanup_file();
                            failure
                        }
                        None if state
                            .reported
                            .is_none_or(|at| at.elapsed() >= PROGRESS_INTERVAL) =>
                        {
                            state.reported = Some(Instant::now());
                            Next::Progress(state.pane, state.job, state.received, state.total)
                        }
                        None => Next::Nothing,
                    }
                }
            };
            match next {
                Next::Nothing => {}
                Next::Progress(pane, job, received, total) => {
                    report(pane, job, PdfFetchState::Progress { received, total });
                }
                Next::TooLarge(pane, job) => {
                    finish_with(pane, job, request, PdfFetchState::TooLarge);
                }
                Next::Fail(pane, job, reason) => {
                    finish_with(pane, job, request, PdfFetchState::Failed { reason });
                }
            }
        }

        fn on_request_complete(&self, request: Option<&mut Urlrequest>) {
            let (pane, job) = {
                let state = self.state.borrow();
                (state.pane, state.job)
            };
            let removed = with_fetches(|fetches| {
                if fetches.get(&pane).is_some_and(|active| active.job == job) {
                    fetches.remove(&pane)
                } else {
                    None
                }
            });
            drop(removed);

            let status = request.as_ref().map(|req| req.request_status());
            let error = request
                .as_ref()
                .map(|req| req.request_error())
                .unwrap_or(Errorcode::FAILED);
            let response_ok = match request.as_ref().and_then(|req| req.response()) {
                None => Err("The site failed to send the file.".to_owned()),
                Some(resp) if resp.status() == 0 => {
                    Err("The site failed to send the file.".to_owned())
                }
                response => check_response(response),
            };

            let outcome = {
                let mut state = self.state.borrow_mut();
                if state.finished {
                    state.cleanup_file();
                    None
                } else {
                    state.finished = true;
                    if status == Some(UrlrequestStatus::SUCCESS) {
                        let flushed = state
                            .file
                            .take()
                            .map_or(Ok(()), |mut file| file.flush())
                            .map_err(|_| "The file couldn't be written.".to_owned());
                        match response_ok.and(flushed) {
                            Err(reason) => {
                                state.cleanup_file();
                                Some(PdfFetchState::Failed { reason })
                            }
                            Ok(()) if state.received == 0 || !is_pdf(&state.head) => {
                                state.cleanup_file();
                                Some(PdfFetchState::Failed {
                                    reason: "The site didn't send a PDF.".to_owned(),
                                })
                            }
                            Ok(()) => {
                                state.created = false;
                                Some(PdfFetchState::Done {
                                    path: state.path.to_string_lossy().into_owned(),
                                    bytes: state.received,
                                })
                            }
                        }
                    } else if state.cancelled {
                        state.cleanup_file();
                        None
                    } else {
                        state.cleanup_file();
                        Some(PdfFetchState::Failed {
                            reason: network_error(error).to_owned(),
                        })
                    }
                }
            };
            if let Some(outcome) = outcome {
                report(pane, job, outcome);
            }
        }
    }
}

/// Starts fetching `url` inside `pane`'s agent request context, writing the
/// PDF to `path` (a file inside the private cache directory the UI reserved).
pub fn start(
    pane: PaneId,
    job: u64,
    url: String,
    user_agent: String,
    path: String,
    max_bytes: Option<u64>,
) {
    if let Some(previous) = with_fetches(|fetches| fetches.remove(&pane)) {
        cancel_active(previous);
    }
    if agent::web_origin(&url).is_none() {
        report(
            pane,
            job,
            PdfFetchState::Failed {
                reason: "Only web PDFs can be fetched here.".to_owned(),
            },
        );
        return;
    }
    let target = Path::new(&path);
    if !target.is_absolute() || target.file_name().is_none() {
        report(
            pane,
            job,
            PdfFetchState::Failed {
                reason: "The file couldn't be written.".to_owned(),
            },
        );
        return;
    }
    let Some(mut context) = host::agent_request_context(pane) else {
        report(
            pane,
            job,
            PdfFetchState::Failed {
                reason: "The agent's browser context is gone.".to_owned(),
            },
        );
        return;
    };
    let Some(mut cef_request) = request_create() else {
        report(
            pane,
            job,
            PdfFetchState::Failed {
                reason: "The browser couldn't start the request.".to_owned(),
            },
        );
        return;
    };
    cef_request.set_url(Some(&CefString::from(url.as_str())));
    cef_request.set_method(Some(&CefString::from("GET")));
    cef_request.set_first_party_for_cookies(Some(&CefString::from(url.as_str())));
    cef_request
        .set_flags(cef::sys::cef_urlrequest_flags_t::UR_FLAG_ALLOW_STORED_CREDENTIALS.0 as i32);
    if !user_agent.trim().is_empty() && !user_agent.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
    {
        cef_request.set_header_by_name(
            Some(&CefString::from("User-Agent")),
            Some(&CefString::from(user_agent.as_str())),
            1,
        );
    }
    let state = Rc::new(RefCell::new(FetchState {
        pane,
        job,
        path: PathBuf::from(path),
        max_bytes,
        file: None,
        created: false,
        head: Vec::with_capacity(PDF_SIGNATURE_WINDOW),
        received: 0,
        total: None,
        reported: None,
        response_checked: false,
        finished: false,
        cancelled: false,
    }));
    let mut client = FetchClient::new(Rc::clone(&state));
    let Some(url_request) = urlrequest_create(
        Some(&mut cef_request),
        Some(&mut client),
        Some(&mut context),
    ) else {
        report(
            pane,
            job,
            PdfFetchState::Failed {
                reason: "The browser couldn't fetch the PDF.".to_owned(),
            },
        );
        return;
    };
    let already_finished = state.borrow().finished;
    if !already_finished {
        with_fetches(|fetches| {
            fetches.insert(
                pane,
                Active {
                    job,
                    request: url_request,
                    state,
                },
            );
        });
    }
}

/// Cancels an active PDF fetch `job` on `pane`.
pub fn cancel(pane: PaneId, job: u64) {
    let active = with_fetches(|fetches| {
        if fetches.get(&pane).is_some_and(|active| active.job == job) {
            fetches.remove(&pane)
        } else {
            None
        }
    });
    if let Some(active) = active {
        cancel_active(active);
    }
}

/// Cancels any active PDF fetch on `pane` as its browser closes.
pub fn pane_closing(pane: PaneId) {
    if let Some(active) = with_fetches(|fetches| fetches.remove(&pane)) {
        cancel_active(active);
    }
}

/// Cancels and drops all active PDF fetches before `cef::shutdown()`.
pub fn stop() {
    let actives: Vec<Active> = with_fetches(|fetches| fetches.drain().map(|(_, a)| a).collect());
    for active in actives {
        cancel_active(active);
    }
}
