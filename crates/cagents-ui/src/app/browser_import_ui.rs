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
    /// What an earlier scan's choice left out, kept while the profile can't
    /// be read.
    left_out: BTreeSet<String>,
    error: Option<cagents_browser_import::Error>,
}

impl Found {
    fn select(&mut self, host: &str, selected: bool) {
        if selected {
            self.selected.insert(host.to_owned());
        } else {
            self.selected.remove(host);
        }
    }

    /// Leaves out the sites that were left out of `before`, an earlier scan of
    /// the same profile.
    fn keep_choice(&mut self, before: &Self) {
        self.left_out = if before.error.is_some() {
            before.left_out.clone()
        } else {
            before
                .sites
                .iter()
                .filter(|site| !before.selected.contains(&site.host))
                .map(|site| site.host.clone())
                .collect()
        };
        self.selected.retain(|host| !self.left_out.contains(host));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scanned profile with `sites` sites, all selected.
    fn profile(sites: usize) -> Found {
        let sites: Vec<_> = (0..sites)
            .map(|index| Site {
                host: format!("site-{index:03}.example.invalid"),
                cookies: index + 1,
            })
            .collect();
        Found {
            profile: Profile {
                browser: cagents_browser_import::Browser::Firefox,
                install: cagents_browser_import::Install::System,
                name: "Fixture profile".into(),
                database: PathBuf::from("/fixture/cookies.sqlite"),
            },
            selected: sites.iter().map(|site| site.host.clone()).collect(),
            sites,
            left_out: BTreeSet::new(),
            error: None,
        }
    }

    #[test]
    fn the_result_leads_with_what_was_imported_and_names_only_real_counts() {
        let report = |cookies, sites, skipped, undecryptable| Summary {
            cancelled: false,
            cookies,
            sites,
            profiles: 1,
            skipped,
            undecryptable,
            unread: false,
            may_pass: false,
        };
        let one = summary(report(1, 1, 0, 0));
        assert_eq!(one.title, "Browser logins imported");
        assert_eq!(
            one.body,
            "Cookies for 1 site from 1 profile are now in the in-app browser."
        );
        assert_eq!(one.details, ["1 cookie imported."]);
        assert!(one.imported && !one.again);

        // Skipped cookies are routine; ones that couldn't be read are not.
        let skipped = summary(report(12, 3, 4, 0));
        assert_eq!(
            skipped.details,
            [
                "12 cookies imported.",
                "4 cookies skipped because they had expired or can't be used here."
            ]
        );
        assert!(!skipped.again);
        let undecryptable = summary(report(12, 3, 0, 2));
        assert!(undecryptable.details[1].starts_with("2 cookies couldn't be decrypted."));
        assert!(undecryptable.imported && undecryptable.again);
        let partial = summary(Summary {
            unread: true,
            may_pass: true,
            ..report(12, 3, 0, 0)
        });
        assert_eq!(partial.title, "Some browser logins imported");
        assert!(partial.imported && partial.again);
        // A profile this app can't read stays that way.
        for cookies in [0, 12] {
            let unsupported = summary(Summary {
                unread: true,
                ..report(cookies, 3, 0, 0)
            });
            assert!(!unsupported.again);
        }

        let none = summary(report(0, 0, 0, 0));
        assert_eq!(none.title, "No browser logins imported");
        assert!(none.details.is_empty());
        assert!(!none.imported);
        let stopped = summary(Summary {
            cancelled: true,
            ..report(0, 0, 1, 0)
        });
        assert_eq!(stopped.title, "Import stopped");
        assert!(stopped.body.contains("hadn't confirmed any cookies"));
        assert!(!stopped.imported);
    }

    /// Every step closes as other dialogs do: its answers end at the
    /// dialog's right edge, and a clean import offers nothing to do again.
    #[test]
    fn every_step_closes_at_the_right_and_only_a_partial_import_offers_another() {
        let window = cosmic::iced::Size::new(1200.0, 900.0);
        let bounds = |app: &Cagents, id: &'static str| {
            dialog_ui::tests::action_geometry(
                app.browser_import_dialog().unwrap(),
                window,
                &widget::Id::new(id),
            )
            .3
        };
        let present = |app: &Cagents, id: &'static str| {
            super::super::tests::focused_element(
                app.browser_import_dialog().unwrap(),
                iced::widget::operation::focus(widget::Id::new(id)).map(cosmic::Action::App),
            )
            .is_some()
        };
        let edge = (window.width + 620.0) / 2.0 - space::L;
        let ends = |app: &Cagents, id| {
            let control = bounds(app, id);
            assert!(
                (control.x + control.width - edge).abs() < 1.0,
                "{id} ends at {}, not {edge}",
                control.x + control.width
            );
        };
        let (cancel, scan) = ("dialog.browser-import.cancel", "dialog.browser-import.scan");
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_browser_import(Action::Open));
        ends(&app, scan);
        app.browser_import.phase = Phase::Importing;
        ends(&app, cancel);
        let report = |undecryptable| {
            summary(Summary {
                cancelled: false,
                cookies: 709,
                sites: 230,
                profiles: 9,
                skipped: 936,
                undecryptable,
                unread: false,
                may_pass: false,
            })
        };
        app.browser_import.phase = Phase::Finished(report(0));
        ends(&app, cancel);
        assert!(!present(&app, scan));
        app.browser_import.phase = Phase::Finished(report(1));
        ends(&app, cancel);
        assert!(present(&app, scan));
        app.browser_import.phase = Phase::Finished(Outcome::failed(IMPORT_FAILED, "Gone"));
        ends(&app, scan);
        let choose = "dialog.browser-import.choose";
        assert!(!present(&app, choose));
        app.browser_import.phase =
            Phase::Finished(Outcome::failed(IMPORT_FAILED, "Gone").of_choice());
        ends(&app, "dialog.browser-import.import");
        assert!(present(&app, choose) && !present(&app, scan));
        app.browser_import.phase = Phase::Finished(Outcome {
            again: false,
            ..Outcome::failed(IMPORT_FAILED, "Gone").of_choice()
        });
        ends(&app, cancel);
        assert!(present(&app, choose) && !present(&app, scan));
        app.browser_import.phase = Phase::Scanning;
        app.browser_import.confirm_cancel = true;
        ends(&app, "dialog.browser-import.stop");
        app.browser_import.confirm_cancel = false;
        let generation = app.browser_import.generation;
        drop(app.update_browser_import(Action::Scanned(generation, Ok(vec![profile(1)]))));
        ends(&app, "dialog.browser-import.import");
    }

    /// Profiles that hold no site leave nothing to choose, so the scan ends
    /// with what went wrong instead.
    #[test]
    fn a_scan_without_a_site_says_why_instead_of_asking_for_one() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_browser_import(Action::Open));
        let mut scan = |found| {
            app.browser_import.phase = Phase::Scanning;
            app.browser_import.errors.clear();
            let generation = app.browser_import.generation;
            drop(app.update_browser_import(Action::Scanned(generation, Ok(found))));
            let Phase::Finished(outcome) = &app.browser_import.phase else {
                panic!("the scan ends the import");
            };
            (outcome.title, app.browser_import.errors.clone())
        };
        let unreadable = Found {
            error: Some(cagents_browser_import::Error::Busy),
            ..profile(0)
        };
        let title = unreadable.profile.title();
        assert_eq!(
            scan(vec![unreadable, profile(0)]),
            (
                IMPORT_FAILED,
                vec![format!("{title}: {}", cagents_browser_import::Error::Busy)]
            )
        );
        for (error, again) in [
            (cagents_browser_import::Error::Busy, true),
            (cagents_browser_import::Error::UnsupportedSchema, false),
        ] {
            let found = Found {
                error: Some(error),
                ..profile(0)
            };
            assert_eq!(Outcome::no_sites(&[found]).again, again);
        }
        assert_eq!(
            scan(vec![profile(0)]),
            ("No browser logins found", Vec::new())
        );
        assert_eq!(scan(Vec::new()).0, "No browser profiles found");
    }

    /// The box above the list takes every site the filter shows, on every
    /// page, and a new scan keeps what was left out.
    #[test]
    fn a_few_sites_are_picked_without_unticking_each_profile() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_browser_import(Action::Open));
        app.browser_import.phase = Phase::Scanning;
        let generation = app.browser_import.generation;
        drop(app.update_browser_import(Action::Scanned(generation, Ok(vec![profile(85)]))));
        let selected = |app: &Cagents| app.browser_import.found[0].selected.len();
        assert_eq!(selected(&app), 85);
        drop(app.update_browser_import(Action::Shown(false)));
        assert_eq!(selected(&app), 0);
        drop(app.update_browser_import(Action::Filter("site-01".into())));
        drop(app.update_browser_import(Action::Shown(true)));
        assert_eq!(selected(&app), 10);

        // The browser holds this profile while another is read.
        let busy = Found {
            error: Some(cagents_browser_import::Error::Busy),
            ..profile(0)
        };
        let mut other = profile(1);
        other.profile.database = PathBuf::from("/fixture/other.sqlite");
        for (found, expected) in [(vec![busy, other], 0), (vec![profile(86)], 11)] {
            app.browser_import.phase = Phase::Scanning;
            drop(app.update_browser_import(Action::Scanned(generation, Ok(found))));
            assert_eq!(selected(&app), expected, "those, and the site that is new");
        }
    }

    #[test]
    fn a_scan_counts_its_profiles_and_an_older_scans_count_is_ignored() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_browser_import(Action::Open));
        drop(app.update_browser_import(Action::Consent));
        let generation = app.browser_import.generation;
        assert_eq!(app.browser_import.reading, None);
        let reading = |generation, at| Action::Reading {
            generation,
            at,
            of: 8,
        };
        drop(app.update_browser_import(reading(generation, 3)));
        assert_eq!(app.browser_import.reading, Some((3, 8)));
        drop(app.update_browser_import(reading(generation - 1, 7)));
        assert_eq!(app.browser_import.reading, Some((3, 8)));
        // Scanning again starts its count over.
        drop(app.update_browser_import(Action::Scanned(generation, Ok(vec![profile(1)]))));
        drop(app.update_browser_import(Action::Consent));
        assert_eq!(app.browser_import.reading, None);
    }

    /// A stop the browser never confirmed is still a stop, not a failure.
    #[test]
    fn a_stopped_import_is_not_called_a_failure() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_browser_import(Action::Open));
        app.browser_import.phase = Phase::Importing;
        app.browser_import.cancel.store(true, Ordering::Relaxed);
        let generation = app.browser_import.generation;
        drop(app.update_browser_import(Action::Finished(generation, Err("Unconfirmed".into()))));
        let Phase::Finished(outcome) = &app.browser_import.phase else {
            panic!("the import ended");
        };
        assert_eq!(outcome.title, IMPORT_STOPPED);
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
        let found = vec![profile(85)];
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
        app.browser_import.phase = Phase::Finished(summary(Summary {
            cancelled: false,
            cookies: 12,
            sites: 3,
            profiles: 1,
            skipped: 0,
            undecryptable: 0,
            unread: true,
            may_pass: true,
        }));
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
        let scanned = app.update_browser_import(Action::Scanned(generation, Ok(vec![profile(1)])));
        assert_eq!(focused(&app, scanned), filter);
        assert_eq!(app.nested_modal_focus_target(), filter);
        // Within a step the keyboard stays where it is.
        let typed = app.update_browser_import(Action::Filter("exa".into()));
        assert_eq!(focused(&app, typed), None);
        // With nothing selected there is nothing to import, and the step stays.
        drop(app.update_browser_import(Action::Profile(0, false)));
        let nothing = app.update_browser_import(Action::Import);
        assert_eq!(focused(&app, nothing), None);
        assert!(app.browser_import.step() == Step::Selection);
        let result = app.update_browser_import(Action::Finished(generation, Err("Gone".into())));
        assert_eq!(focused(&app, result), cancel);

        // A scan that finds no profile has no sites to choose from.
        app.browser_import.phase = Phase::Scanning;
        drop(app.update_browser_import(Action::Scanned(generation, Ok(Vec::new()))));
        assert!(app.browser_import.step() == Step::Finished);

        // Once it is stopping, Escape doesn't ask to stop it again.
        app.browser_import.phase = Phase::Scanning;
        app.browser_import.cancel.store(true, Ordering::Relaxed);
        let again = app.update_browser_import(Action::Cancel);
        assert_eq!(focused(&app, again), None);
        assert!(app.browser_import.step() == Step::Working);
        app.browser_import.cancel.store(false, Ordering::Relaxed);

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
        assert!(captured, "the dialog takes Escape ahead of its field");
        assert!(matches!(messages.as_slice(), [Message::EscapeDialog]));
        for message in messages {
            drop(app.update(message));
        }
        drop(app.update(Message::KeyEvent { event, captured }));
        assert!(!app.browser_import.open());

        drop(app.update(Message::BrowserImport(Action::Open)));
        app.browser_import.phase = Phase::Selection;
        app.dialogs.transient_work_close = Some(window::Id::unique());
        drop(dialog_ui::tests::press(
            &mut app,
            widget::Id::new(TRANSIENT_CLOSE_CANCEL),
            dialog_ui::tests::key_press(keyboard::key::Named::Escape),
        ));
        assert!(
            app.browser_import.open(),
            "an obscured import must not consume the upper owner's Escape"
        );
        assert!(app.dialogs.transient_work_close.is_none());
    }

    /// An app about to import `profile(2)`'s first site, whose only browser
    /// tab is saved and hasn't started.
    #[cfg(feature = "browser-protocol-fixture")]
    fn choosing() -> Cagents {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.add_browser(Url::parse("https://example.test/").unwrap()));
        assert!(matches!(
            app.cards.get(&app.durable.cards[0].id),
            Some(CardRuntime::Loading)
        ));
        drop(app.update_browser_import(Action::Open));
        drop(app.update_browser_import(Action::Consent));
        let generation = app.browser_import.generation;
        drop(app.update_browser_import(Action::Scanned(generation, Ok(vec![profile(2)]))));
        let left_out = app.browser_import.found[0].sites[1].host.clone();
        drop(app.update_browser_import(Action::Site(0, left_out, false)));
        app
    }

    #[cfg(feature = "browser-protocol-fixture")]
    fn extracted(app: &mut Cagents) {
        let generation = app.browser_import.generation;
        let transfer = Transfer {
            cookies: Mutex::new(Some(Vec::new())),
            profiles: 1,
            skipped: 0,
            undecryptable: 0,
            errors: Vec::new(),
            may_pass: false,
        };
        drop(app.update_browser_import(Action::Extracted(generation, Arc::new(transfer))));
    }

    /// The import has an engine of its own, so it needs no tab: neither one
    /// this window hasn't started nor a new one.
    #[cfg(feature = "browser-protocol-fixture")]
    #[test]
    fn an_import_needs_no_running_tab() {
        let spawns = BrowserHandle::record_spawns();
        let mut app = choosing();
        drop(app.update_browser_import(Action::Import));
        extracted(&mut app);
        // The engine is still starting: the import waits for it.
        assert!(matches!(app.browser_import.phase, Phase::Importing));
        assert!(spawns.spawns().is_empty());

        app.browser_factory =
            Some(crate::browser::RawWaylandSubsurfaceFactory::prepared_registry_fixture());
        extracted(&mut app);
        let [(page, agent, visible)] = &spawns.spawns()[..] else {
            panic!("the import starts one engine");
        };
        assert_eq!(page.url.as_str(), "about:blank");
        assert!(agent.is_none() && !visible);
        assert_eq!(app.durable.cards.len(), 1);
        let engine = app.browser_import.browser.as_ref().unwrap();
        assert!(matches!(
            engine.sent_import_commands()[..],
            [crate::browser::Command::Import(_)]
        ));

        drop(app.update_browser_import(Action::Cancel));
        drop(app.update_browser_import(Action::ConfirmCancel));
        let engine = app.browser_import.browser.as_ref().unwrap();
        assert!(matches!(
            engine.sent_import_commands()[..],
            [crate::browser::Command::CancelImport]
        ));
        let generation = app.browser_import.generation;
        drop(app.update_browser_import(Action::Finished(generation, Err("Gone".into()))));
        // It stays to be tried again, and goes a while after the dialog.
        let held = app.browser_import.held;
        drop(app.update_browser_import(Action::LetGo(held)));
        assert!(app.browser_import.browser.is_some());
        drop(app.update_browser_import(Action::Cancel));
        drop(app.update_browser_import(Action::LetGo(held)));
        assert!(app.browser_import.browser.is_some());
        drop(app.update_browser_import(Action::LetGo(held + 1)));
        assert!(app.browser_import.browser.is_none());
    }

    /// A failure costs nobody the sites they picked: they try again as they
    /// are, can be changed, and are there when the import is opened anew.
    #[cfg(feature = "browser-protocol-fixture")]
    #[test]
    fn a_failed_import_keeps_the_choice() {
        let _spawns = BrowserHandle::record_spawns();
        let mut app = choosing();
        let chosen = app.browser_import.found[0].selected.clone();
        assert_eq!(chosen.len(), 1);
        app.browser_factory =
            Some(crate::browser::RawWaylandSubsurfaceFactory::prepared_registry_fixture());
        let fail = |app: &mut Cagents| {
            drop(app.update_browser_import(Action::Import));
            assert!(matches!(app.browser_import.phase, Phase::Extracting));
            extracted(app);
            let generation = app.browser_import.generation;
            drop(app.update_browser_import(Action::Finished(generation, Err("Gone".into()))));
            assert!(app.browser_import.chosen());
            assert_eq!(app.browser_import.found[0].selected, chosen);
        };
        fail(&mut app);
        fail(&mut app);
        drop(app.update_browser_import(Action::Choose));
        assert!(matches!(app.browser_import.phase, Phase::Selection));
        fail(&mut app);

        drop(app.update_browser_import(Action::Cancel));
        assert!(!app.browser_import.open());
        drop(app.update_browser_import(Action::Open));
        drop(app.update_browser_import(Action::Consent));
        let generation = app.browser_import.generation;
        drop(app.update_browser_import(Action::Scanned(generation, Ok(vec![profile(2)]))));
        assert_eq!(app.browser_import.found[0].selected, chosen);

        // Once imported, the engine stays long enough for the browser to ask
        // it about the desktop's GPU, and the choice goes with the dialog.
        drop(app.update_browser_import(Action::Import));
        extracted(&mut app);
        app.browser_import.offer = Some(crate::browser::ImportOffer::New);
        let generation = app.browser_import.generation;
        let report = crate::browser::ImportReport {
            cookies: 1,
            sites: 1,
            ..Default::default()
        };
        drop(app.update_browser_import(Action::Finished(generation, Ok(report))));
        assert!(app.browser_import.offer.is_none());
        // A failure's own hold, over by now, doesn't cut this one short.
        let held = app.browser_import.held;
        drop(app.update_browser_import(Action::LetGo(held - 1)));
        assert!(app.browser_import.browser.is_some());
        drop(app.update_browser_import(Action::Cancel));
        assert!(app.browser_import.found.is_empty());
        assert!(app.browser_import.browser.is_some());
        let held = app.browser_import.held;
        drop(app.update_browser_import(Action::LetGo(held)));
        assert!(app.browser_import.browser.is_none());
    }

    /// Only the person's own tabs on a site just imported load again, and the
    /// result counts those that couldn't.
    #[test]
    fn open_tabs_of_the_imported_sites_load_again() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let pages = [
            "https://site-000.example.invalid/inbox",
            "https://app.site-000.example.invalid/",
            "https://notsite-000.example.invalid/",
            "https://site-001.example.invalid/",
        ];
        for page in pages {
            drop(app.add_browser(Url::parse(page).unwrap()));
        }
        let cards: Vec<CardId> = pages
            .iter()
            .map(|page| {
                app.durable
                    .cards
                    .iter()
                    .find(|card| {
                        matches!(&card.kind, CardKind::Browser(session)
                            if session.current_url.as_str() == *page)
                    })
                    .unwrap()
                    .id
            })
            .collect();
        for card in &cards {
            app.cards
                .insert(*card, browser_window::tests::page_runtime(None));
        }
        app.browser_import.found = vec![profile(2)];
        let host = app.browser_import.found[0].sites[1].host.clone();
        app.browser_import.found[0].select(&host, false);
        app.browser_import.phase = Phase::Importing;
        let generation = app.browser_import.generation;
        let report = crate::browser::ImportReport {
            cookies: 3,
            sites: 1,
            ..Default::default()
        };
        drop(app.update_browser_import(Action::Finished(generation, Ok(report))));
        let anew: Vec<bool> = cards
            .iter()
            .map(|card| {
                let Some(CardRuntime::Browser(browser)) = app.cards.get(card) else {
                    panic!("expected a browser");
                };
                !browser.handle.sent_import_commands().is_empty()
            })
            .collect();
        assert_eq!(anew, [true, true, false, false]);

        let details = |app: &Cagents| {
            let Phase::Finished(outcome) = &app.browser_import.phase else {
                panic!("the import ended");
            };
            outcome.details.len()
        };
        let before = details(&app);
        drop(app.update_browser_import(Action::Reopened(generation, 0)));
        assert_eq!(details(&app), before);
        drop(app.update_browser_import(Action::Reopened(generation, 1)));
        assert_eq!(details(&app), before + 1);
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
        drop(app.add_browser(Url::parse("https://example.test/").unwrap()));
        let card = app.durable.cards[0].id;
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
    /// Whether another try may read what these errors kept out.
    may_pass: bool,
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
    /// Scan `generation` is reading its profile `at` of `of`, from 1.
    Reading {
        generation: u64,
        at: usize,
        of: usize,
    },
    Scanned(u64, Result<Vec<Found>, String>),
    Site(usize, String, bool),
    Profile(usize, bool),
    /// Selects, or not, every site the filter shows.
    Shown(bool),
    Filter(String),
    Page(usize),
    Import,
    Extracted(u64, Arc<Transfer>),
    Finished(u64, Result<crate::browser::ImportReport, String>),
    /// How many open tabs of the imported sites were left as they are.
    Reopened(u64, usize),
    /// The engine of an import that ended is no longer needed, unless it was
    /// held again since.
    LetGo(u64),
    /// Back to the sites chosen for an import that failed.
    Choose,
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
    /// The engine the import runs in, a browser with no page and no tab, so
    /// that it needs none of the person's to be open or started.
    pub(super) browser: Option<BrowserHandle>,
    /// The last time the engine was held for a while, see [`ENGINE_HELD`].
    held: u64,
    phase: Phase,
    generation: u64,
    /// The profile the scan is reading and how many there are, from 1.
    reading: Option<(usize, usize)>,
    cancel: Arc<AtomicBool>,
    confirm_cancel: bool,
    found: Vec<Found>,
    profiles: usize,
    skipped: usize,
    undecryptable: usize,
    errors: Vec<String>,
    errors_may_pass: bool,
    query: String,
    page: usize,
    rows: Vec<SelectionRow>,
}

