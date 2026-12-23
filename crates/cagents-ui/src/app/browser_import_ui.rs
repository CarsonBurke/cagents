use super::*;
use cagents_browser_import::{Profile, Site};
use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone, Debug)]
pub struct Found {
    profile: Profile,
    sites: Vec<Site>,
    selected: BTreeSet<String>,
    error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_result_leads_with_what_was_imported_and_names_only_real_counts() {
        let report = |cookies, sites, skipped, undecryptable| Summary {
            cancelled: false,
            cookies,
            sites,
            profiles: 1,
            skipped,
            undecryptable,
        };
        assert_eq!(
            summary(report(1, 1, 0, 0)),
            "Imported 1 cookie for 1 site from 1 profile. Reload a tab to use its imported login."
        );
        assert_eq!(
            summary(report(12, 3, 4, 2)),
            "Imported 12 cookies for 3 sites from 1 profile. 4 unsupported, partitioned, or expired cookies were skipped. 2 cookies couldn't be decrypted and were skipped; signing in to those sites again in the source browser usually fixes this. Reload a tab to use its imported login."
        );
        assert_eq!(summary(report(0, 0, 0, 0)), "No cookies were imported.");
        assert_eq!(
            summary(Summary {
                cancelled: true,
                ..report(0, 0, 1, 0)
            }),
            "Stopped early. No cookies were imported. 1 unsupported, partitioned, or expired cookie was skipped."
        );
    }

