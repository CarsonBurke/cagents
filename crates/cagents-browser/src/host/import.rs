//! The person's sign-ins imported from another browser, set in their own
//! profile, and the offer to import them.
//!
//! Cookies are set through the global request context's cookie manager,
//! which only the person's panes use: an agent's pane runs in a context of
//! its own (see `profiles`), so no agent sees them. They persist with the
//! profile like any cookie Chromium stores. The import runs in bounded
//! chunks on the message loop, each waiting for Chromium to answer its
//! cookies before the next, so panes stay responsive. A cancellation is
//! answered at once, with what Chromium has confirmed so far: an answer
//! that never comes, as when its network service crashes, can't hold the
//! import up. Answers that come later are for a job no longer running, and
//! are ignored.
//!
//! Values leave this process's buffers zeroed (see
//! [`cagents_browser::cookies`]). The copies CEF's strings make are
//! Chromium's, as the values are once set. Nothing here logs a value.

use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap, VecDeque},
    io,
    path::PathBuf,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use cagents_browser::{
    cookies::{self, Cookie as Imported, SameSite},
    keyring::PasswordStore,
    panes::ClientId,
    profile_state::ProfileState,
    protocol::{Event, ImportOffer, ImportOutcome},
};
use cef::*;

use crate::clients;

/// An import, by the client that asked for it and the number it goes by there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Job {
    pub client: ClientId,
    pub id: u64,
}

/// The person's profile, as the pane host chose its store.
struct Profile {
    path: PathBuf,
    store: PasswordStore,
    offer: Mutex<Option<ImportOffer>>,
    basic_notice: AtomicBool,
}

static PROFILE: OnceLock<Profile> = OnceLock::new();

/// Names the person's profile, its store this launch, whether the person
/// should be offered an import, and whether to tell them once that cookies
/// are stored without the system keyring.
pub fn set_profile(
    path: PathBuf,
    store: PasswordStore,
    offer: Option<ImportOffer>,
    basic_notice: bool,
) {
    let _ = PROFILE.set(Profile {
        path,
        store,
        offer: Mutex::new(offer),
        basic_notice: AtomicBool::new(basic_notice),
    });
}

/// Asks `client` to offer the import and/or show the one-time no-keyring
/// notice, if the profile wants either.
pub fn offer(client: ClientId) {
    let Some(profile) = PROFILE.get() else { return };
    let reason = *profile
        .offer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(reason) = reason {
        clients::send_to(client, Event::OfferImport { reason }, Vec::new());
    }
    if profile.basic_notice.swap(false, Ordering::AcqRel) {
        clients::send_to(client, Event::CookiesWithoutKeyring, Vec::new());
    }
}

/// The UI offered the import, so the profile doesn't ask again until its
/// keyring is lost.
pub fn offered() {
    let Some(profile) = PROFILE.get() else { return };
    if profile
        .offer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
        .is_none()
    {
        return;
    }
    let mut state = ProfileState::load(&profile.path);
    state.offered(profile.store);
    if let Err(error) = state.save(&profile.path) {
        eprintln!("cagents-browser: could not remember that the import was offered: {error}");
    }
}

/// Cookies the reader thread took from an import's memfd, by job, until the
/// message loop takes them.
static RECEIVED: Mutex<Option<HashMap<Job, io::Result<Vec<Imported>>>>> = Mutex::new(None);

/// Reads import `job`'s cookies from its memfd, off the message loop.
pub fn receive(job: Job, fd: Option<&std::os::fd::OwnedFd>) {
    let cookies = fd
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no cookies were attached"))
        .and_then(cookies::attached);
    RECEIVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_or_insert_default()
        .insert(job, cookies);
}

/// How many cookies a chunk sets before waiting for Chromium's answers.
const CHUNK: usize = 256;

struct Import {
    job: Job,
    manager: CookieManager,
    waiting: VecDeque<Imported>,
    /// Cookies set whose answers haven't come.
    pending: usize,
    accepted: u32,
    skipped: u32,
    sites: BTreeSet<String>,
    cancelled: bool,
}

thread_local! {
    static IMPORT: RefCell<Option<Import>> = const { RefCell::new(None) };
}

fn answer(job: Job, outcome: ImportOutcome) {
    clients::send_to(
        job.client,
        Event::CookiesImported {
            job: job.id,
            outcome,
        },
        Vec::new(),
    );
}

fn failed(job: Job, reason: &str) {
    answer(
        job,
        ImportOutcome::Failed {
            reason: reason.into(),
        },
    );
}

/// Starts import `job`, with the cookies [`receive`] took for it.
pub fn start(job: Job) {
    let cookies = RECEIVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
        .and_then(|received| received.remove(&job));
    let cookies = match cookies {
        Some(Ok(cookies)) => cookies,
        Some(Err(error)) => {
            eprintln!(
                "cagents-browser: could not read import {}'s cookies: {error}",
                job.id
            );
            return failed(job, "The browser couldn't read the cookies to import.");
        }
        None => return failed(job, "The browser received no cookies to import."),
    };
    if IMPORT.with_borrow(Option::is_some) {
        return failed(job, "Another browser import is already running.");
    }
    // The person's profile: the global context, which no agent's pane uses.
    let Some(manager) = cookie_manager_get_global_manager(None) else {
        return failed(job, "The browser's cookie store is unavailable.");
    };
    IMPORT.set(Some(Import {
        job,
        manager,
        waiting: cookies.into(),
        pending: 0,
        accepted: 0,
        skipped: 0,
        sites: BTreeSet::new(),
        cancelled: false,
    }));
    step(job);
}