const PAGE_ROWS: usize = 60;

/// Names what was looked for, so someone whose browser is missing can tell
/// whether it is unsupported or simply has no profile yet.
const SUPPORTED_NONE_FOUND: &str = "No profiles with cookies were found on this computer. Import works with Chrome, Chromium, Edge, Brave, Vivaldi, Opera, Opera GX, Helium, Thorium, Firefox, LibreWolf, Floorp, Waterfox and Zen, including Flatpak and Snap installs.";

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
    Finished(Outcome),
}

/// How an import ended, as its last step says it.
struct Outcome {
    title: &'static str,
    body: String,
    /// Counts and causes nobody has to act on to use what was imported.
    details: Vec<String>,
    imported: bool,
    /// Trying again from here may import more.
    again: bool,
    /// What the person chose is ready to import again.
    chosen: bool,
}

impl Outcome {
    /// Nothing was imported, for the reason `body` gives.
    fn failed(title: &'static str, body: impl Into<String>) -> Self {
        Self {
            title,
            body: body.into(),
            details: Vec::new(),
            imported: false,
            again: true,
            chosen: false,
        }
    }

    /// An import of the chosen sites, which ended as this one says.
    fn of_choice(self) -> Self {
        Self {
            chosen: !self.imported,
            ..self
        }
    }