    /// At the minimum 900x600 window with 150% interface scale, a long site
    /// list or error report scrolls, and the actions that finish, retry or
    /// cancel the import stay whole and inside the window.
    #[test]
    fn import_actions_stay_in_reach_at_the_scaled_minimum_window() {
        fn reachable(app: &Cagents, ids: &[&'static str]) {
            for id in ids {
                let geometry = |window| {
                    super::super::dialog_ui::tests::action_geometry(
                        app.browser_import_dialog().unwrap(),
                        window,
                        &widget::Id::new(*id),
                    )
                };
                let (_, _, _, natural) = geometry(cosmic::iced::Size::new(1200.0, 900.0));
                let (window, viewport, content, control) =
                    geometry(cosmic::iced::Size::new(600.0, 400.0));
                assert!(
                    control.height == natural.height
                        && control.y >= 0.0
                        && control.y + control.height <= window.height,
                    "{id} must stay whole and inside the window: {control:?}, not {natural:?}"
                );
                assert!(viewport.y + viewport.height <= control.y);
                assert!(content > viewport.height, "the body scrolls instead");
            }
        }
        /// In an ordinary window the dialog's body fits and only its long
        /// list scrolls, so the filter, pager or summary stay in view.
        fn assert_only_the_list_scrolls(app: &Cagents) {
            use cosmic::iced::advanced::{
                Layout, layout,
                widget::{Operation, Tree, operation},
            };
            struct Scrollables(Vec<(f32, f32)>);
            impl Operation for Scrollables {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                    visit(self);
                }
                fn scrollable(
                    &mut self,
                    _: Option<&widget::Id>,
                    bounds: cosmic::iced::Rectangle,
                    content: cosmic::iced::Rectangle,
                    _: cosmic::iced::Vector,
                    _: &mut dyn operation::scrollable::Scrollable,
                ) {
                    self.0.push((bounds.height, content.height));
                }
            }
            let mut element = app.browser_import_dialog().unwrap();
            let renderer = super::super::tests::headless_renderer();
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(
                    cosmic::iced::Size::ZERO,
                    cosmic::iced::Size::new(1200.0, 900.0),
                ),
            );
            let mut scrollables = Scrollables(Vec::new());
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut scrollables,
            );
            let [(body, body_content), (list, list_content)] = scrollables.0[..] else {
                panic!("a body and its list scroll: {:?}", scrollables.0);
            };
            assert!(
                body_content <= body,
                "the body fits: {body_content} in {body}"
            );
            assert!(
                list_content > list,
                "the list scrolls: {list_content} in {list}"
            );
        }
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_browser_import(Action::Open));
        drop(app.update_browser_import(Action::Consent));
        let generation = app.browser_import.generation;
        let sites: Vec<_> = (0..85)
            .map(|index| Site {
                host: format!("site-{index:03}.example.invalid"),
                cookies: index + 1,
            })
            .collect();
        let found = vec![Found {
            profile: Profile {
                browser: cagents_browser_import::Browser::Firefox,
                install: cagents_browser_import::Install::System,
                name: "Fixture profile".into(),
                database: PathBuf::from("/fixture/cookies.sqlite"),
            },
            selected: sites.iter().map(|site| site.host.clone()).collect(),
            sites,
            error: None,
        }];
        drop(app.update_browser_import(Action::Scanned(generation, Ok(found))));
        assert!(matches!(app.browser_import.phase, Phase::Selection));
        assert_only_the_list_scrolls(&app);
        reachable(
            &app,
            &[
                "dialog.browser-import.cancel",
                "dialog.browser-import.scan",
                "dialog.browser-import.import",
            ],
        );
        app.browser_import.errors = (0..30)
            .map(|index| format!("Profile {index} could not be read: the database is locked."))
            .collect();
        app.browser_import.phase = Phase::Finished("Imported 12 cookies for 3 sites.".into());
        assert_only_the_list_scrolls(&app);
        reachable(
            &app,
            &["dialog.browser-import.cancel", "dialog.browser-import.scan"],
        );
    }

    #[test]
    fn escape_cancels_the_import_surface_or_its_stop_confirmation() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update(Message::BrowserImport(Action::Open)));
        let focus = app.update(Message::BrowserImport(Action::Open));
        assert_eq!(
            super::super::tests::focused_element(app.browser_import_dialog().unwrap(), focus),
            Some(widget::Id::new("dialog.browser-import.cancel"))
        );
        let escape = || Message::KeyEvent {
            event: keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Escape),
                modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            },
            captured: false,
        };
        drop(app.update(escape()));
        assert!(!app.browser_import.open());
        drop(app.update(Message::BrowserImport(Action::Open)));
        app.browser_import.phase = Phase::Scanning;
        drop(app.update(escape()));
        assert!(app.browser_import.confirm_cancel);
        assert!(!app.browser_import.cancel.load(Ordering::Relaxed));
        drop(app.update(escape()));
        assert!(!app.browser_import.confirm_cancel);
        assert!(app.browser_import.busy());
        assert!(
            !app.browser_import.cancel.load(Ordering::Relaxed),
            "Escape from Stop import keeps the current scan"
        );
    }

    /// Each step replaces the buttons of the one before, the one just pressed
    /// among them, so each puts the keyboard on its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn every_step_of_the_import_has_the_keyboard() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let focused = |app: &Cagents, task| {
            tokio::task::block_in_place(|| {
                super::super::tests::focused_element(app.browser_import_dialog().unwrap(), task)
            })
        };
        let cancel = Some(widget::Id::new("dialog.browser-import.cancel"));
        let filter = Some(widget::Id::new("dialog.browser-import.filter"));
        drop(app.update(Message::BrowserImport(Action::Open)));

        // Dropped unrun: it would go on to scan this machine's browsers.
        drop(app.update_browser_import(Action::Consent));
        assert!(app.browser_import.step() == Step::Working);
        let generation = app.browser_import.generation;
        let asked = app.update_browser_import(Action::Cancel);
        assert_eq!(focused(&app, asked), cancel);
        let kept = app.update_browser_import(Action::KeepWorking);
        assert_eq!(focused(&app, kept), cancel);
        let scanned = app.update_browser_import(Action::Scanned(generation, Ok(Vec::new())));
        assert_eq!(focused(&app, scanned), filter);
        assert_eq!(app.nested_modal_focus_target(), filter);
        // Within a step the keyboard stays where it is.
        let typed = app.update_browser_import(Action::Filter("exa".into()));
        assert_eq!(focused(&app, typed), None);
        let nothing = app.update_browser_import(Action::Import);
        assert_eq!(focused(&app, nothing), cancel);
        let result = app.update_browser_import(Action::Finished(generation, Err("Gone".into())));
        assert_eq!(focused(&app, result), None);

        // Under another dialog the import moves nothing.
        app.browser_import.phase = Phase::Scanning;
        app.dialogs.transient_work_close = Some(window::Id::unique());
        let covered = app.update_browser_import(Action::Scanned(generation, Ok(Vec::new())));
        assert_eq!(focused(&app, covered), None);
    }

    #[test]
    fn focused_import_filter_captured_escape_cancels_the_visible_import() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update(Message::BrowserImport(Action::Open)));
        app.browser_import.phase = Phase::Selection;
        let event = dialog_ui::tests::key_press(keyboard::key::Named::Escape);
        let (messages, captured) = dialog_ui::tests::key_control(
            app.dialog().unwrap(),
            widget::Id::new("dialog.browser-import.filter"),
            event.clone(),
        );
        assert!(captured, "the actual focused COSMIC input captures Escape");
        assert!(messages.is_empty());
        drop(app.update(Message::KeyEvent { event, captured }));
        assert!(!app.browser_import.open());

        drop(app.update(Message::BrowserImport(Action::Open)));
        app.browser_import.phase = Phase::Selection;
        app.dialogs.transient_work_close = Some(window::Id::unique());
        drop(app.update(Message::KeyEvent {
            event: dialog_ui::tests::key_press(keyboard::key::Named::Escape),
            captured: true,
        }));
        assert!(
            app.browser_import.open(),
            "an obscured import must not consume the upper owner's Escape"
        );
        assert!(app.dialogs.transient_work_close.is_some());
    }

    #[test]
    fn settings_import_creates_browser_before_its_modal_can_block_creation() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        assert!(app.durable.cards.is_empty());
        let _ = app.update(Message::BrowserImport(Action::Open));
        assert!(matches!(app.browser_import.phase, Phase::Intro));
        assert_eq!(app.durable.cards.len(), 1);
        assert!(matches!(app.durable.cards[0].kind, CardKind::Browser(_)));
        assert_eq!(app.workspace.focused(), Some(app.durable.cards[0].id));
    }

    #[test]
    fn dismissed_import_can_reopen_without_duplicating_a_loading_browser() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update(Message::BrowserImport(Action::Open)));
        let card = app.durable.cards[0].id;
        drop(app.update(Message::BrowserImport(Action::Cancel)));
        assert!(!app.browser_import.open());
        assert!(!app.modal_is_open());
        drop(app.update(Message::BrowserImport(Action::Open)));
        assert!(app.browser_import.open());
        assert!(app.modal_is_open());
        assert!(app.browser_import_dialog().is_some());
        assert_eq!(app.durable.cards.len(), 1);
        assert_eq!(app.durable.cards[0].id, card);
    }

    #[test]
    fn a_persistent_profile_offers_the_import_only_when_it_asks() {
        use crate::browser::{BrowserEvent, BrowserLifecycle, ImportOffer};
        let notices = |app: &Cagents| {
            use cosmic::iced::advanced::{
                Layout, layout,
                widget::{Operation, Tree},
            };
            struct Texts(String);
            impl Operation for Texts {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                    visit(self);
                }
                fn text(&mut self, _: Option<&widget::Id>, _: cosmic::iced::Rectangle, text: &str) {
                    self.0.push_str(text);
                    self.0.push('\n');
                }
            }
            let mut dialog = app.browser_import_dialog().expect("the dialog is open");
            let renderer = super::super::tests::headless_renderer();
            let mut tree = Tree::new(dialog.as_widget());
            let node = dialog.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(
                    cosmic::iced::Size::ZERO,
                    cosmic::iced::Size::new(900.0, 980.0),
                ),
            );
            let mut texts = Texts(String::new());
            dialog
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut texts);
            texts.0
        };
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update(Message::BrowserImport(Action::Open)));
        let card = app.durable.cards[0].id;
        drop(app.update(Message::BrowserImport(Action::Cancel)));
        let visible = || BrowserEvent::LifecycleChanged(BrowserLifecycle::Visible);

        // The profile hasn't asked: the page showing doesn't offer.
        drop(app.handle_browser_event(card, visible()));
        assert!(!app.browser_import.open());
        drop(app.handle_browser_event(card, BrowserEvent::OfferImport(ImportOffer::KeyringLost)));
        assert!(matches!(app.browser_import.phase, Phase::Intro));
        let shown = notices(&app);
        assert!(shown.contains("keyring isn't available"), "{shown}");
        assert!(shown.contains("Firefox"), "{shown}");
        assert!(
            shown.contains("same keyring can't be read"),
            "KeyringLost must not promise Chromium profiles on the same keyring can be imported: {shown}"
        );
        assert!(shown.contains("saved in the in-app browser"), "{shown}");
        assert!(!shown.contains("app session"), "{shown}");
        assert_eq!(app.browser_import.offer, None, "made once");
        drop(app.update(Message::BrowserImport(Action::Cancel)));
        drop(app.handle_browser_event(card, visible()));
        assert!(!app.browser_import.open());
        // Opened by hand, it gives no reason.
        drop(app.update(Message::BrowserImport(Action::Open)));
        assert!(!notices(&app).contains("keyring isn't available"));
        drop(app.update(Message::BrowserImport(Action::Cancel)));

        // A profile that asks while an unrelated modal is open is offered when
        // the page next shows.
        app.dialogs.transient_work_close = Some(window::Id::unique());
        drop(app.handle_browser_event(card, BrowserEvent::OfferImport(ImportOffer::KeyringLost)));
        assert!(!app.browser_import.open());
        app.dialogs.transient_work_close = None;
        drop(app.handle_browser_event(card, visible()));
        assert!(notices(&app).contains("keyring isn't available"));
        drop(app.update(Message::BrowserImport(Action::Cancel)));

        // A profile that asks while the import dialog is already open (e.g.
        // opened from Settings) answers and clears the pending offer so it
        // does not reopen the next time a page shows (#8094).
        drop(app.update(Message::BrowserImport(Action::Open)));
        drop(app.handle_browser_event(card, BrowserEvent::OfferImport(ImportOffer::KeyringLost)));
        assert_eq!(app.browser_import.offer, None);
        drop(app.update(Message::BrowserImport(Action::Cancel)));
        drop(app.handle_browser_event(card, visible()));
        assert!(!app.browser_import.open());
    }
}

