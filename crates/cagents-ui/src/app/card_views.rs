//! Card surface and pull-request pane view builders on [`Cagents`].

use super::*;

impl Cagents {
    /// The pull request card: the project's open pull requests, or the
    /// review of the chosen one, beside the file the review selected.
    pub(super) fn pull_request_card_view<'a>(
        &'a self,
        id: CardId,
        pane: &'a PullRequestPane,
    ) -> Element<'a, Message> {
        if let Some(branch) = &pane.branch {
            let visit = branch.visit();
            return self
                .candidates_ui
                .view_branch(branch, self.modal_is_open(), &self.daemon_health_ui.health)
                .map(move |action| Message::BranchPage(visit, action));
        }
        self.pull_request_card_layout(id, pane, self.pull_request_card_width(id))
    }

    /// The pull request card's width. The strip already tracks the rendered
    /// width, including animations; Responsive would hide the review and its
    /// controls from AccessKit.
    pub(super) fn pull_request_card_width(&self, id: CardId) -> f32 {
        self.presented_pane_width(id)
    }

    /// Whether the pull request card shows the list of its files beside the
    /// one that is open: the person's choice, or else whether the card is wide
    /// enough for both.
    pub(super) fn pull_request_side_shown(&self, id: CardId, pane: &PullRequestPane) -> bool {
        !review_files_collapsed(pane, self.pull_request_card_width(id))
    }

    /// Whether the pull request card shows its review's header, in which the
    /// review asks its questions and from which its popover hangs: always,
    /// unless a branch is in its place.
    pub(super) fn review_summary_shown(&self, pane: &PullRequestPane) -> bool {
        pane.branch.is_none()
    }

    /// A pull request pane, which shows one thing at a time over its whole
    /// width: what it lists, an issue, or a pull request, whose header stays
    /// over its pages and its files.
    pub(super) fn pull_request_card_layout<'a>(
        &'a self,
        id: CardId,
        pane: &'a PullRequestPane,
        width: f32,
    ) -> Element<'a, Message> {
        let modal_open = self.modal_is_open();
        let review = &pane.review;
        let in_review = move |action| Message::PullRequestReview { card: id, action };
        if !review.is_open() {
            if let Some(page) = review.issue_page(width, modal_open) {
                return page.map(in_review);
            }
            return review.browser_across(width, modal_open).map(in_review);
        }
        let preparing = self.preparing_pr_checkouts.contains_key(&id);
        let over = widget::column::with_capacity(3)
            .push(review.page_header(width, modal_open, preparing))
            .push(design::horizontal_rule())
            .push(review.notice(modal_open));
        let over = Element::from(over).map(in_review);
        let page: Element<'a, Message> = if let Some(opening) = review.opening_page() {
            opening.map(in_review)
        } else if review.shows_description() {
            let answering = self.answering(pane);
            Element::from(
                widget::column::with_capacity(2)
                    .push(
                        widget::container(review.description_page(width, answering))
                            .height(Length::Fill),
                    )
                    .push_maybe(
                        review.left_draft_notice(modal_open, review.draft_room(&pane.runtime)),
                    ),
            )
            .map(in_review)
        } else {
            self.pull_request_file_page(id, pane, width)
        };
        widget::column::with_capacity(2)
            .push(over)
            .push(widget::container(page).height(Length::Fill))
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    /// The file open in a review, with the list of all of them beside it.
    fn pull_request_file_page<'a>(
        &'a self,
        id: CardId,
        pane: &'a PullRequestPane,
        width: f32,
    ) -> Element<'a, Message> {
        let collapsed = review_files_collapsed(pane, width);
        let max_width = (width - 320.0).clamp(120.0, 600.0);
        let panel_width = pane.file_panel_width.clamp(120.0, max_width);
        let modal_open = self.modal_is_open();
        let review = &pane.review;
        let in_review = move |action| Message::PullRequestReview { card: id, action };
        let chords =
            crate::shortcut_hints::EditorChords::workspace(&self.settings.keyboard_shortcuts);
        let toggle = crate::ui_controls::icon_button(
            Icon::Sidebar,
            if collapsed {
                "Show review files"
            } else {
                "Hide review files"
            },
        )
        .selected(!collapsed)
        .on_press_maybe((!modal_open).then_some(Message::ReviewFilePanelToggle {
            card: id,
            collapsed: !collapsed,
        }));
        let mut controls = Vec::with_capacity(2);
        controls.extend(
            review
                .file_comment_control(modal_open, pane.runtime.can_show_file_discussion())
                .map(|comment| comment.map(in_review)),
        );
        controls.push(toggle.into());
        let mut main = widget::column::with_capacity(4);
        // A file still to be opened has no toolbar of its own yet.
        let controls = crate::ui_controls::toolbar_actions(controls);
        let (trailing, alone) = if pane.runtime.selected_path().is_some() {
            (Some(controls), None)
        } else {
            (None, Some(controls))
        };
        if let Some(controls) = alone {
            main = main
                .push(
                    widget::container(controls)
                        .height(Length::Fixed(design::HEADER_CONTENT_HEIGHT))
                        .padding([0.0, space::M])
                        .align_x(Alignment::End)
                        .align_y(Alignment::Center)
                        .width(Length::Fill),
                )
                .push(design::horizontal_rule());
        }
        if let Some(toolbar) = repository_widget::selected_file_chrome_mapped_with(
            id,
            &pane.runtime,
            trailing,
            &chords,
            self.tab_focus(),
            pane.runtime
                .shows_diff()
                .then(|| repository_widget::DiffReview {
                    files: [false, true]
                        .map(|forward| review.goes_past_changes(&pane.runtime, forward)),
                    ..Default::default()
                }),
            Message::Repository,
        ) {
            main = main.push(toolbar).push(design::horizontal_rule());
        }
        main = main.push(
            widget::container(
                repository_widget::view_with_review(
                    id,
                    &pane.runtime,
                    Some(review),
                    self.tab_focus(),
                )
                .map(move |action| match action {
                    repository_widget::DiffViewAction::Repository(action) => {
                        Message::Repository(*action)
                    }
                    repository_widget::DiffViewAction::Review(action) => in_review(action),
                }),
            )
            .height(Length::Fill),
        );
        if collapsed {
            main = main.push_maybe(
                review
                    .left_draft_notice(modal_open, review.draft_room(&pane.runtime))
                    .map(|left| left.map(in_review)),
            );
        }
        let main = main.width(Length::Fill).height(Length::Fill);
        let beside = (!collapsed).then(|| {
            widget::container(
                review
                    .file_list(modal_open, review.draft_room(&pane.runtime), &chords)
                    .map(in_review),
            )
            .width(Length::Fixed(panel_width))
            .height(Length::Fill)
        });
        let splitter = (!collapsed).then(|| {
            crate::splitter::Splitter::new(
                widget::Id::new(format!("review.files.resize.{id}")),
                "Review file panel width",
                panel_width,
                120.0,
                max_width,
                crate::splitter::Edge::Trailing,
                modal_open,
                move |width| Message::ReviewFilePanelResize { card: id, width },
                || Message::ReviewFilePanelResizeFinished,
            )
        });
        widget::row::with_capacity(3)
            .push_maybe(beside)
            .push_maybe(splitter)
            .push(main)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    pub(super) fn card_trace_label(&self, id: CardId) -> &'static str {
        match self.cards.get(&id) {
            None => "pane absent",
            Some(CardRuntime::Loading) => "pane loading",
            Some(CardRuntime::Failed(_)) => "pane failed",
            Some(CardRuntime::Completed) => "pane completed",
            Some(CardRuntime::Terminal(_)) => "pane terminal",
            Some(CardRuntime::Chat(_)) => "pane chat",
            #[cfg(target_os = "linux")]
            Some(CardRuntime::Browser(_)) => "pane browser",
            Some(CardRuntime::Repository(_)) => "pane repository",
            Some(CardRuntime::PullRequests(_)) => "pane pull requests",
            Some(CardRuntime::Settings) => "pane settings",
            Some(CardRuntime::Accounts) => "pane accounts",
            Some(CardRuntime::Automations) => "pane automations",
            Some(CardRuntime::Work) => "pane work",
        }
    }

    #[cfg(test)]
    pub(super) fn workspace_card_view(
        &self,
        id: CardId,
        focused: bool,
        splitter: bool,
    ) -> workspace_widget::CardElement<'_, Message> {
        let env = self.global_pane_env(splitter);
        self.workspace_card_element(id, focused, &env)
    }

    pub(super) fn terminal_content_view(
        &self,
        id: CardId,
        handle: &TerminalSurface,
        card: Option<&CardState>,
        chrome: Option<&CardChrome>,
        card_focused: bool,
    ) -> Element<'static, Message> {
        let env = self.global_pane_env(false);
        let props = self.terminal_content_props(id, handle, card, chrome, card_focused);
        pane_retention::build_terminal_content(&props, &env)
    }

    pub(super) fn terminal_footer_view(
        &self,
        id: CardId,
        closing_terminal: bool,
        pane_offers_actions: bool,
    ) -> Option<Element<'static, Message>> {
        self.terminal_footer_props(id, closing_terminal, pane_offers_actions)
            .map(|props| pane_retention::build_terminal_footer(id, &props))
    }

    pub(super) fn wrap_card_chrome<'a>(
        &self,
        id: CardId,
        card: Option<&CardState>,
        chrome: Option<&CardChrome>,
        focused: bool,
        show_resize_splitter: bool,
        surface: Element<'a, Message>,
    ) -> Element<'a, Message> {
        let default_splitter_width = pane_retention::FloatBits(
            self.settings.default_column_fraction * self.workspace.viewport_width(),
        );
        let props = self.card_chrome_props(
            id,
            card,
            chrome,
            focused,
            show_resize_splitter,
            default_splitter_width,
        );
        pane_retention::wrap_card_chrome_view(id, &props, surface)
    }

    /// What an editor pane shows below its toolbar: the file, or that there is
    /// none.
    pub(super) fn repository_body<'a>(
        &'a self,
        id: CardId,
        runtime: &'a repository_widget::RepositoryRuntime,
    ) -> Element<'a, Message> {
        // A file stays put under an inspector drawn over it. With none open,
        // what the pane says instead is centred beside it.
        let covered = if runtime.selected_path().is_none() {
            self.pane_inspector_cover(id)
        } else {
            Some(0.0)
        };
        let body: Element<'a, Message> = match covered {
            Some(_) => repository_widget::view_with_tab_focus(id, runtime, self.tab_focus())
                .map(Message::Repository),
            None => iced::widget::Space::new().into(),
        };
        widget::container(body)
            .padding(Padding::ZERO.right(covered.unwrap_or_default()))
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    pub(super) fn card_view<'a>(
        &'a self,
        id: CardId,
        focused: bool,
        show_resize_splitter: bool,
    ) -> Element<'a, Message> {
        let card = self.card_state(id);
        let labels = self.card_labels(card.map(|card| &card.kind));
        // `sync_chrome` keeps an entry for every durable card the strip can
        // show; a miss can only be a card that is not durable, which renders
        // degenerate chrome.
        let chrome = self.card_chrome.get(&id);
        #[cfg(target_os = "linux")]
        let browser_runtime = match self.cards.get(&id) {
            Some(CardRuntime::Browser(browser)) => Some(browser),
            _ => None,
        };
        let browser_session = card.and_then(|card| match &card.kind {
            #[cfg(target_os = "linux")]
            CardKind::Browser(session) => Some(self.browser_own_session(id).unwrap_or(session)),
            #[cfg(not(target_os = "linux"))]
            CardKind::Browser(session) => Some(session),
            _ => None,
        });

        // A pane whose content starts with a toolbar keeps the closed
        // inspector's toggle at the toolbar's end rather than over its
        // controls.
        // A pane with no inspector here, such as an application page, has
        // no toggle either.
        let slot_corner = self
            .is_workspace_slot(id)
            .then(|| self.slot_corner_props(id));
        let inspector = card.is_some() && self.pane_has_inspector(id);
        let inspector_closed = inspector && self.pane_shows_inspector_toggle(id);
        let toolbar_toggle = || inspector_closed.then(|| self.pane_inspector_toggle(id, false));
        let toolbar_hosts_toggle = browser_session.is_some()
            || matches!(
                self.cards.get(&id),
                Some(CardRuntime::Repository(runtime)) if runtime.selected_path().is_some()
            );
        // A page still showing keeps its controls should the integrated
        // browser become unavailable behind it.
        #[cfg(target_os = "linux")]
        let browser_external_only = browser_runtime.is_none() && self.browser_is_external_only();
        let browser_toolbar: Option<Element<'a, Message>> = browser_session.map(|session| {
            #[cfg(target_os = "linux")]
            if !browser_external_only {
                let browser_loading = browser_runtime.is_some_and(|browser| {
                    browser.lifecycle == BrowserLifecycle::Restoring || browser.load_state.is_some()
                });
                let address = browser_runtime
                    .map(|browser| {
                        browser
                            .address
                            .editable_str(browser.typing == Some(ChromeControl::Address))
                    })
                    .or_else(|| chrome.map(|chrome| chrome.caption.as_str()))
                    .unwrap_or(SanitizedLocation::INVALID);
                let active = browser_runtime.is_some();
                let can_go_back = active && session.history_index > 0;
                let can_go_forward =
                    active && session.history_index.saturating_add(1) < session.history.len();
                let mut address_input = crate::ui_controls::field::text("URL", address)
                    .private()
                    .id(chrome.map_or_else(
                        || card_control_id(id, "browser.address"),
                        |chrome| chrome.browser_address_id.clone(),
                    ))
                    .width(Length::Fill);
                if active {
                    address_input = address_input
                        .on_input(move |value| Message::BrowserAddressChanged { card: id, value })
                        .on_submit(move |_| Message::BrowserNavigate(id));
                }
                let agent_indicator = self.browser_agent_indicator(id, session.id);
                let agent_page = agent_indicator.is_some();
                let toolbar = widget::container(
                    widget::row::with_children(
                        vec![
                            Element::from(
                                crate::ui_controls::icon_button(Icon::ChevronLeft, "Back")
                                    .chord(Some(BROWSER_BACK_CHORD))
                                    .tip_above()
                                    .id(chrome.map_or_else(
                                        || card_control_id(id, "browser.back"),
                                        |chrome| chrome.browser_back_id.clone(),
                                    ))
                                    .on_press_maybe(
                                        can_go_back.then_some(Message::BrowserBack(id)),
                                    ),
                            ),
                            crate::ui_controls::icon_button(Icon::ChevronRight, "Forward")
                                .chord(Some(BROWSER_FORWARD_CHORD))
                                .tip_above()
                                .id(chrome.map_or_else(
                                    || card_control_id(id, "browser.forward"),
                                    |chrome| chrome.browser_forward_id.clone(),
                                ))
                                .on_press_maybe(
                                    can_go_forward.then_some(Message::BrowserForward(id)),
                                )
                                .into(),
                            if browser_loading {
                                crate::ui_controls::icon_button(Icon::Cancel, "Stop")
                            } else {
                                crate::ui_controls::icon_button(Icon::Refresh, "Reload")
                                    .chord(Some(browser_reload_chord()))
                            }
                            .tip_above()
                            .id(chrome.map_or_else(
                                || card_control_id(id, "browser.reload"),
                                |chrome| chrome.browser_reload_id.clone(),
                            ))
                            .on_press_maybe(active.then_some(if browser_loading {
                                Message::BrowserStop(id)
                            } else {
                                Message::BrowserReload(id)
                            }))
                            .into(),
                            if let Some(slot) = slot_corner.as_ref() {
                                let fade = crate::ui_controls::Fade::new();
                                pane_inspector::pane_corner_actions(
                                    id,
                                    address_input.into(),
                                    Some(slot),
                                    None,
                                    fade,
                                    self.modal_is_open(),
                                    Padding::ZERO.right(space::XXS),
                                    BROWSER_TOOLBAR_HEIGHT,
                                    true,
                                    true,
                                )
                            } else {
                                address_input.into()
                            },
                        ]
                        .into_iter()
                        .chain(
                            browser_runtime
                                .filter(|browser| browser.unverified)
                                .map(|_| browser_view::unverified_mark()),
                        )
                        .chain(
                            browser_runtime
                                .filter(|browser| browser.document.is_none())
                                .and_then(|browser| browser_view::zoom_reset(id, browser.zoom)),
                        )
                        .chain(agent_indicator)
                        .chain([crate::ui_controls::icon_button(
                            Icon::Open,
                            // An agent's page leaves its own profile for the
                            // person's browser, where the person's sign-ins are.
                            if agent_page {
                                "Open in system browser, with your sign-ins"
                            } else {
                                "Open in system browser"
                            },
                        )
                        .name("Open in system browser")
                        .tip_above()
                        .id(card_control_id(id, "browser.system"))
                        .on_press(Message::OpenBrowserInSystem(id))
                        .into()])
                        .chain(toolbar_toggle())
                        .collect::<Vec<_>>(),
                    )
                    .align_y(Alignment::Center)
                    .spacing(space::XS)
                    .width(Length::Fill),
                )
                .height(Length::Fixed(BROWSER_TOOLBAR_HEIGHT))
                .align_y(Alignment::Center)
                .padding([0.0, space::S])
                .class(cosmic::theme::Container::Background);
                let browser_loading = match self.cards.get(&id) {
                    Some(CardRuntime::Browser(browser)) => {
                        browser.lifecycle == BrowserLifecycle::Restoring
                            || browser.load_state.is_some()
                    }
                    Some(CardRuntime::Loading) | None => true,
                    _ => false,
                };
                let mut toolbar = vec![toolbar.into(), crate::design::horizontal_rule()];
                if let Some(find) = browser_runtime.and_then(|browser| browser.find.as_ref()) {
                    toolbar.push(browser_view::find_bar(id, find));
                    toolbar.push(crate::design::horizontal_rule());
                }
                if browser_runtime.is_some_and(|browser| browser.waiting) {
                    toolbar.push(browser_view::waiting_notice());
                    toolbar.push(crate::design::horizontal_rule());
                }
                if browser_runtime.is_some_and(|browser| browser.elsewhere) {
                    toolbar.push(browser_view::elsewhere_notice(id));
                    toolbar.push(crate::design::horizontal_rule());
                }
                // What the page waits on comes first.
                if browser_runtime
                    .is_some_and(|browser| browser.cut_off && browser.dialog.is_none())
                {
                    toolbar.push(browser_view::cut_off_notice(id));
                    toolbar.push(crate::design::horizontal_rule());
                }
                // Its tips open over the page, which draws over what the window
                // draws.
                let mut rows: Vec<Element<'a, Message>> = vec![self.chrome_tips(
                    chrome_tip::TipSource::Toolbar(id),
                    browser_view::reports_typing(
                        id,
                        browser_runtime.map(|browser| &**browser),
                        widget::column::with_children(toolbar).into(),
                    ),
                )];
                rows.extend(self.browser_agent_notices(id, session.id));
                rows.extend(self.browser_clipboard_question(id));
                rows.extend(self.browser_dialog(id));
                if browser_runtime.is_some_and(|browser| browser.address_error) {
                    rows.push(
                        widget::container(
                            crate::design::caption("Invalid URL — edit the address and try again.")
                                .class(cosmic::theme::Text::Custom(
                                    crate::design::destructive_text,
                                )),
                        )
                        .id(card_control_id(id, "browser.address-error"))
                        .width(Length::Fill)
                        .padding([space::XS, space::S])
                        .class(cosmic::theme::Container::Background)
                        .into(),
                    );
                    rows.push(crate::design::horizontal_rule());
                }
                rows.push(crate::ui_controls::indeterminate_progress_bar(
                    browser_loading,
                    BROWSER_PROGRESS_HEIGHT,
                ));
                return widget::column::with_children(rows).into();
            }
            let agent_indicator = self.browser_agent_indicator(id, session.id);
            let address = chrome
                .map(|chrome| chrome.caption.as_str())
                .unwrap_or(SanitizedLocation::INVALID);
            let address = crate::ui_controls::field::text("Saved URL", address)
                .private()
                .id(chrome.map_or_else(
                    || card_control_id(id, "browser.address"),
                    |chrome| chrome.browser_address_id.clone(),
                ))
                .width(Length::Fill);
            let address_control: Element<'a, Message> = if let Some(slot) = slot_corner.as_ref() {
                let fade = crate::ui_controls::Fade::new();
                pane_inspector::pane_corner_actions(
                    id,
                    address.into(),
                    Some(slot),
                    None,
                    fade,
                    self.modal_is_open(),
                    Padding::ZERO.right(space::XXS),
                    BROWSER_TOOLBAR_HEIGHT,
                    true,
                    true,
                )
            } else {
                address.into()
            };
            // Keep at most one solid-accent primary action per pane when the
            // failure surface below already leads with "Open in system browser".
            let body_leads_system_browser =
                matches!(self.cards.get(&id), Some(CardRuntime::Failed(_)))
                    && self.failed_pane_lead(id) == FailedPaneLead::SystemBrowser;
            let system_button = if body_leads_system_browser {
                crate::ui_controls::button::secondary("Open in system browser")
            } else {
                crate::ui_controls::button::primary("Open in system browser")
            };
            let toolbar = widget::container(
                widget::row::with_children(
                    vec![address_control]
                        .into_iter()
                        .chain(agent_indicator)
                        .chain([system_button
                            .id(card_control_id(id, "browser.system"))
                            .on_press(Message::OpenBrowserInSystem(id))
                            .into()])
                        .chain(toolbar_toggle())
                        .collect::<Vec<_>>(),
                )
                .align_y(Alignment::Center)
                .spacing(space::XS)
                .width(Length::Fill),
            )
            .height(Length::Fixed(BROWSER_TOOLBAR_HEIGHT))
            .align_y(Alignment::Center)
            .padding([0.0, space::S])
            .class(cosmic::theme::Container::Background);
            widget::column::with_children(vec![toolbar.into(), crate::design::horizontal_rule()])
                .into()
        });

        let card_focused = self.pane_takes_keys(id, focused);

        let retry_label = super::card_chrome::retry_label(browser_session.is_some());
        // A chat the workspace blocks has its own details to copy.
        let terminal_diagnostics = self.blocked_details_source(id).is_none()
            && (matches!(
                self.cards.get(&id),
                Some(CardRuntime::Failed(terminal_failure::Failure::Terminal(_)))
            ) || self.terminal_creation_failed(id));
        let waiting_for_chat_start = self.failed_card_retry_waits_for_workspace(id);
        let fresh_waits_for_registry = matches!(self.cards.get(&id), Some(CardRuntime::Failed(_)))
            && self.fresh_conversation_waits_for_registry(id)
            && self.chat_offers_fresh_conversation(id);
        let content: Element<'a, Message> = if let Some(view) = self.saved_terminal_view(id) {
            view
        } else {
            match self.cards.get(&id) {
            Some(CardRuntime::Chat(_)) => self.chat_view(id).map(move |message| match message {
                Message::ChatUi(chat_ui::Action::OpenUrl(uri)) => {
                    Message::OpenDocumentLink(id, uri)
                }
                message => message,
            }),
            Some(CardRuntime::Terminal(handle)) => {
                self.terminal_content_view(id, handle, card, chrome, card_focused)
            }
            #[cfg(target_os = "linux")]
            // The page's native surface draws over the application, so an
            // inspector covering a narrow pane's content hides it.
            Some(CardRuntime::Browser(browser)) => {
                let page: Element<'_, Message> = BrowserWidget::new(&browser.handle)
                // A document shown in the page's place covers it, so the
                // page's native surface must not draw over the document.
                .obscured(self.pane_page_covered(id) || browser.document.is_some())
                // A popup drawn above the page as a surface of its own
                // leaves it in view, but its keys and presses aren't the
                // page's meanwhile.
                .inert(self.pane_content_inputs_blocked(id) || self.browser_input_waits_for_workspace(id))
                .on_shortcut(move |event| browser_shortcut(id, &event))
                // Keys on a control of the toolbar or find bar aren't the
                // page's, but the pane's shortcuts, such as reload, still
                // answer there. A page that waits on a dialog takes none
                // either.
                .model_focused(
                    card_focused && browser.typing.is_none() && browser.dialog.is_none(),
                )
                .shortcuts_focused(card_focused)
                .on_focus(Message::PaneWidgetFocused(id))
                // An agent reads its page, so the person's files stay out
                // of it. A page that waits on a dialog takes none either.
                .takes_files(
                    (self.card_browser_agent(id).is_none() && browser.dialog.is_none())
                        .then_some(("browser", id)),
                )
                // A press where a page would be that is in another window
                // isn't one in it.
                .on_direct_input(
                    self.browser_take_over_on_input(id)
                        .filter(|_| !browser.elsewhere),
                )
                .holds_input(self.browser_holds_input(id))
                .scale_factor(effective_surface_scale(
                    self.window_geometry.scale_factor,
                    self.settings.ui_scale,
                ))
                .ui_scale(self.settings.ui_scale)
                .virtual_offset(self.workspace.camera().offset())
                .corners(self.page_corner_style(focused))
                .input_method(browser.ime.clone())
                .cursor(browser.cursor)
                .on_error(move |error| Message::BrowserError {
                    card: id,
                    message: error.to_string(),
                })
                .into();
                // The page's context menu is a popup of its own; a press in
                // the window closes it, and only closes it on the page.
                let page = crate::ui_controls::menu_anchor(page, self.browser_menu_close(id));
                match &browser.document {
                    Some(document) => iced::widget::stack![
                        page,
                        self.browser_document_view(id, document)
                    ]
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into(),
                    None => page,
                }
            }
            Some(CardRuntime::Repository(runtime)) => self.repository_body(id, runtime),
            Some(CardRuntime::PullRequests(pane)) => self.pull_request_card_view(id, pane),
            Some(CardRuntime::Settings) => self.settings_pane(),
            Some(CardRuntime::Accounts) => self.accounts_pane(),
            Some(CardRuntime::Automations) if self.automation_ui.shows_commands() => {
                self.command_pane_view()
            }
            Some(CardRuntime::Automations) => self.automation_ui.view().map(Message::AutomationUi),
            Some(CardRuntime::Work) => self.page_with_box(
                &chat_ui::selection_box::Candidates,
                self.candidates_ui
                .view(
                    &self.work_ui,
                    crate::candidates_ui::Folders {
                        editors: &self.sidebar_model.external_editors,
                        device: self.sidebar_model.device.as_deref(),
                    },
                    self.modal_is_open(),
                    &self.daemon_health_ui.health,
                )
                .map(Message::CandidatesUi),
            ),
            Some(CardRuntime::Completed) => {
                self.ended_terminal_placeholder(id, self.ended_terminal(id))
            }
            #[cfg(target_os = "linux")]
            Some(CardRuntime::Loading) if self.browser_waits_for_daemon(id) => {
                self.browser_daemon_wait_placeholder(id)
            }
            // A fenced pane never attaches, so it must not look like it is
            // still starting, nor offer a retry that would use its stale
            // session, including after an earlier attachment failed.
            Some(CardRuntime::Loading | CardRuntime::Failed(_)) | None
                if self.shared_views.quarantined.contains(&id) =>
            {
                widget::container(
                    super::notices::pane_card(
                        widget::column::with_children(vec![
                            widget::row::with_children(vec![
                                Icon::Warning
                                    .handle()
                                    .icon()
                                    .size(design::STATUS_ICON_SIZE)
                                    .into(),
                                design::title(labels.unavailable).into(),
                            ])
                            .align_y(Alignment::Center)
                            .spacing(space::S)
                            .into(),
                            widget::selectable_text(shared_views::FENCED_PANE_EXPLANATION)
                                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                                .width(Length::Fill)
                                .into(),
                            // Closing is the way out: the pane's saved
                            // session can't be confirmed, so nothing retries it.
                            crate::ui_controls::button::primary("Close")
                                .id(card_control_id(id, "failed.close"))
                                .name(format!("Close {}", labels.type_label))
                                .on_press(Message::CloseCard(id))
                                .into(),
                        ])
                        .spacing(space::L),
                        super::notices::FAILED_SURFACE_MAX_WIDTH,
                    ),
                )
                .center(Length::Fill)
                .into()
            }
            Some(CardRuntime::Failed(_)) if self.unnamed_agent(id).is_some() => self
                .unnamed_agent_view(id)
                .expect("an unreachable agent's card has its own state"),
            // Retry could only fail the same way while nothing answers; the
            // window's banner says once what can't be reached.
            Some(CardRuntime::Failed(_)) if self.terminal_rejoin_state(id).is_some() => {
                let state = self.terminal_rejoin_state(id).expect("checked above");
                self.terminal_rejoin_view(id, state)
            }
            Some(CardRuntime::Failed(_)) if self.disconnected_console(id).is_some() => self
                .disconnected_console_view(id)
                .expect("a disconnected console's pane has its own state"),
            Some(CardRuntime::Failed(message)) => widget::container(
                super::notices::pane_card(
                    widget::column::with_children([
                        Some(widget::row::with_children(vec![
                            if self.update_restore_wait(id).is_some() {
                                // Under way, not failed: it reopens by itself.
                                crate::ui_controls::activity_spinner(
                                    f32::from(design::STATUS_ICON_SIZE),
                                    design::muted_icon_color,
                                )
                            } else {
                                Icon::Warning
                                    .handle()
                                    .icon()
                                    .size(design::STATUS_ICON_SIZE)
                                    .into()
                            },
                            design::title(if let Some((title, _)) = self.update_restore_wait(id) {
                                std::borrow::Cow::Borrowed(title)
                            } else if self.reopen_failed(id)
                                || self.missing_transcript_diagnostic(id).is_some()
                            {
                                std::borrow::Cow::Borrowed("Couldn't reopen this chat")
                            } else if self.terminal_creation_failed(id) {
                                terminal_failure::creation_title(None)
                            } else {
                                std::borrow::Cow::Borrowed(labels.unavailable)
                            })
                            .into(),
                        ])
                        .align_y(Alignment::Center)
                        .spacing(space::S)
                        .into()),
                        Some(widget::selectable_text(if browser_session.is_some() {
                            if let Some(reason) = self.browser_failure_reason(message) {
                                reason
                            } else if cfg!(target_os = "linux") {
                                std::borrow::Cow::Borrowed("The browser could not load. Try again or open it in your system browser.")
                            } else {
                                std::borrow::Cow::Borrowed("This build does not include the integrated browser. Open the saved page in your system browser.")
                            }
                        } else if let Some((_, sentence)) = self.update_restore_wait(id) {
                            std::borrow::Cow::Borrowed(sentence)
                        } else if let Some(sentence) = self.terminal_rejoin_found_no_daemon(id) {
                            std::borrow::Cow::Owned(sentence)
                        } else if let Some(headline) = self.blocked_failure_headline(id) {
                            headline
                        } else if self.chat_capacity_guidance(id).is_some()
                            || crate::chat::failure::missing_claude_transcript_details(message.message()).is_some()
                        {
                            crate::chat::failure::headline(message.message())
                        } else { std::borrow::Cow::Borrowed(message.message()) })
                            // Without Copy details below, Tab stops on it.
                            .focus_stop(
                                self.blocked_details_source(id).is_none()
                                    && !matches!(message, terminal_failure::Failure::Terminal(_))
                                    && !self.terminal_creation_failed(id),
                            )
                            .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                            .width(Length::Fill)
                            .into()),
                        if self.blocked_details_source(id).is_some() {
                            Some(self.chat_start_diagnostics(id))
                        } else if matches!(message, terminal_failure::Failure::Terminal(_)) {
                            self.terminal_diagnostic_summary(id)
                        } else {
                            None
                        },
                        terminal_diagnostics
                            .then(|| self.transcript_device_notice(id))
                            .flatten()
                            .map(|reason| design::caption(reason).into()),
                        self.account_recovery_controls(id),
                        (waiting_for_chat_start || fresh_waits_for_registry)
                            .then(|| chat_ui::WAITING_FOR_WORKSPACE.to_owned())
                            .or_else(|| self.blocked_failure_guidance(id))
                            .filter(|guidance| !guidance.is_empty())
                            .or_else(|| self.chat_capacity_guidance(id).map(str::to_owned))
                            .or_else(|| message.creation_guidance().map(str::to_owned))
                            .map(|guidance| design::caption(guidance)
                                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                                .into()),
                        Some(widget::row::with_children({
                            let lead = self.failed_pane_lead(id);
                            let mut controls = if lead == FailedPaneLead::Nothing {
                                // The recovery guidance above says why the
                                // pane cannot retry now.
                                Vec::new()
                            } else if lead == FailedPaneLead::SystemBrowser {
                                // The page can still be read: the system
                                // browser is the way to it, and a check that
                                // may succeed again can be retried.
                                let mut controls = vec![
                                    crate::ui_controls::button::primary("Open in system browser")
                                        .id(card_control_id(id, "retry"))
                                        .name("Open this page in your system browser")
                                        .on_press(Message::OpenBrowserInSystem(id))
                                        .into(),
                                ];
                                if self
                                    .browser_unavailable_reason()
                                    .is_none_or(crate::capability::BrowserUnavailable::is_recoverable)
                                {
                                    controls.push(
                                        crate::ui_controls::button::secondary("Retry")
                                            .id(card_control_id(id, "browser.recheck"))
                                            .name("Retry the integrated browser")
                                            .on_press_maybe(
                                                (!self.terminal_close_in_progress(id))
                                                    .then_some(Message::RetryCard(id)),
                                            )
                                            .into(),
                                    );
                                }
                                controls
                            } else if lead == FailedPaneLead::ReopenProject {
                                let reopening = self
                                    .closed_terminal_agent_project(id)
                                    .is_some_and(|(repo, _)| self.agent_project_reopening(&repo));
                                vec![
                                    crate::ui_controls::button::primary("Reopen project")
                                        .id(card_control_id(id, "failure.reopen_project"))
                                        .on_press_maybe(
                                            (!reopening && !self.terminal_close_in_progress(id))
                                                .then_some(Message::TerminalFailure(
                                                    terminal_failure::Action::ReopenProject(id),
                                                )),
                                        )
                                        .into(),
                                ]
                            } else if lead == FailedPaneLead::NewTerminal { vec![
                                self.failed_pane_new_terminal(id),
                                // Disabled rather than hidden, so the pane
                                // still says why Retry can't help: the
                                // message above it, and its description.
                                crate::ui_controls::button::secondary(retry_label)
                                    .id(card_control_id(id, "retry"))
                                    .name(format!("{retry_label} {}", labels.type_label))
                                    .disabled_reason(
                                        self.terminal_retry_refusal(id)
                                            .unwrap_or(terminal_failure::RETRY_UNAVAILABLE),
                                    )
                                    .into(),
                            ] } else {
                                let mut controls = Vec::new();
                                if self.terminal_suggests_new_terminal(id) {
                                    controls.push(self.failed_pane_new_terminal(id));
                                }
                                controls.push((if self.terminal_retry_is_blocked(id) {
                                    crate::ui_controls::button::secondary(retry_label)
                                } else {
                                    crate::ui_controls::button::primary(retry_label)
                                })
                                    .id(card_control_id(id, "retry"))
                                    .name(format!("{retry_label} {}", labels.type_label))
                                    // Retry does nothing once Close owns the pane.
                                    .on_press_maybe(
                                        (!self.terminal_close_in_progress(id)).then_some(
                                            if cfg!(not(target_os = "linux"))
                                                && browser_session.is_some()
                                            {
                                                Message::OpenBrowserInSystem(id)
                                            } else {
                                                Message::RetryCard(id)
                                            },
                                        ),
                                    )
                                    .into());
                                controls
                            };
                            // A conversation no retry can reach still has one
                            // thing left to do with it, and the reader has to
                            // be the one who asks for it.
                            // Without Retry, the first remaining action is
                            // the card's primary one, as on a stopped pane.
                            let closing = self.terminal_close_in_progress(id);
                            // While waiting is the way back, no button is
                            // the next step: each one gives that way up.
                            let waits = self
                                .blocked_failure(id)
                                .is_some_and(|blocked| blocked.reopen.waits());
                            let button = |controls: &Vec<Element<'_, Message>>, label| {
                                if controls.is_empty() && !waits {
                                    crate::ui_controls::button::primary(label)
                                } else {
                                    crate::ui_controls::button::secondary(label)
                                }
                            };
                            let elsewhere =
                                self.card_elsewhere(id) || crate::device::selected().is_some();
                            if !waiting_for_chat_start && let Some(blocked) = self
                                .blocked_failure(id)
                                .filter(|blocked| blocked.reopen.reopens_from(elsewhere))
                            {
                                let label = blocked.reopen.reopen_label();
                                controls.push(
                                    button(&controls, label)
                                        .id(card_control_id(id, "chat.reopen"))
                                        .name(label)
                                        // Close owns the card until it settles.
                                        .on_press_maybe((!closing).then_some(Message::ChatUi(
                                            chat_ui::Action::ReopenStopped(id),
                                        )))
                                        .into(),
                                );
                            }
                            if !waiting_for_chat_start && self.chat_offers_fresh_conversation(id) {
                                controls.push(
                                    button(&controls, "Start a new chat")
                                        .id(card_control_id(id, "chat.fresh"))
                                        .name("Start a new chat")
                                        .on_press_maybe(
                                            (!closing && !fresh_waits_for_registry).then_some(
                                                Message::ChatUi(chat_ui::Action::StartFresh(id)),
                                            ),
                                        )
                                        .into(),
                                );
                            }
                            controls.push(
                                {
                                    let takes_press = self.close_control_enabled(id);
                                    button(&controls, "Close")
                                        .instead("Checking…", !takes_press)
                                        .id(card_control_id(id, "failed.close"))
                                        .name(format!("Close {}", labels.type_label))
                                        .on_press_maybe(takes_press.then_some(Message::CloseCard(id)))
                                        .into()
                                },
                            );
                            if terminal_diagnostics {
                                controls.push(self.terminal_diagnostic_controls(id));
                            }
                            controls
                        })
                        .spacing(space::S)
                        .align_y(Alignment::Center)
                        .wrap()
                        .into()),
                    ].into_iter().flatten())
                    .spacing(space::L),
                    super::notices::FAILED_SURFACE_MAX_WIDTH,
                ),
            )
            .center(Length::Fill)
            .into(),
            Some(CardRuntime::Loading) if self.terminal_retry_pending(id) => self
                .terminal_retry_view(id)
                .expect("retry presentation exists"),
            Some(CardRuntime::Loading)
                if self.startup_terminal_gave_up(id)
                    || self.restored_terminal_waiting_for_registry(id) =>
            {
                widget::container(
                    super::notices::pane_card(
                        widget::column::with_children(vec![
                            design::title(self.startup_gave_up_title(id)).into(),
                            design::caption(self.startup_gave_up_caption(id))
                            .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                            .into(),
                        ])
                        .spacing(space::M),
                        super::notices::STATUS_SURFACE_MAX_WIDTH,
                    ),
                )
                .center(Length::Fill)
                .padding(space::XL)
                .into()
            }
            Some(CardRuntime::Loading) | None => widget::container(
                super::notices::pane_card(
                    widget::column::with_children(vec![
                        crate::ui_controls::activity_spinner(24.0, design::accent_color),
                        design::title(labels.starting).into(),
                    ])
                    .push_maybe(self.waits_for_disk_space(id).then(|| {
                        design::caption(format!(
                            "{} This opens once there is space.",
                            Self::full_disk()
                        ))
                        .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                    }))
                    .align_x(Alignment::Center)
                    .spacing(space::M),
                    super::notices::STATUS_SURFACE_MAX_WIDTH,
                ),
            )
            .center(Length::Fill)
            .padding(space::XL)
            .into(),
        }
        };

        let mut rows: Vec<Element<'a, Message>> = Vec::with_capacity(3);
        // The PTY may report its final exit before the close receipt comes
        // back. Keep the closing card visually stable until the owner either
        // confirms removal or reports that it must stay open.
        let closing_terminal =
            self.terminal_close_state.closed_cards.contains(&id) || self.terminal_close_pending(id);
        if let Some(CardRuntime::Repository(runtime)) = self.cards.get(&id) {
            let page = runtime
                .selected_path()
                .and_then(Path::extension)
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| {
                    extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
                });
            let in_browser = page.then(|| {
                crate::ui_controls::icon_button(Icon::Browser, "Open in browser")
                    .on_press_maybe(
                        (!self.modal_is_open()).then_some(Message::OpenPageInBrowser(id)),
                    )
                    .into()
            });
            // Before the toggles, which stay put as the readout's width
            // changes.
            let trailing: Vec<Element<'a, Message>> = self
                .caret_readout(runtime)
                .into_iter()
                .chain(in_browser)
                .chain(toolbar_toggle())
                .collect();
            let trailing = (!trailing.is_empty()).then(|| {
                widget::row::with_children(trailing)
                    .spacing(space::XXS)
                    .align_y(Alignment::Center)
                    .into()
            });
            let chords =
                crate::shortcut_hints::EditorChords::workspace(&self.settings.keyboard_shortcuts);
            if let Some(toolbar) = repository_widget::selected_file_chrome_mapped_with(
                id,
                runtime,
                trailing,
                &chords,
                self.tab_focus(),
                runtime.shows_diff().then(|| self.diff_review(id, &chords)),
                Message::Repository,
            ) {
                rows.push(toolbar);
                rows.push(design::horizontal_rule());
            }
        }
        if let Some(toolbar) = browser_toolbar {
            rows.push(toolbar);
        }
        // For an open file in Repository, mount workspace slot actions on the
        // editor/diff body below `file_chrome` so hovering the toolbar never
        // covers Save, More file actions, Open in browser, or the inspector toggle.
        let file_toolbar_open = matches!(
            self.cards.get(&id),
            Some(CardRuntime::Repository(runtime)) if runtime.selected_path().is_some()
        );
        let content = if file_toolbar_open && let Some(slot) = slot_corner.as_ref() {
            let fade = crate::ui_controls::Fade::new();
            let right_offset = if self.pane_inspector_layout(id).is_none() {
                pane_inspector::CORNER_INSET
            } else {
                space::S
            };
            pane_inspector::pane_corner_actions(
                id,
                content,
                Some(slot),
                None,
                fade,
                self.modal_is_open(),
                Padding::ZERO
                    .top(pane_inspector::TOGGLE_INSET)
                    .right(right_offset),
                pane_inspector::CORNER_TRIGGER_BAND,
                false,
                false,
            )
        } else {
            content
        };
        rows.push(content);
        // A failed pane, or one a Retry is checking, shows its own Close,
        // next attempt and diagnostics, so its footer only says how the
        // process ended.
        let pane_offers_actions = self.terminal_retry_pending(id)
            || matches!(self.cards.get(&id), Some(CardRuntime::Failed(_)));
        if let Some(footer) = self.terminal_footer_view(id, closing_terminal, pane_offers_actions) {
            rows.push(footer);
        }
        let surface: Element<'a, Message> =
            widget::container(widget::column::with_children(rows).height(Length::Fill))
                .width(Length::Fill)
                .height(Length::Fill)
                .into();
        let surface = if let Some(session) = browser_session {
            browser_host::surface(
                id,
                &SanitizedLocation::from(&session.current_url),
                crate::capability::BrowserCapability::current(),
                self.browser_host_load(id),
                card_focused,
                self.browser_unavailable_reason(),
                widget::container(surface)
                    .padding(Padding::ZERO.right(self.browser_trailing_inset(id)))
                    .into(),
            )
        } else {
            surface
        };
        // Beside the browser's surface rather than inside it, so a native
        // page never draws over the inspector.
        let surface = if inspector {
            self.with_pane_inspector(id, surface, toolbar_hosts_toggle, slot_corner.as_ref())
        } else if !toolbar_hosts_toggle && let Some(slot) = slot_corner.as_ref() {
            let fade = crate::ui_controls::Fade::new();
            pane_inspector::pane_corner_actions(
                id,
                surface,
                Some(slot),
                None,
                fade,
                self.modal_is_open(),
                Padding::ZERO
                    .top(pane_inspector::TOGGLE_INSET)
                    .right(pane_inspector::CORNER_INSET),
                pane_inspector::CORNER_TRIGGER_BAND,
                false,
                false,
            )
        } else {
            surface
        };
        let surface = if self.slots_shown() {
            self.slot_frame(id, surface)
        } else {
            surface
        };
        self.wrap_card_chrome(id, card, chrome, focused, show_resize_splitter, surface)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod browser_toolbar_tests {
    use super::*;
    use crate::capability::{BrowserUnavailable, MissingWaylandProtocols};

    fn control_names_and_text(
        app: &Cagents,
        card: CardId,
    ) -> (Vec<(String, bool)>, Vec<String>, Option<iced::Rectangle>) {
        use cosmic::iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree},
        };
        struct Probe {
            texts: Vec<String>,
            error_bounds: Option<iced::Rectangle>,
            error_id: widget::Id,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
                self.texts.push(text.to_owned());
            }
            fn container(&mut self, id: Option<&widget::Id>, bounds: iced::Rectangle) {
                if id == Some(&self.error_id) {
                    self.error_bounds = Some(bounds);
                }
            }
        }

        let mut element = app.card_view(card, true, false);
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let size = iced::Size::new(900.0, 700.0);
        let nodes = super::super::tests::accessible_nodes(&mut element, &renderer, size);
        let buttons = nodes
            .iter()
            .map(|node| node.node())
            .filter(|node| node.role() == iced_accessibility::accesskit::Role::Button)
            .map(|node| {
                (
                    node.label().unwrap_or_default().to_owned(),
                    !node.is_disabled(),
                )
            })
            .collect();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, size),
        );
        let mut probe = Probe {
            texts: Vec::new(),
            error_bounds: None,
            error_id: card_control_id(card, "browser.address-error"),
        };
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut probe);
        (buttons, probe.texts, probe.error_bounds)
    }

    #[test]
    fn linux_unavailable_browser_shows_external_only_toolbar_and_preserves_saved_session() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let saved_url = Url::parse("https://example.test/docs").unwrap();
        drop(app.add_browser(saved_url.clone()));
        let card = app.durable.cards[0].id;
        let saved_before = app.durable.cards[0].kind.clone();

        let missing = MissingWaylandProtocols::from_advertised([]);
        drop(app.browser_factory_unavailable(BrowserUnavailable::MissingProtocols(missing)));
        drop(app.sync_chrome());

        let (buttons, _, _) = control_names_and_text(&app, card);
        assert!(
            buttons
                .iter()
                .any(|(label, enabled)| label == "Open in system browser" && *enabled),
            "unavailable Linux browser toolbar should offer Open in system browser: {buttons:?}"
        );
        for absent in ["Back", "Forward", "Reload", "Stop", "Import browser logins"] {
            assert!(
                !buttons.iter().any(|(label, _)| label == absent),
                "unavailable Linux browser toolbar must not show {absent}: {buttons:?}"
            );
        }
        assert_eq!(
            app.durable.cards[0].kind, saved_before,
            "saved browser descriptor must be preserved when integrated browser is unavailable"
        );
    }

    #[test]
    fn a_live_page_keeps_its_toolbar_when_the_browser_becomes_unavailable() {
        let (mut app, card) = super::super::tests::app_showing_a_page();
        let missing = MissingWaylandProtocols::from_advertised([]);
        drop(app.browser_factory_unavailable(BrowserUnavailable::MissingProtocols(missing)));
        assert!(app.browser_is_external_only());
        assert!(matches!(
            app.cards.get(&card),
            Some(CardRuntime::Browser(_))
        ));

        let (buttons, _, _) = control_names_and_text(&app, card);
        for kept in ["Back", "Forward", "Reload"] {
            assert!(
                buttons.iter().any(|(label, _)| label == kept),
                "a live page should keep {kept}: {buttons:?}"
            );
        }
    }

    #[test]
    fn live_browser_toolbar_omits_import_chrome_and_pads_invalid_url_error() {
        let (mut app, card) = super::super::tests::app_showing_a_page();
        if let Some(CardRuntime::Browser(browser)) = app.cards.get_mut(&card) {
            browser.address_error = true;
        }
        let (buttons, texts, error_bounds) = control_names_and_text(&app, card);
        assert!(
            !buttons
                .iter()
                .any(|(label, _)| label == "Import browser logins"),
            "permanent Import browser logins icon must not appear in live browser toolbar: {buttons:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text == "Invalid URL — edit the address and try again."),
            "invalid URL caption should be shown: {texts:?}"
        );
        let bounds = error_bounds.expect("invalid URL error container should be laid out");
        assert!(
            bounds.height >= space::XS * 2.0,
            "invalid URL error container should be padded: {bounds:?}"
        );
    }
}