    /// A scan that found profiles but no site in any of them.
    fn no_sites(found: &[Found]) -> Self {
        let mut errors = found.iter().filter_map(|found| found.error).peekable();
        if errors.peek().is_some() {
            Self {
                again: errors.any(cagents_browser_import::Error::may_pass),
                ..Self::failed(
                    IMPORT_FAILED,
                    "No sites could be read from your browser profiles.",
                )
            }
        } else {
            Self::failed(
                "No browser logins found",
                "The browser profiles on this computer have no cookies to import.",
            )
        }
    }
}

const IMPORT_FAILED: &str = "Couldn't import browser logins";
const IMPORT_STOPPED: &str = "Import stopped";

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
    /// Whether an import of the chosen sites failed and they can be imported
    /// again as they are.
    fn chosen(&self) -> bool {
        matches!(&self.phase, Phase::Finished(outcome) if outcome.chosen)
    }
    /// Whether nothing is left to do here: the dialog is closed, or says what
    /// was imported.
    fn over(&self) -> bool {
        match &self.phase {
            Phase::Closed => true,
            Phase::Finished(outcome) => outcome.imported,
            _ => false,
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
    /// A selected profile couldn't be read.
    unread: bool,
    /// Another try may read it.
    may_pass: bool,
}

/// The finished import's result: what was imported and what to do next, with
/// the counts that are not zero as details.
fn summary(report: Summary) -> Outcome {
    let imported = report.cookies > 0;
    let mut details = Vec::new();
    if imported {
        details.push(format!("{} imported.", count(report.cookies, "cookie")));
    }
    if report.skipped > 0 {
        details.push(format!(
            "{} skipped because they had expired or can't be used here.",
            count(report.skipped, "cookie")
        ));
    }
    if report.undecryptable > 0 {
        details.push(format!(
            "{} couldn't be decrypted. Unlocking your desktop keyring, or signing in again in the source browser, usually fixes this.",
            count(report.undecryptable, "cookie")
        ));
    }
    Outcome {
        title: if report.cancelled {
            IMPORT_STOPPED
        } else if !imported {
            "No browser logins imported"
        } else if report.unread {
            "Some browser logins imported"
        } else {
            "Browser logins imported"
        },
        body: if imported {
            format!(
                "Cookies for {} from {} are now in the in-app browser.",
                count(report.sites, "site"),
                count(report.profiles, "profile"),
            )
        } else if report.cancelled {
            // Chromium may still set the ones it was handed.
            "The browser hadn't confirmed any cookies when the import stopped. A few may still have been imported.".into()
        } else {
            "None of the selected cookies could be imported.".into()
        },
        details,
        imported,
        again: report.cancelled
            || report.may_pass
            || report.undecryptable > 0
            || (!imported && !report.unread),
        chosen: false,
    }
}

/// What `kept` open tabs, left as they are, need from the person.
fn kept_tabs(kept: usize) -> String {
    if kept == 1 {
        "1 open tab wasn't reloaded, so nothing in it was lost. Reload it to use these logins."
            .to_owned()
    } else {
        format!(
            "{kept} open tabs weren't reloaded, so nothing in them was lost. Reload them to use these logins."
        )
    }
}

/// Whether a page on `host` may have cookies of `site`: its own host, or one
/// beneath it.
fn in_site(host: &str, site: &str) -> bool {
    host.strip_suffix(site)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

/// How long an import waits before it looks again for an engine that is still
/// starting.
const ENGINE_WAIT: Duration = Duration::from_millis(200);

/// How long an import's engine stays once it ended or its dialog closed. An import that started the
/// browser can be over before the browser has found out, within eight seconds,
/// whether this desktop takes the frames the GPU draws. With no engine left to
/// ask, it would draw every later page in software. One that failed waits with
/// the dialog, for the browser may start only as what it failed for passes.
const ENGINE_HELD: Duration = Duration::from_secs(10);

/// The sites of every browser profile on this computer, telling `reading` of
/// each profile, from 1, and how many there are, before it is read.
fn scan_profiles(
    cancel: &AtomicBool,
    mut reading: impl FnMut(usize, usize),
) -> Result<Vec<Found>, String> {
    let paths = directories::BaseDirs::new()
        .ok_or("The local browser profile directories are unavailable.")?;
    let profiles = cagents_browser_import::discover(paths.home_dir(), paths.config_dir());
    let of = profiles.len();
    Ok(profiles
        .into_iter()
        .enumerate()
        .map(|(index, profile)| {
            reading(index + 1, of);
            match cagents_browser_import::scan(&profile, cancel) {
                Ok(sites) => Found {
                    selected: sites.iter().map(|site| site.host.clone()).collect(),
                    profile,
                    sites,
                    left_out: BTreeSet::new(),
                    error: None,
                },
                Err(error) => Found {
                    profile,
                    sites: Vec::new(),
                    selected: BTreeSet::new(),
                    left_out: BTreeSet::new(),
                    error: Some(error),
                },
            }
        })
        .collect())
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
        } else if (opens || step != before) && self.top_modal() == Some(ModalLayer::BrowserImport) {
            iced::widget::operation::focus(self.browser_import.focus()).map(cosmic::Action::App)
        } else {
            return task;
        };
        Task::batch([focus, task])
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
                self.browser_import.reading = None;
                self.browser_import.errors.clear();
                let generation = self.browser_import.generation;
                let cancel = self.browser_import.cancel.clone();
                let scan_task = cosmic::task::stream(cosmic::iced::stream::channel(
                    4,
                    async move |mut output: cosmic::iced::futures::channel::mpsc::Sender<
                        Message,
                    >| {
                        use cosmic::iced::futures::SinkExt;
                        let mut reading = output.clone();
                        let found = tokio::task::spawn_blocking(move || {
                            scan_profiles(&cancel, |at, of| {
                                // One the window hasn't drained yet is only
                                // replaced by the next.
                                let _ = reading.try_send(message(Action::Reading {
                                    generation,
                                    at,
                                    of,
                                }));
                            })
                        })
                        .await
                        .unwrap_or_else(|_| {
                            Err("The scan of this computer's browsers stopped.".into())
                        });
                        let _ = output
                            .send(message(Action::Scanned(generation, found)))
                            .await;
                    },
                ));
                return scan_task;
            }
            Action::Reading { generation, at, of }
                if generation == self.browser_import.generation =>
            {
                self.browser_import.reading = Some((at, of));
            }
            Action::Scanned(generation, found) if generation == self.browser_import.generation => {
                self.browser_import.confirm_cancel = false;
                if self.browser_import.cancel.load(Ordering::Relaxed) {
                    self.browser_import.phase = Phase::Finished(Outcome::failed(
                        IMPORT_STOPPED,
                        "No cookies were imported.",
                    ));
                } else {
                    match found {
                        Ok(found) if found.is_empty() => {
                            self.browser_import.phase = Phase::Finished(Outcome::failed(
                                "No browser profiles found",
                                SUPPORTED_NONE_FOUND,
                            ));
                        }
                        Ok(found) if found.iter().all(|found| found.sites.is_empty()) => {
                            self.browser_import.errors = found
                                .iter()
                                .filter_map(|found| {
                                    let error = found.error?;
                                    Some(format!("{}: {error}", found.profile.title()))
                                })
                                .collect();
                            self.browser_import.phase = Phase::Finished(Outcome::no_sites(&found));
                        }
                        Ok(mut found) => {
                            for found in &mut found {
                                let before = self.browser_import.found.iter().find(|before| {
                                    before.profile.database == found.profile.database
                                });
                                if let Some(before) = before {
                                    found.keep_choice(before);
                                }
                            }
                            self.browser_import.rows = selection_rows(&found, "");
                            self.browser_import.query.clear();
                            self.browser_import.page = 0;
                            self.browser_import.found = found;
                            self.browser_import.phase = Phase::Selection;
                        }
                        Err(error) => {
                            self.browser_import.phase =
                                Phase::Finished(Outcome::failed(IMPORT_FAILED, error));
                        }
                    }
                }
            }
            Action::Site(index, host, selected)
                if matches!(self.browser_import.phase, Phase::Selection) =>
            {
                if let Some(found) = self.browser_import.found.get_mut(index)
                    && found.sites.iter().any(|site| site.host == host)
                {
                    found.select(&host, selected);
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
            Action::Shown(selected) if matches!(self.browser_import.phase, Phase::Selection) => {
                let State { rows, found, .. } = &mut self.browser_import;
                for row in rows.iter() {
                    if let SelectionRow::Site(index, site) = *row {
                        let host = found[index].sites[site].host.clone();
                        found[index].select(&host, selected);
                    }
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
            Action::Import
                if matches!(self.browser_import.phase, Phase::Selection)
                    || self.browser_import.chosen() =>
            {
                let selected = self
                    .browser_import
                    .found
                    .iter()
                    .filter(|found| !found.selected.is_empty())
                    .cloned()
                    .collect::<Vec<_>>();
                if selected.is_empty() {
                    return Task::none();
                }
                self.browser_import.generation += 1;
                self.browser_import.cancel = Arc::new(AtomicBool::new(false));
                self.browser_import.errors.clear();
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
                        let mut may_pass = false;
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
                                                return Transfer {cookies: Mutex::new(None), profiles: 0, skipped: 0, undecryptable: 0, errors, may_pass: true};
                                            }
                                            cookies.push(cookie);
                                        }
                                    }
                                }
                                Err(error) => {
                                    may_pass |= error.may_pass();
                                    errors.push(format!("{}: {error}", found.profile.title()));
                                }
                            }
                        }
                        Transfer {
                            cookies: Mutex::new(Some(cookies)),
                            profiles,
                            skipped,
                            undecryptable,
                            errors,
                            may_pass,
                        }
                    })
                    .await
                    .unwrap_or_else(|_| Transfer {
                        cookies: Mutex::new(None),
                        profiles: 0,
                        skipped: 0,
                        undecryptable: 0,
                        errors: vec![
                            "Reading the selected cookies stopped before it finished.".into(),
                        ],
                        may_pass: true,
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
                self.browser_import.errors_may_pass = transfer.may_pass;
                if self.browser_import.cancel.load(Ordering::Relaxed) {
                    self.browser_import.confirm_cancel = false;
                    self.end_browser_import(
                        Outcome::failed(IMPORT_STOPPED, "No cookies were imported.").of_choice(),
                    );
                    return Task::none();
                }
                // Said as the import it is, while the engine still starts.
                self.browser_import.phase = Phase::Importing;
                if let Some(reason) = self.browser_unavailable_reason() {
                    self.browser_import.confirm_cancel = false;
                    self.end_browser_import(
                        Outcome::failed(IMPORT_FAILED, reason.to_string()).of_choice(),
                    );
                    return Task::none();
                }
                let Some(factory) = self.browser_factory.clone() else {
                    return Task::batch([
                        self.browser_factory_task(),
                        cosmic::task::future(async move {
                            tokio::time::sleep(ENGINE_WAIT).await;
                            message(Action::Extracted(generation, transfer))
                        }),
                    ]);
                };
                let asking = std::mem::take(&mut self.browser_import.confirm_cancel);
                let cookies = transfer
                    .cookies
                    .lock()
                    .ok()
                    .and_then(|mut cookies| cookies.take())
                    .unwrap_or_default();
                let (sender, result) = crossbeam_channel::bounded(1);
                let request = crate::browser::ImportRequest {
                    cookies,
                    cancel: self.browser_import.cancel.clone(),
                    result: sender,
                };
                // One still held from the last import serves this one too.
                let engine = self.browser_import.browser.take().map(Ok);
                let browser = match engine.unwrap_or_else(|| {
                    BrowserHandle::spawn(
                        BrowserRestoreState {
                            url: Url::parse("about:blank").unwrap(),
                            history: Vec::new(),
                            history_index: 0,
                            scroll_x: 0.0,
                            scroll_y: 0.0,
                            scale_factor: 1.0,
                            viewport: PhysicalViewport::new(1280, 800),
                        },
                        None,
                        None,
                        false,
                        Some(factory),
                    )
                }) {
                    Ok(browser) => browser,
                    Err(error) => {
                        self.end_browser_import(
                            Outcome::failed(
                                IMPORT_FAILED,
                                format!("The in-app browser couldn't start: {error}"),
                            )
                            .of_choice(),
                        );
                        return Task::none();
                    }
                };
                if let Err(error) = browser.import_cookies(request) {
                    self.begin_browser_teardown(browser);
                    self.end_browser_import(
                        Outcome::failed(
                            IMPORT_FAILED,
                            format!("The in-app browser couldn't start: {error}"),
                        )
                        .of_choice(),
                    );
                    return Task::none();
                }
                self.browser_import.browser = Some(browser);
                self.browser_import.confirm_cancel = asking;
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
                self.browser_import.confirm_cancel = false;
                match &self.browser_import.browser {
                    // Whoever imported has no use for the offer the engine
                    // may still bring, or that one waits to be shown.
                    Some(browser) if result.is_ok() => {
                        self.browser_import.offer = None;
                        let _ = browser.import_offered();
                    }
                    _ => self.acknowledge_browser_import_offer(),
                }
                let outcome = match result {
                    Ok(report) => summary(Summary {
                        cancelled: report.cancelled,
                        cookies: report.cookies,
                        sites: report.sites,
                        profiles: self.browser_import.profiles,
                        skipped: report.skipped + self.browser_import.skipped,
                        undecryptable: self.browser_import.undecryptable,
                        unread: !self.browser_import.errors.is_empty(),
                        may_pass: self.browser_import.errors_may_pass,
                    }),
                    Err(error) if self.browser_import.cancel.load(Ordering::Relaxed) => {
                        Outcome::failed(IMPORT_STOPPED, error)
                    }
                    Err(error) => Outcome::failed(IMPORT_FAILED, error),
                };
                let imported = outcome.imported;
                self.end_browser_import(outcome.of_choice());
                return Task::batch([
                    if imported {
                        self.open_imported_tabs_anew(generation)
                    } else {
                        Task::none()
                    },
                    self.hold_engine(),
                ]);
            }
            Action::Reopened(generation, kept)
                if generation == self.browser_import.generation && kept > 0 =>
            {
                if let Phase::Finished(outcome) = &mut self.browser_import.phase {
                    outcome.details.push(kept_tabs(kept));
                }
            }
            // A dialog with more to do may import with it yet, and holds it
            // anew as it closes.
            Action::LetGo(held)
                if held == self.browser_import.held && self.browser_import.over() =>
            {
                if let Some(browser) = self.browser_import.browser.take() {
                    self.begin_browser_teardown(browser);
                }
            }
            Action::Choose if self.browser_import.chosen() => {
                self.browser_import.errors.clear();
                self.browser_import.phase = Phase::Selection;
            }
            Action::Cancel => {
                if self.browser_import.busy() {
                    // Once it is stopping there is nothing left to ask.
                    self.browser_import.confirm_cancel =
                        !self.browser_import.cancel.load(Ordering::Relaxed);
                } else {
                    // Opened again before anything was imported, it offers
                    // the same choice.
                    if self.browser_import.over() {
                        self.browser_import.found.clear();
                    }
                    self.browser_import.phase = Phase::Closed;
                    return self.hold_engine();
                }
            }
            Action::KeepWorking => self.browser_import.confirm_cancel = false,
            Action::ConfirmCancel => {
                self.browser_import.cancel.store(true, Ordering::Relaxed);
                self.browser_import.confirm_cancel = false;
                if let Some(browser) = &self.browser_import.browser {
                    let _ = browser.cancel_import();
                }
            }
            _ => {}
        }
        Task::none()
    }

    /// Shows how the import ended. Its engine goes later, see [`ENGINE_HELD`].
    fn end_browser_import(&mut self, outcome: Outcome) {
        self.browser_import.phase = Phase::Finished(outcome);
    }

    /// Lets the import's engine go after [`ENGINE_HELD`] from now.
    fn hold_engine(&mut self) -> Task<Message> {
        if self.browser_import.browser.is_none() {
            return Task::none();
        }
        self.browser_import.held += 1;
        let held = self.browser_import.held;
        cosmic::task::future(async move {
            tokio::time::sleep(ENGINE_HELD).await;
            message(Action::LetGo(held))
        })
    }

    /// Loads the person's open tabs of the imported sites again, except any
    /// that would lose something.
    fn open_imported_tabs_anew(&self, generation: u64) -> Task<Message> {
        let sites: HashSet<&str> = self
            .browser_import
            .found
            .iter()
            .flat_map(|found| found.selected.iter().map(String::as_str))
            .collect();
        let (kept, left) = crossbeam_channel::unbounded();
        for card in &self.durable.cards {
            let (CardKind::Browser(session), Some(CardRuntime::Browser(browser))) =
                (&card.kind, self.cards.get(&card.id))
            else {
                continue;
            };
            let imported = browser.profile.is_none()
                && session
                    .current_url
                    .host_str()
                    .is_some_and(|host| sites.iter().any(|site| in_site(host, site)));
            if !imported {
                continue;
            }
            if browser.dialog.is_some() {
                // What they answer it with isn't the engine's to know.
                let _ = kept.send(());
            } else {
                let _ = browser.handle.open_anew(kept.clone());
            }
        }
        drop(kept);
        cosmic::task::future(async move {
            let kept = tokio::task::spawn_blocking(move || left.iter().count())
                .await
                .unwrap_or(0);
            message(Action::Reopened(generation, kept))
        })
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
        use crate::ui_controls::button;
        // The control that backs out of the step shown, where the keyboard
        // starts, and the one that scans.
        let back = |label: &'static str, action| {
            button::secondary(label)
                .id(widget::Id::new("dialog.browser-import.cancel"))
                .on_press(message(action))
        };
        let scan = |button: button::Button<'static, Message>| {
            button
                .id(widget::Id::new("dialog.browser-import.scan"))
                .on_press(message(Action::Consent))
        };
        let title = match &state.phase {
            _ if state.confirm_cancel => "Stop this import?",
            Phase::Selection => "Choose sites to import",
            Phase::Finished(outcome) => outcome.title,
            _ => "Import browser logins",
        };
        let mut content: Vec<Element<'_, Message>> = vec![crate::design::title(title).into()];
        let actions: Element<'_, Message> = if state.confirm_cancel {
            content.push(notice_body(if matches!(state.phase, Phase::Importing) {
                "Cookies already imported stay in the in-app browser."
            } else {
                "Nothing has been imported yet."
            }));
            dialog_ui::confirmation_actions(
                back("Keep going", Action::KeepWorking),
                button::destructive("Stop import")
                    .id(widget::Id::new("dialog.browser-import.stop"))
                    .on_press(message(Action::ConfirmCancel)),
            )
        } else {
            match &state.phase {
                Phase::Intro => {
                    if state.reason == Some(crate::browser::ImportOffer::KeyringLost) {
                        content.push(notice_body("Your desktop keyring isn't available, so the in-app browser can't read the logins it saved with it. They may return once the keyring is back. Until then, you can still import from Firefox-based browsers or Chromium profiles that don't use this keyring; Chromium profiles encrypted with the same keyring can't be read until it returns."));
                    }
                    content.push(notice_body("Stay signed in to your sites by copying cookies from the other browsers on this computer. You choose the sites before anything is imported."));
                    content.push(notice_detail("Works with Chrome, Edge, Brave, Vivaldi, Opera, Helium and other Chromium-based browsers, and with Firefox, LibreWolf, Floorp, Waterfox and Zen. Chromium-based browsers may ask to unlock your desktop keyring."));
                    content.push(notice_detail("Your other browsers aren't changed. Cookies are saved in the in-app browser and nowhere else, for your tabs and not agents' pages. Some sites may still ask you to sign in."));
                    dialog_ui::confirmation_actions(
                        // Offered unasked, it is skipped; opened by hand, cancelled.
                        back(
                            if state.reason.is_some() {
                                "Skip"
                            } else {
                                "Cancel"
                            },
                            Action::Cancel,
                        ),
                        scan(button::primary("Find browsers")),
                    )
                }
                Phase::Scanning | Phase::Extracting | Phase::Importing => {
                    let stopping = state.cancel.load(Ordering::Relaxed);
                    content.push(
                        widget::row::with_children(vec![
                            crate::ui_controls::activity_spinner(
                                16.0,
                                crate::design::accent_color,
                            ),
                            notice_body(match (&state.phase, state.reading) {
                                _ if stopping => {
                                    "Stopping… If your desktop keyring is asking for access, close its prompt.".to_owned()
                                }
                                (Phase::Scanning, Some((at, of))) => {
                                    format!("Reading browser profile {at} of {of}…")
                                }
                                (Phase::Scanning, None) => {
                                    "Looking for browser profiles and their sites…".to_owned()
                                }
                                (Phase::Extracting, _) => {
                                    "Reading the selected cookies. Your desktop keyring may ask for access…".to_owned()
                                }
                                _ => "Importing into the in-app browser…".to_owned(),
                            }),
                        ])
                        .spacing(space::S)
                        .align_y(Alignment::Center)
                        .into(),
                    );
                    dialog_ui::closing_actions(
                        None,
                        [button::secondary("Cancel")
                            .id(widget::Id::new("dialog.browser-import.cancel"))
                            .focus_stop(true)
                            .on_press_maybe((!stopping).then(|| message(Action::Cancel)))
                            .into()],
                    )
                }
                Phase::Selection => {
                    content.push(notice_detail("If profiles have the same cookie, the first selected profile's is used. Some sites may still ask you to sign in."));
                    content.push(
                        crate::ui_controls::field::search("Filter sites or profiles", &state.query)
                            .id(widget::Id::new("dialog.browser-import.filter"))
                            .on_input(|query| message(Action::Filter(query)))
                            .into(),
                    );
                    let shown = || {
                        state.rows.iter().filter_map(|row| match *row {
                            SelectionRow::Site(index, site) => Some((index, site)),
                            _ => None,
                        })
                    };
                    let sites = shown().count();
                    if sites > 1 {
                        let selected = shown()
                            .filter(|(index, site)| {
                                let found = &state.found[*index];
                                found.selected.contains(&found.sites[*site].host)
                            })
                            .count();
                        content.push(
                            crate::ui_controls::field::checkbox(
                                crate::ui_controls::CheckState::of(selected, sites),
                            )
                            .label(if state.query.is_empty() {
                                format!("All sites · {selected} selected")
                            } else {
                                format!("All matching sites · {selected} selected")
                            })
                            .on_toggle(|selected| message(Action::Shown(selected)))
                            .into(),
                        );
                    }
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
                                    .label(if found.error.is_some() {
                                        found.profile.title()
                                    } else {
                                        format!(
                                            "{} · {} selected",
                                            found.profile.title(),
                                            found.selected.len()
                                        )
                                    })
                                    // A profile that couldn't be read has
                                    // no sites to select.
                                    .on_toggle_maybe(found.error.is_none().then_some(
                                        move |selected| message(Action::Profile(index, selected)),
                                    ))
                                    .into(),
                                );
                            }
                            SelectionRow::Error(index) => {
                                if let Some(error) = state.found[index].error {
                                    rows.push(
                                        widget::container(
                                            crate::design::body(error.to_string()).class(
                                                cosmic::theme::Text::Custom(
                                                    crate::design::warning_text,
                                                ),
                                            ),
                                        )
                                        .padding([0, 20])
                                        .into(),
                                    );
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
                    if rows.is_empty() {
                        rows.push(crate::design::caption("No matching sites or profiles").into());
                    }
                    // The rows scroll on their own, so the filter and pager
                    // stay in view while a page is read; a short window
                    // scrolls the whole body as well.
                    content.push(dialog_ui::scrolled_region(
                        widget::column::with_children(rows).spacing(space::S),
                        360.0,
                    ));
                    let pages = state.rows.len().div_ceil(PAGE_ROWS);
                    if pages > 1 {
                        content.push(
                            widget::row::with_children(vec![
                                button::secondary("Previous")
                                    .on_press_maybe(
                                        (state.page > 0)
                                            .then(|| message(Action::Page(state.page - 1))),
                                    )
                                    .into(),
                                // Next keeps its place as the page number
                                // gains a digit.
                                crate::ui_controls::reserved(
                                    crate::design::body(format!(
                                        "Page {} of {pages}",
                                        state.page + 1
                                    )),
                                    [crate::design::body(format!("Page {pages} of {pages}"))
                                        .into()],
                                    iced::alignment::Horizontal::Center,
                                ),
                                button::secondary("Next")
                                    .on_press_maybe(
                                        (state.page + 1 < pages)
                                            .then(|| message(Action::Page(state.page + 1))),
                                    )
                                    .into(),
                            ])
                            .spacing(space::S)
                            .align_y(Alignment::Center)
                            .into(),
                        );
                    }
                    let selected = state
                        .found
                        .iter()
                        .flat_map(|found| &found.selected)
                        .collect::<HashSet<_>>()
                        .len();
                    dialog_ui::confirmation_actions_beside(
                        Some(scan(button::quiet("Scan again").outdent()).into()),
                        back("Cancel", Action::Cancel),
                        // The filter can hide sites this imports too.
                        button::primary(match selected {
                            0 => "Import".to_owned(),
                            selected => format!("Import {}", count(selected, "site")),
                        })
                        .id(widget::Id::new("dialog.browser-import.import"))
                        .disabled_reason("Select at least one site")
                        .on_press_maybe((selected > 0).then(|| message(Action::Import))),
                    )
                }
                Phase::Finished(outcome) => {
                    content.push(notice_body(outcome.body.as_str()));
                    if !outcome.details.is_empty() {
                        content.push(notice_detail(outcome.details.join("\n")));
                    }
                    // The summary stays above however long the error report is.
                    if !state.errors.is_empty() {
                        content.push(dialog_ui::scrolled_region(
                            widget::column::with_children(
                                state
                                    .errors
                                    .iter()
                                    .map(|error| notice_body(error.as_str()))
                                    .collect::<Vec<_>>(),
                            )
                            .spacing(space::S),
                            360.0,
                        ));
                    }
                    let change =
                        |button: button::Button<'static, Message>| -> Element<'static, Message> {
                            button
                                .id(widget::Id::new("dialog.browser-import.choose"))
                                .on_press(message(Action::Choose))
                                .into()
                        };
                    if outcome.chosen && !outcome.again {
                        // The same sites would fail the same way.
                        dialog_ui::closing_actions(
                            None,
                            [
                                change(button::secondary("Change sites")),
                                button::primary("Close")
                                    .id(widget::Id::new("dialog.browser-import.cancel"))
                                    .on_press(message(Action::Cancel))
                                    .into(),
                            ],
                        )
                    } else if outcome.chosen {
                        dialog_ui::confirmation_actions_beside(
                            Some(change(button::quiet("Change sites").outdent())),
                            back("Close", Action::Cancel),
                            button::primary(CommonAction::TryAgain.label())
                                .id(widget::Id::new("dialog.browser-import.import"))
                                .on_press(message(Action::Import)),
                        )
                    } else if !outcome.imported && outcome.again {
                        dialog_ui::confirmation_actions(
                            back("Close", Action::Cancel),
                            scan(button::primary(CommonAction::TryAgain.label())),
                        )
                    } else {
                        // A whole import leaves nothing to do again.
                        let again = outcome
                            .again
                            .then(|| scan(button::secondary("Import again")).into());
                        dialog_ui::closing_actions(
                            None,
                            again
                                .into_iter()
                                .chain([button::primary(if outcome.imported {
                                    "Done"
                                } else {
                                    "Close"
                                })
                                .id(widget::Id::new("dialog.browser-import.cancel"))
                                .on_press(message(Action::Cancel))
                                .into()]),
                        )
                    }
                }
                Phase::Closed => return None,
            }
        };
        // Long site lists and error reports scroll; the actions that finish,
        // retry or cancel the import stay in reach at any size and scale.
        Some(dialog_ui::overlay(
            dialog_ui::scrolling_surface_with_actions(
                widget::column::with_children(content).spacing(space::M),
                actions,
                620.0,
                760.0,
            ),
            Some(message(state.escape_action())),
            1.0,
        ))
    }
}