pub struct Transfer {
    cookies: Mutex<Option<Vec<cagents_browser_import::Cookie>>>,
    profiles: usize,
    skipped: usize,
    undecryptable: usize,
    errors: Vec<String>,
}

impl std::fmt::Debug for Transfer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserImportTransfer")
            .field("profiles", &self.profiles)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub enum Action {
    Open,
    Consent,
    Scanned(u64, Result<Vec<Found>, String>),
    Site(usize, String, bool),
    Profile(usize, bool),
    Filter(String),
    Page(usize),
    Import,
    Extracted(u64, Arc<Transfer>),
    Finished(u64, Result<crate::browser::ImportReport, String>),
    Cancel,
    KeepWorking,
    ConfirmCancel,
}

#[derive(Default)]
pub(super) struct State {
    /// The import CEF's profile asks to offer, until it is.
    pub(super) offer: Option<crate::browser::ImportOffer>,
    /// Why the import shown was offered, when the profile asked.
    reason: Option<crate::browser::ImportOffer>,
    phase: Phase,
    generation: u64,
    cancel: Arc<AtomicBool>,
    confirm_cancel: bool,
    found: Vec<Found>,
    profiles: usize,
    skipped: usize,
    undecryptable: usize,
    errors: Vec<String>,
    query: String,
    page: usize,
    rows: Vec<SelectionRow>,
}