/// Stops import `job` and answers at once with the cookies Chromium has
/// confirmed so far; it may still set those it was handed.
pub fn cancel(job: Job) {
    let running = IMPORT.with_borrow_mut(|import| {
        let import = import.as_mut().filter(|import| import.job == job)?;
        import.cancelled = true;
        import.waiting.clear();
        Some(())
    });
    if running.is_some() {
        finish();
    }
}

/// Import `job`, the one running, if it is.
fn running<T>(job: Job, f: impl FnOnce(&mut Import) -> T) -> Option<T> {
    IMPORT.with_borrow_mut(|import| import.as_mut().filter(|import| import.job == job).map(f))
}

/// Sets import `job`'s next chunk of cookies.
fn step(job: Job) {
    let Some((manager, chunk)) = running(job, |import| {
        let take = import.waiting.len().min(CHUNK);
        (
            import.manager.clone(),
            import.waiting.drain(..take).collect::<Vec<_>>(),
        )
    }) else {
        return;
    };
    let mut refused = 0;
    for imported in chunk {
        let (url, cookie) = cef_cookie(&imported);
        let mut callback = SetCookieDone::new(job, imported.host.clone());
        // Counted before it is set: its answer may come at once.
        running(job, |import| import.pending += 1);
        if manager.set_cookie(Some(&url), Some(&cookie), Some(&mut callback)) != 1 {
            running(job, |import| {
                import.pending = import.pending.saturating_sub(1)
            });
            refused += 1;
        }
    }
    running(job, |import| import.skipped += refused);
    advance(job);
}

/// One of import `job`'s cookies was answered.
fn completed(job: Job, host: String, success: bool) {
    let answered = running(job, |import| {
        import.pending = import.pending.saturating_sub(1);
        if success {
            import.accepted += 1;
            import.sites.insert(host);
        } else {
            import.skipped += 1;
        }
    });
    if answered.is_some() {
        advance(job);
    }
}

/// Once import `job`'s chunk is answered, sets the next on a later turn of
/// the loop, or finishes.
fn advance(job: Job) {
    match running(job, |import| {
        (import.pending == 0).then_some(!import.waiting.is_empty())
    }) {
        Some(Some(true)) => {
            let mut task = StepTask::new(job);
            post_task(ThreadId::UI, Some(&mut task));
        }
        Some(Some(false)) => finish(),
        _ => {}
    }
}

/// Writes the cookies set to disk, then answers: once the person hears the
/// import is done, a crash before Chromium's own flush keeps it. A cancelled
/// import is answered without waiting.
fn finish() {
    let Some(import) = IMPORT.take() else { return };
    let outcome = ImportOutcome::Imported {
        accepted: import.accepted,
        skipped: import.skipped,
        sites: u32::try_from(import.sites.len()).unwrap_or(u32::MAX),
        cancelled: import.cancelled,
    };
    if import.cancelled {
        // The person is waiting to stop it: answered now, written anyway.
        import.manager.flush_store(None);
        return answer(import.job, outcome);
    }
    let mut flushed = Flushed::new(import.job, outcome.clone());
    if import.manager.flush_store(Some(&mut flushed)) != 1 {
        // Not queued, so its callback never runs.
        answer(import.job, outcome);
    }
}

/// Microseconds between the Windows epoch, which CEF's times count from, and
/// the Unix epoch.
const UNIX_EPOCH_IN_WINDOWS_MICROS: i64 = 11_644_473_600_000_000;

/// The address CEF sets `imported` for, and the cookie. A domain cookie
/// names its host as its domain, which Chromium makes `.host`; a host-only
/// cookie names none.
fn cef_cookie(imported: &Imported) -> (CefString, Cookie) {
    let scheme = if imported.secure { "https" } else { "http" };
    let host = if imported.host.contains(':') {
        format!("[{}]", imported.host)
    } else {
        imported.host.clone()
    };
    let url = CefString::from(format!("{scheme}://{host}{}", imported.path).as_str());
    let expires = imported.expires.and_then(|seconds| {
        seconds
            .checked_mul(1_000_000)?
            .checked_add(UNIX_EPOCH_IN_WINDOWS_MICROS)
    });
    let cookie = Cookie {
        name: CefString::from(imported.name.as_str()),
        value: CefString::from(imported.value.as_str()),
        domain: if imported.domain {
            CefString::from(imported.host.as_str())
        } else {
            CefString::default()
        },
        path: CefString::from(imported.path.as_str()),
        secure: imported.secure.into(),
        httponly: imported.http_only.into(),
        has_expires: expires.is_some().into(),
        expires: Basetime {
            val: expires.unwrap_or_default(),
        },
        same_site: match imported.same_site {
            SameSite::None => CookieSameSite::NO_RESTRICTION,
            SameSite::Lax => CookieSameSite::LAX_MODE,
            SameSite::Strict => CookieSameSite::STRICT_MODE,
        },
        priority: CookiePriority::MEDIUM,
        ..Default::default()
    };
    (url, cookie)
}

wrap_set_cookie_callback! {
    struct SetCookieDone {
        job: Job,
        host: String,
    }

    impl SetCookieCallback {
        fn on_complete(&self, success: ::std::os::raw::c_int) {
            completed(self.job, self.host.clone(), success == 1);
        }
    }
}

wrap_completion_callback! {
    struct Flushed {
        job: Job,
        outcome: ImportOutcome,
    }

    impl CompletionCallback {
        fn on_complete(&self) {
            answer(self.job, self.outcome.clone());
        }
    }
}

wrap_task! {
    struct StepTask {
        job: Job,
    }

    impl Task {
        fn execute(&self) {
            step(self.job);
        }
    }
}