const PAGE_ROWS: usize = 60;

/// Names what was looked for, so someone whose browser is missing can tell
/// whether it is unsupported or simply has no profile yet.
const SUPPORTED_NONE_FOUND: &str = "No browser profiles with cookies were found. Import works with Chrome, Chromium, Edge, Brave, Vivaldi, Opera, Opera GX, Helium, Thorium, Firefox, LibreWolf, Floorp, Waterfox and Zen, including Flatpak and Snap installs.";

#[derive(Clone, Copy)]
enum SelectionRow {
    Profile(usize),
    Site(usize, usize),
    Error(usize),
}

fn selection_rows(found: &[Found], query: &str) -> Vec<SelectionRow> {
    let query = query.to_lowercase();
    let mut rows = Vec::new();
    for (index, profile) in found.iter().enumerate() {
        let matches_profile = profile.profile.title().to_lowercase().contains(&query);
        let start = rows.len();
        rows.push(SelectionRow::Profile(index));
        if profile.error.is_some() && (query.is_empty() || matches_profile) {
            rows.push(SelectionRow::Error(index));
        }
        for (site, entry) in profile.sites.iter().enumerate() {
            if matches_profile || entry.host.contains(&query) {
                rows.push(SelectionRow::Site(index, site));
            }
        }
        if rows.len() == start + 1 && !matches_profile {
            rows.pop();
        }
    }
    rows
}

#[derive(Default)]
enum Phase {
    #[default]
    Closed,
    Intro,
    Scanning,
    Selection,
    Extracting,
    Importing,
    Finished(String),
}

/// What the dialog asks or shows. Moving to another of these replaces the
/// control that was pressed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Closed,
    Intro,
    Working,
    ConfirmStop,
    Selection,
    Finished,
}

impl State {
    pub(super) fn open(&self) -> bool {
        !matches!(self.phase, Phase::Closed)
    }
    fn step(&self) -> Step {
        match self.phase {
            Phase::Closed => Step::Closed,
            _ if self.confirm_cancel => Step::ConfirmStop,
            Phase::Intro => Step::Intro,
            Phase::Scanning | Phase::Extracting | Phase::Importing => Step::Working,
            Phase::Selection => Step::Selection,
            Phase::Finished(_) => Step::Finished,
        }
    }
    /// Where the keyboard starts in the step shown: the filter over the
    /// sites, or the action that backs out.
    pub(super) fn focus(&self) -> widget::Id {
        widget::Id::new(match self.step() {
            Step::Selection => "dialog.browser-import.filter",
            _ => "dialog.browser-import.cancel",
        })
    }
    pub(super) fn escape_action(&self) -> Action {
        if self.confirm_cancel {
            Action::KeepWorking
        } else {
            Action::Cancel
        }
    }
    fn busy(&self) -> bool {
        matches!(
            self.phase,
            Phase::Scanning | Phase::Extracting | Phase::Importing
        )
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// "1 cookie", "2 cookies".
fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

struct Summary {
    cancelled: bool,
    cookies: usize,
    sites: usize,
    profiles: usize,
    skipped: usize,
    undecryptable: usize,
}

/// The finished import's result, leading with whether anything was imported
/// and naming only the counts that are not zero.
fn summary(report: Summary) -> String {
    let mut text = String::new();
    if report.cancelled {
        text.push_str("Stopped early. ");
    }
    if report.cookies == 0 {
        text.push_str("No cookies were imported.");
    } else {
        text.push_str(&format!(
            "Imported {} for {} from {}.",
            count(report.cookies, "cookie"),
            count(report.sites, "site"),
            count(report.profiles, "profile"),
        ));
    }
    match report.skipped {
        0 => {}
        1 => text.push_str(" 1 unsupported, partitioned, or expired cookie was skipped."),
        n => text.push_str(&format!(
            " {n} unsupported, partitioned, or expired cookies were skipped."
        )),
    }
    match report.undecryptable {
        0 => {}
        1 => text.push_str(" 1 cookie couldn't be decrypted and was skipped; signing in to its site again in the source browser usually fixes this."),
        n => text.push_str(&format!(" {n} cookies couldn't be decrypted and were skipped; signing in to those sites again in the source browser usually fixes this.")),
    }
    if report.cookies > 0 {
        text.push_str(" Reload a tab to use its imported login.");
    }
    text
}

fn message(action: Action) -> Message {
    Message::BrowserImport(action)
}

impl Cagents {
    pub(super) fn update_browser_import(&mut self, action: Action) -> Task<Message> {
        let opens = matches!(action, Action::Open);
        let before = self.browser_import.step();
        let task = self.advance_browser_import(action);
        let step = self.browser_import.step();
        let focus = if step == Step::Closed {
            if before == Step::Closed {
                return task;
            }
            self.focus_after_dialog()
        } else if (opens || step != before) && self.browser_import_on_top() {
            iced::widget::operation::focus(self.browser_import.focus()).map(cosmic::Action::App)
        } else {
            return task;
        };
        if opens {
            // The browser tab opened for the import takes the keyboard first.
            task.chain(focus)
        } else {
            // A scan or an import runs on after its step is shown.
            Task::batch([focus, task])
        }
    }

    fn advance_browser_import(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Open => {
                if self.browser_import.busy() {
                    self.acknowledge_browser_import_offer();
                    return Task::none();
                }
                if let Some(reason) = self.browser_unavailable_reason() {
                    self.status = Some(
                        TransientNotice::error(Raised::Asked, reason.to_string())
                            .with_key(NoticeKey::BrowserUnavailable),
                    );
                    return Task::none();
                }
                let had_offer = self.browser_import.offer.is_some();
                self.browser_import.reason = self.browser_import.offer.take();
                if had_offer {
                    self.notify_browser_import_offered();
                }
                self.browser_import.phase = Phase::Intro;
                self.browser_import.confirm_cancel = false;
                self.browser_import.errors.clear();
                if !self.durable.cards.iter().any(|card| {
                    card.existence.is_open() && matches!(card.kind, CardKind::Browser(_))
                }) {
                    // Create the card in this authorized update. Queuing a
                    // public OpenBrowser message after mounting the intro
                    // would be rejected by the modal input fence.
                    return self.add_browser(Url::parse("about:blank").unwrap());
                }
            }
            Action::Consent => {
                if !matches!(
                    self.browser_import.phase,
                    Phase::Intro | Phase::Selection | Phase::Finished(_)
                ) {
                    return Task::none();
                }
                self.browser_import.generation += 1;
                self.browser_import.cancel = Arc::new(AtomicBool::new(false));
                self.browser_import.phase = Phase::Scanning;
                self.browser_import.errors.clear();
                let generation = self.browser_import.generation;
                let cancel = self.browser_import.cancel.clone();
                return cosmic::task::future(async move {
                    let found = tokio::task::spawn_blocking(move || {
                        let Some(paths) = directories::BaseDirs::new() else {
                            return Err(
                                "The local browser profile directories are unavailable.".into()
                            );
                        };
                        Ok(
                            cagents_browser_import::discover(paths.home_dir(), paths.config_dir())
                                .into_iter()
                                .map(|profile| {
                                    match cagents_browser_import::scan(&profile, &cancel) {
                                        Ok(sites) => Found {
                                            selected: sites
                                                .iter()
                                                .map(|site| site.host.clone())
                                                .collect(),
                                            profile,
                                            sites,
                                            error: None,
                                        },
                                        Err(error) => Found {
                                            profile,
                                            sites: Vec::new(),
                                            selected: BTreeSet::new(),
                                            error: Some(error.to_string()),
                                        },
                                    }
                                })
                                .collect(),
                        )
                    })
                    .await
                    .unwrap_or_else(|_| {
                        Err("The local profile scan stopped. Retry the scan.".into())
                    });
                    message(Action::Scanned(generation, found))
                });
            }
            Action::Scanned(generation, found) if generation == self.browser_import.generation => {
                self.browser_import.confirm_cancel = false;
                if self.browser_import.cancel.load(Ordering::Relaxed) {
                    self.browser_import.phase =
                        Phase::Finished("Scan cancelled. No cookies were imported.".into());
                } else {
                    match found {
                        Ok(found) => {
                            self.browser_import.rows = selection_rows(&found, "");
                            self.browser_import.query.clear();
                            self.browser_import.page = 0;
                            self.browser_import.found = found;
                            self.browser_import.phase = Phase::Selection;
                        }
                        Err(error) => self.browser_import.phase = Phase::Finished(error),
                    }
                }
            }
            Action::Site(index, host, selected)
                if matches!(self.browser_import.phase, Phase::Selection) =>
            {
                if let Some(found) = self.browser_import.found.get_mut(index)
                    && found.sites.iter().any(|site| site.host == host)
                {
                    if selected {
                        found.selected.insert(host);
                    } else {
                        found.selected.remove(&host);
                    }
                }
            }
            Action::Profile(index, selected)
                if matches!(self.browser_import.phase, Phase::Selection) =>
            {
                if let Some(found) = self.browser_import.found.get_mut(index) {
                    found.selected = if selected {
                        found.sites.iter().map(|site| site.host.clone()).collect()
                    } else {
                        BTreeSet::new()
                    };
                }
            }
            Action::Filter(query) if matches!(self.browser_import.phase, Phase::Selection) => {
                self.browser_import.rows = selection_rows(&self.browser_import.found, &query);
                self.browser_import.query = query;
                self.browser_import.page = 0;
            }
            Action::Page(page) if matches!(self.browser_import.phase, Phase::Selection) => {
                self.browser_import.page =
                    page.min(self.browser_import.rows.len().saturating_sub(1) / PAGE_ROWS);
            }
            Action::Import if matches!(self.browser_import.phase, Phase::Selection) => {
                let selected = self
                    .browser_import
                    .found
                    .iter()
                    .filter(|found| !found.selected.is_empty())
                    .cloned()
                    .collect::<Vec<_>>();
                if selected.is_empty() {
                    self.browser_import.phase =
                        Phase::Finished("No sites selected. No cookies were imported.".into());
                    return Task::none();
                }
                self.browser_import.phase = Phase::Extracting;
                let generation = self.browser_import.generation;
                let cancel = self.browser_import.cancel.clone();
                return cosmic::task::future(async move {
                    let extracted = tokio::task::spawn_blocking(move || {
                        let mut keys = cagents_browser_import::DesktopKeys::new(&cancel);
                        let mut cookies = Vec::new();
                        let mut seen = BTreeSet::new();
                        let mut bytes = 0usize;
                        let mut profiles = 0;
                        let mut skipped = 0;
                        let mut undecryptable = 0;
                        let mut errors = Vec::new();
                        let now = unix_millis() / 1000;
                        for found in selected {
                            if cancel.load(Ordering::Relaxed) {
                                break;
                            }
                            match cagents_browser_import::extract(
                                &found.profile,
                                &found.selected,
                                &mut keys,
                                &cancel,
                                now,
                            ) {
                                Ok(batch) => {
                                    profiles += 1;
                                    skipped += batch.skipped;
                                    undecryptable += batch.undecryptable;
                                    for cookie in batch.cookies {
                                        // The jar replaces by name/domain/path,
                                        // including when host-only differs.
                                        // Keep the first profile's scope too.
                                        if seen.insert((
                                            cookie.host.clone(),
                                            cookie.path.clone(),
                                            cookie.name.clone(),
                                        )) {
                                            bytes = bytes.saturating_add(cookie.value.len() + cookie.name.len() + cookie.path.len());
                                            if bytes > 64 * 1024 * 1024 || cookies.len() >= 80_000 {
                                                errors.push("The selected profiles exceed the import size limit. Import fewer profiles at a time.".into());
                                                return Transfer {cookies: Mutex::new(None), profiles: 0, skipped: 0, undecryptable: 0, errors};
                                            }
                                            cookies.push(cookie);
                                        }
                                    }
                                }
                                Err(error) => errors.push(format!(
                                    "{}: {error}",
                                    found.profile.title()
                                )),
                            }
                        }
                        Transfer {
                            cookies: Mutex::new(Some(cookies)),
                            profiles,
                            skipped,
                            undecryptable,
                            errors,
                        }
                    })
                    .await
                    .unwrap_or_else(|_| Transfer {
                        cookies: Mutex::new(None),
                        profiles: 0,
                        skipped: 0,
                        undecryptable: 0,
                        errors: vec![
                            "The local extraction worker stopped. Retry the import.".into(),
                        ],
                    });
                    message(Action::Extracted(generation, Arc::new(extracted)))
                });
            }
            Action::Extracted(generation, transfer)
                if generation == self.browser_import.generation =>
            {
                self.browser_import.profiles = transfer.profiles;
                self.browser_import.skipped = transfer.skipped;
                self.browser_import.undecryptable = transfer.undecryptable;
                self.browser_import.errors = transfer.errors.clone();
                let cookies = transfer
                    .cookies
                    .lock()
                    .ok()
                    .and_then(|mut cookies| cookies.take())
                    .unwrap_or_default();
                if self.browser_import.cancel.load(Ordering::Relaxed) {
                    self.browser_import.confirm_cancel = false;
                    self.browser_import.phase =
                        Phase::Finished("Import cancelled. No cookies were written.".into());
                    return Task::none();
                }
                let (sender, result) = crossbeam_channel::bounded(1);
                let request = crate::browser::ImportRequest {
                    cookies,
                    cancel: self.browser_import.cancel.clone(),
                    result: sender,
                };
                let Some(CardRuntime::Browser(browser)) = self
                    .cards
                    .values()
                    .find(|card| matches!(card, CardRuntime::Browser(_)))
                else {
                    self.browser_import.phase =
                        Phase::Finished("Open an in-app browser tab and retry.".into());
                    return Task::none();
                };
                if browser.handle.import_cookies(request).is_err() {
                    self.browser_import.phase = Phase::Finished(
                        "The browser is unavailable. Reopen its tab and retry.".into(),
                    );
                    return Task::none();
                }
                self.browser_import.phase = Phase::Importing;
                return cosmic::task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        result.recv().unwrap_or_else(|_| {
                            Err("The browser stopped before import completed.".into())
                        })
                    })
                    .await
                    .unwrap_or_else(|_| Err("The browser import worker stopped.".into()));
                    message(Action::Finished(generation, result))
                });
            }
            Action::Finished(generation, result)
                if generation == self.browser_import.generation =>
            {
                self.acknowledge_browser_import_offer();
                self.browser_import.confirm_cancel = false;
                self.browser_import.phase = Phase::Finished(match result {
                    Ok(report) => summary(Summary {
                        cancelled: report.cancelled,
                        cookies: report.cookies,
                        sites: report.sites,
                        profiles: self.browser_import.profiles,
                        skipped: report.skipped + self.browser_import.skipped,
                        undecryptable: self.browser_import.undecryptable,
                    }),
                    Err(error) => error,
                });
            }
            Action::Cancel => {
                if self.browser_import.busy() {
                    self.browser_import.confirm_cancel = true;
                } else {
                    self.browser_import.phase = Phase::Closed;
                    self.browser_import.found.clear();
                }
            }
            Action::KeepWorking => self.browser_import.confirm_cancel = false,
            Action::ConfirmCancel => {
                self.browser_import.cancel.store(true, Ordering::Relaxed);
                self.browser_import.confirm_cancel = false;
                if let Some(CardRuntime::Browser(browser)) = self
                    .cards
                    .values()
                    .find(|card| matches!(card, CardRuntime::Browser(_)))
                {
                    let _ = browser.handle.cancel_import();
                }
            }
            _ => {}
        }
        Task::none()
    }

    // Match the owners drawn above this surface in App::dialog. Captured
    // Escape from its focused filter still belongs to this visible dialog.
    pub(super) fn browser_import_on_top(&self) -> bool {
        self.top_modal() == Some(super::overlay_stack::ModalLayer::BrowserImport)
    }

    fn notify_browser_import_offered(&self) {
        if let Some(CardRuntime::Browser(browser)) = self
            .cards
            .values()
            .find(|card| matches!(card, CardRuntime::Browser(_)))
        {
            // The profile asks again at the next launch if this
            // doesn't reach it.
            let _ = browser.handle.import_offered();
        }
    }

    fn acknowledge_browser_import_offer(&mut self) {
        if self.browser_import.offer.take().is_some() {
            self.notify_browser_import_offered();
        }
    }

    pub(super) fn browser_import_dialog(&self) -> Option<Element<'_, Message>> {
        let state = &self.browser_import;
        if !state.open() {
            return None;
        }
        let mut content: Vec<Element<'_, Message>> =
            vec![crate::design::title("Import browser logins").into()];
        let button = |label: &'static str, action| {
            let id = match action {
                Action::Cancel | Action::KeepWorking => Some("dialog.browser-import.cancel"),
                Action::Consent => Some("dialog.browser-import.scan"),
                Action::Import => Some("dialog.browser-import.import"),
                _ => None,
            };
            let button = if matches!(action, Action::ConfirmCancel) {
                crate::ui_controls::button::destructive(label)
            } else {
                crate::ui_controls::button::secondary(label)
            };
            let button = button.on_press(message(action));
            match id {
                Some(id) => button.id(widget::Id::new(id)).into(),
                None => button.into(),
            }
        };
        let actions: Element<'_, Message> = if state.confirm_cancel {
            content.push(notice_body("Stop this import? A scan may be waiting for the desktop keyring. Cookies already written into the in-app browser remain there."));
            super::dialog_ui::confirmation_actions(
                button("Keep going", Action::KeepWorking),
                button("Stop import", Action::ConfirmCancel),
            )
        } else {
            match &state.phase {
                Phase::Intro => {
                    if state.reason == Some(crate::browser::ImportOffer::KeyringLost) {
                        content.push(notice_body("Your desktop keyring isn't available, so the in-app browser can't read the logins it saved with it. They may return once the keyring is back. Until then, you can still import from Firefox-based browsers or Chromium profiles that don't use this keyring; Chromium profiles encrypted with the same keyring can't be read until it returns."));
                    }
                    content.push(notice_body("Read cookie databases from browser profiles on this machine? This covers Chrome, Edge, Brave, Vivaldi, Opera, Helium and other Chromium-based browsers, and Firefox, LibreWolf, Floorp, Waterfox and Zen. You choose the sites before importing. Chromium-based browsers may ask to unlock your desktop keyring."));
                    content.push(notice_body("Cookie values stay in this app's browser and are never sent to its terminal service. Source profiles are read-only. Imported logins are saved in the in-app browser for your tabs, not agents' pages; some sites may still require signing in."));
                    widget::row::with_children(vec![
                        button("Skip", Action::Cancel),
                        button("Scan local profiles", Action::Consent),
                    ])
                    .spacing(space::S)
                    .into()
                }
                Phase::Scanning | Phase::Extracting | Phase::Importing => {
                    content.push(notice_body(if state.cancel.load(Ordering::Relaxed) {
                        "Stopping… Close a pending keyring prompt to finish cancelling."
                    } else {
                        match state.phase {
                            Phase::Scanning => "Reading local profile names and sites…",
                            Phase::Extracting => {
                                "Reading selected cookies. Your desktop keyring may ask for access…"
                            }
                            _ => "Importing selected sites into the in-app browser…",
                        }
                    }));
                    button("Cancel", Action::Cancel)
                }
                Phase::Selection => {
                    if state.found.is_empty() {
                        content.push(notice_body(SUPPORTED_NONE_FOUND));
                    }
                    content.push(notice_body("Choose sites to import. If profiles overlap, the first selected profile wins. Container and partitioned cookies are skipped. Some logins may still need signing in."));
                    content.push(
                        crate::ui_controls::field::search("Filter sites or profiles", &state.query)
                            .id(widget::Id::new("dialog.browser-import.filter"))
                            .on_input(|query| message(Action::Filter(query)))
                            .into(),
                    );
                    let mut rows: Vec<Element<'_, Message>> = Vec::new();
                    for row in state
                        .rows
                        .iter()
                        .skip(state.page * PAGE_ROWS)
                        .take(PAGE_ROWS)
                    {
                        match *row {
                            SelectionRow::Profile(index) => {
                                let found = &state.found[index];
                                rows.push(
                                    crate::ui_controls::field::checkbox(
                                        crate::ui_controls::CheckState::of(
                                            found.selected.len(),
                                            found.sites.len(),
                                        ),
                                    )
                                    .label(format!(
                                        "{} · {} selected",
                                        found.profile.title(),
                                        found.selected.len()
                                    ))
                                    .on_toggle(move |selected| {
                                        message(Action::Profile(index, selected))
                                    })
                                    .into(),
                                );
                            }
                            SelectionRow::Error(index) => {
                                if let Some(error) = &state.found[index].error {
                                    rows.push(crate::design::body(error.clone()).into());
                                }
                            }
                            SelectionRow::Site(index, site) => {
                                let found = &state.found[index];
                                let site = &found.sites[site];
                                let host = site.host.clone();
                                rows.push(
                                    widget::container(
                                        crate::ui_controls::field::checkbox(
                                            found.selected.contains(&site.host),
                                        )
                                        .label(format!(
                                            "{} · {}",
                                            site.host,
                                            count(site.cookies, "cookie")
                                        ))
                                        .on_toggle(
                                            move |selected| {
                                                message(Action::Site(index, host.clone(), selected))
                                            },
                                        ),
                                    )
                                    .padding([0, 20])
                                    .into(),
                                );
                            }
                        }
                    }
                    let pages = state.rows.len().div_ceil(PAGE_ROWS).max(1);
                    content.push(
                        widget::row::with_children(vec![
                            crate::ui_controls::button::secondary("Previous")
                                .on_press_maybe(
                                    (state.page > 0).then(|| message(Action::Page(state.page - 1))),
                                )
                                .into(),
                            // Next keeps its place as the page number
                            // gains a digit.
                            crate::ui_controls::reserved(
                                crate::design::body(format!("Page {} of {pages}", state.page + 1)),
                                [crate::design::body(format!("Page {pages} of {pages}")).into()],
                                iced::alignment::Horizontal::Center,
                            ),
                            crate::ui_controls::button::secondary("Next")
                                .on_press_maybe(
                                    (state.page + 1 < pages)
                                        .then(|| message(Action::Page(state.page + 1))),
                                )
                                .into(),
                        ])
                        .spacing(space::S)
                        .into(),
                    );
                    // The rows scroll on their own, so the filter and pager
                    // stay in view while a page is read; a short window
                    // scrolls the whole body as well.
                    content.push(dialog_ui::scrolled_region(
                        widget::column::with_children(rows).spacing(space::S),
                        360.0,
                    ));
                    widget::row::with_children(vec![
                        button("Cancel", Action::Cancel),
                        button("Scan again", Action::Consent),
                        button("Import selected", Action::Import),
                    ])
                    .spacing(space::S)
                    .into()
                }
                Phase::Finished(detail) => {
                    content.push(notice_body(detail.clone()));
                    // The summary stays above however long the error report is.
                    if !state.errors.is_empty() {
                        content.push(dialog_ui::scrolled_region(
                            widget::column::with_children(
                                state
                                    .errors
                                    .iter()
                                    .map(|error| crate::design::body(error.clone()).into())
                                    .collect::<Vec<_>>(),
                            )
                            .spacing(space::L),
                            360.0,
                        ));
                    }
                    widget::row::with_children(vec![
                        button("Done", Action::Cancel),
                        button("Retry", Action::Consent),
                    ])
                    .spacing(space::S)
                    .into()
                }
                Phase::Closed => return None,
            }
        };
        // Long site lists and error reports scroll; the actions that finish,
        // retry or cancel the import stay in reach at any size and scale.
        Some(dialog_ui::overlay(
            dialog_ui::scrolling_surface_with_actions(
                widget::column::with_children(content).spacing(space::L),
                actions,
                620.0,
                760.0,
            ),
            Some(message(Action::Cancel)),
            1.0,
        ))
    }
}
