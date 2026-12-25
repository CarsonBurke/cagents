//! App-owned browser semantics. Native webpage pixels are not a DOM bridge.
use super::*;
use crate::capability::BrowserCapability;
use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Operation, Tree, tree},
};
use cosmic::iced::{Event, Rectangle, Size, Vector, mouse};
use iced_accessibility::{
    A11yNode, A11yTree,
    accesskit::{Node, Rect, Role},
};

/// `title`, as its page reported it, as a tab shows it: one line of bounded
/// length, without control or direction characters. `None` when nothing is
/// left to read.
#[cfg(target_os = "linux")]
pub(super) fn tab_title(title: &str) -> Option<String> {
    normalize_card_name(title).filter(|title| title.chars().any(char::is_alphanumeric))
}

impl Cagents {
    /// The title of the page in `card`, for its tab and nothing else: a page
    /// writes its own, which can hold anything from it, such as a message's
    /// subject or a token, so it is kept in the window's memory and every
    /// other place names the page by its site ([`presentation_title`]).
    /// `None` until the page reports one, and for a page that isn't known to
    /// be the person's own.
    #[cfg(target_os = "linux")]
    pub(super) fn page_title<'a>(&'a self, card: &'a CardState) -> Option<&'a str> {
        let CardKind::Browser(session) = &card.kind else {
            return None;
        };
        let Some(CardRuntime::Browser(browser)) = self.cards.get(&card.id) else {
            return None;
        };
        browser.title.as_deref().filter(|_| {
            self.given_pane_name(card.id).is_none()
                && self.browser_stand_in(card.id).is_none()
                && self.browser_pane_owner(card.id, session.id) == browser_agents::Owner::Person
        })
    }
}

pub(super) fn presentation_title<'a>(kind: &'a CardKind, title: &'a str) -> &'a str {
    match kind {
        CardKind::Browser(session) => session.site(),
        _ => title,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoadState {
    Loading,
    #[cfg(any(target_os = "linux", test))]
    Ready,
    Failed,
    Unavailable,
    #[cfg(any(target_os = "linux", test))]
    Suspended,
}
impl LoadState {
    fn label(self) -> &'static str {
        match self {
            Self::Loading => "Loading",
            #[cfg(any(target_os = "linux", test))]
            Self::Ready => "Ready",
            Self::Failed => "Failed",
            Self::Unavailable => "Unavailable",
            #[cfg(any(target_os = "linux", test))]
            Self::Suspended => "Suspended",
        }
    }
}

struct HostIdentity(widget::Id);

struct Host<'a, Message> {
    id: widget::Id,
    description: String,
    content: Element<'a, Message>,
}

pub(super) fn surface<'a, Message: 'a>(
    card: CardId,
    location: &SanitizedLocation,
    capability: BrowserCapability,
    load: LoadState,
    focused: bool,
    unavailable: Option<crate::capability::BrowserUnavailable>,
    content: Element<'a, Message>,
) -> Element<'a, Message> {
    Element::new(Host {
        id: card_control_id(card, "browser.host"),
        description: format!(
            "Browser. Location: {}. {}. {}. {}. {}Embedded webpage accessibility is unavailable. Use Open in system browser to access the webpage in your browser.",
            location.as_str(),
            match capability {
                BrowserCapability::Integrated => "Integrated browser",
                BrowserCapability::ExternalOnly => "System browser only",
            },
            load.label(),
            if focused { "Focused" } else { "Not focused" },
            unavailable
                .map(|reason| format!("{reason} "))
                .unwrap_or_default(),
        ),
        content,
    })
}

// This is a transparent semantic wrapper, with the child's exact layout. It
// neither owns keyboard focus nor receives native browser input independently.
impl<Message> Widget<Message, cosmic::Theme, cosmic::Renderer> for Host<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<HostIdentity>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(HostIdentity(self.id.clone()))
    }
    fn id(&self) -> Option<widget::Id> {
        Some(self.id.clone())
    }
    fn set_id(&mut self, id: widget::Id) {
        self.id = id;
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        let identity = tree.state.downcast_mut::<HostIdentity>();
        if !iced_accessibility::IdEq::eq(&identity.0, &self.id) {
            identity.0 = self.id.clone();
        }
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }
    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &cosmic::Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            layout,
            renderer,
            destinations,
        );
    }
    fn a11y_nodes(&self, layout: Layout<'_>, tree: &Tree, cursor: mouse::Cursor) -> A11yTree {
        let bounds = layout.bounds();
        let mut node = Node::new(Role::Group);
        node.set_label("Browser host");
        node.set_description(self.description.clone());
        node.set_bounds(Rect::new(
            f64::from(bounds.x),
            f64::from(bounds.y),
            f64::from(bounds.x + bounds.width),
            f64::from(bounds.y + bounds.height),
        ));
        let mut accessible = A11yTree::node_with_child_tree(
            A11yNode::new(node, tree.state.downcast_ref::<HostIdentity>().0.clone()),
            self.content.as_widget().a11y_nodes(
                layout.with_virtual_offset(cosmic::iced::Vector::ZERO),
                &tree.children[0],
                cursor,
            ),
        );
        // Native children use content coordinates. Translate the host and its
        // descendants together; nested scrollables retain their local offsets.
        let offset = layout.virtual_offset();
        let translate = |node: &mut A11yNode| {
            if let Some(bounds) = node.node().bounds() {
                node.node_mut().set_bounds(Rect::new(
                    bounds.x0 - f64::from(offset.x),
                    bounds.y0 - f64::from(offset.y),
                    bounds.x1 - f64::from(offset.x),
                    bounds.y1 - f64::from(offset.y),
                ));
            }
        };
        accessible.root_mut().iter_mut().for_each(translate);
        accessible.children_mut().iter_mut().for_each(translate);
        accessible
    }
}

impl Cagents {
    pub(super) fn browser_unavailable_reason(
        &self,
    ) -> Option<crate::capability::BrowserUnavailable> {
        #[cfg(target_os = "linux")]
        {
            self.browser_backend.unavailable()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    pub(super) fn browser_host_load(&self, card: CardId) -> LoadState {
        if BrowserCapability::current() == BrowserCapability::ExternalOnly {
            return LoadState::Unavailable;
        }
        if self.browser_unavailable_reason().is_some() {
            return LoadState::Unavailable;
        }
        match self.cards.get(&card) {
            Some(CardRuntime::Failed(_)) => LoadState::Failed,
            Some(CardRuntime::Loading) | None => LoadState::Loading,
            #[cfg(target_os = "linux")]
            Some(CardRuntime::Browser(browser)) => match browser.lifecycle {
                BrowserLifecycle::Restoring => LoadState::Loading,
                BrowserLifecycle::Hibernating | BrowserLifecycle::Hibernated => {
                    LoadState::Suspended
                }
                BrowserLifecycle::Closed => LoadState::Unavailable,
                _ if browser.load_state.is_some() => LoadState::Loading,
                _ => LoadState::Ready,
            },
            _ => LoadState::Unavailable,
        }
    }

    /// Resolve at activation, never from a URL captured by a retained widget.
    pub(super) fn browser_system_request(
        &self,
        card: CardId,
    ) -> Option<(crate::model::BrowserId, Url)> {
        let state = self
            .card_state(card)
            .filter(|state| state.existence.is_open())?;
        let CardKind::Browser(session) = &state.kind else {
            return None;
        };
        // What the pane shows, which a pane standing in runs apart.
        #[cfg(target_os = "linux")]
        let session = self.browser_stand_in(card).unwrap_or(session);
        Some((session.id, session.current_url.clone()))
    }
    pub(super) fn open_browser_in_system(&mut self, card: CardId) -> Task<Message> {
        let Some((browser, url)) = self.browser_system_request(card) else {
            return Task::none();
        };
        let Some(super::pane_startup::Carried { url, task, .. }) =
            self.carry_device_port(url, crate::device::loopback::open)
        else {
            return Task::none();
        };
        let opened = self.system_url_opener.open_item(url);
        let open = cosmic::task::future(async move {
            // The explicit action needs the complete navigation URL. Neither
            // the URL nor an opener's backend error enters a public property.
            Message::BrowserSystemOpened {
                card,
                browser,
                opened: opened.await.map_err(drop),
            }
        });
        Task::batch([task, open])
    }
    pub(super) fn browser_system_opened(
        &mut self,
        card: CardId,
        browser: crate::model::BrowserId,
        opened: Result<file_manager::Opened, ()>,
    ) {
        if self
            .browser_system_request(card)
            .is_none_or(|(current, _)| current != browser)
        {
            return;
        }
        self.status = Some(match opened {
            Ok(file_manager::Opened::WithApplication) => {
                TransientNotice::success(Raised::Asked, "Opened in the system browser")
            }
            Ok(file_manager::Opened::ShownInFolder(held)) => {
                TransientNotice::warning(Raised::Asked, held.notice("This file"))
            }
            // The person closed the desktop's chooser: nothing to report.
            Ok(file_manager::Opened::Dismissed) => return,
            Err(()) => {
                TransientNotice::error(Raised::Asked, "Could not open in the system browser")
            }
        });
    }
}

/// The root of the installation `host` belongs to, which the AppImage and
/// install.sh lay out as `PREFIX/versions/VERSION/bin/browser/`; `None` for
/// a package, an unpacked archive or a build.
#[cfg(target_os = "linux")]
fn installation_prefix(host: &std::path::Path) -> Option<&std::path::Path> {
    let versions = host.ancestors().nth(4)?;
    if versions.ends_with("versions") {
        versions.parent()
    } else {
        None
    }
}

/// `prefix` as the installer named it, which its uninstaller looks for in the
/// links to remove. The window's own path has its links resolved, so a home
/// folder reached through one reads differently there.
#[cfg(target_os = "linux")]
fn installed_as(prefix: &std::path::Path) -> std::path::PathBuf {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .filter(|data| data.is_absolute())
        .or_else(|| Some(std::path::Path::new(&std::env::var_os("HOME")?).join(".local/share")));
    data.map(|data| data.join("cagents-install"))
        .filter(|named| std::fs::canonicalize(named).is_ok_and(|resolved| resolved == prefix))
        .unwrap_or_else(|| prefix.to_owned())
}

/// The one-time notice that browser pages run outside Chromium's sandbox,
/// for `why`. `host` is the browser host's executable, which an AppArmor
/// profile names.
#[cfg(target_os = "linux")]
pub(super) fn unsandboxed_notice(
    why: cagents_browser::protocol::Unsandboxed,
    host: Option<&std::path::Path>,
) -> TransientNotice {
    use cagents::pull_request_signals::shell_quote;
    use cagents_browser::protocol::Unsandboxed;
    let fix = match why {
        Unsandboxed::AppArmor => match host.and_then(installation_prefix) {
            Some(prefix) => {
                let prefix = installed_as(prefix).display().to_string();
                format!(
                    "This system lets a browser use the sandbox only with a permission that the cagents .deb package sets up. Your menu would keep opening this copy, so remove it before you install the .deb: finish or close your chats and terminals, quit cagents, then run {} --prefix {} in your system's own terminal. Your chats and settings stay. The .deb doesn't update in the app. The steps are at cagents.carsonburke.com/docs/installation/#switch-to-the-debian-package.",
                    shell_quote(&format!("{prefix}/current/bin/cagents-uninstall")),
                    shell_quote(&prefix),
                )
            }
            None => format!(
                "This system lets only programs with an AppArmor profile use the user namespaces the sandbox needs. Install cagents from its .deb package, which includes that profile, or add a profile that allows userns for {}, then restart cagents.",
                host.map_or_else(
                    || "the browser host, cagents-browser".to_owned(),
                    |host| host.display().to_string()
                )
            ),
        },
        Unsandboxed::UsernsCloneOff => "The kernel setting kernel.unprivileged_userns_clone is 0, which turns off the user namespaces the sandbox needs. Set it to 1, then restart cagents.".to_owned(),
        Unsandboxed::NoUserNamespaces => "The kernel setting user.max_user_namespaces is 0, which turns off the user namespaces the sandbox needs. Raise it, then restart cagents.".to_owned(),
        Unsandboxed::Refused => "The system refused the user namespaces the sandbox needs, as containers and Flatpak do. Run cagents outside them to use the sandbox.".to_owned(),
        Unsandboxed::Root => "cagents is running as root, where Chromium can't sandbox pages. Run it as your own user.".to_owned(),
        Unsandboxed::TurnedOff => "CAGENTS_BROWSER_SANDBOX=off turned it off. Unset it, then restart cagents.".to_owned(),
    };
    TransientNotice::warning(
        Raised::Background,
        "Browser pages are running without Chromium's sandbox",
    )
    .with_details(format!(
        "{fix} Until then, a page that exploits a flaw in Chromium could reach your files."
    ))
    .with_key(NoticeKey::BrowserSandbox)
}

/// The one-time notice that the browser profile stores cookies without a
/// system keyring (`basic`), telling the person how to enable one.
#[cfg(target_os = "linux")]
pub(super) fn cookies_without_keyring_notice() -> TransientNotice {
    TransientNotice::warning(
        Raised::Background,
        "Cookies are stored without the system keyring",
    )
    .with_details(
        "Set up a Secret Service keyring (with a default collection) or KWallet, then \
             restart cagents. Your profile will move to the keyring automatically without \
             losing your sign-ins.",
    )
    .with_key(NoticeKey::BrowserKeyring)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::accessibility_probe::{Probe, headless_renderer};
    use cosmic::iced::advanced::clipboard;
    use iced_accessibility::{
        IdEq,
        accesskit::{Action, ActionRequest},
    };

    fn app(raw: &str) -> (Cagents, CardId, crate::model::BrowserId) {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let browser = crate::model::BrowserId::new();
        let url = Url::parse(raw).unwrap();
        app.card_state_mut(card).unwrap().kind = CardKind::Browser(crate::model::BrowserSession {
            id: browser,
            current_url: url.clone(),
            history: vec![url],
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            fidelity: crate::model::BrowserRestoreFidelity::HistoryAndScroll,
        });
        app.card_state_mut(card).unwrap().title = raw.into();
        (app, card, browser)
    }

    #[test]
    fn stable_host_forwards_retained_children_and_safe_states_without_owning_focus() {
        let card = CardId::new();
        let location = SanitizedLocation::from(
            &Url::parse("https://alice:password@example.test/path?oauth=secret#token").unwrap(),
        );
        let renderer = headless_renderer();
        let mut retained = None;
        let mut child_id = None;
        let mut host_id: Option<iced_accessibility::A11yId> = None;
        for (capability, state, focused) in [
            (BrowserCapability::Integrated, LoadState::Loading, true),
            (BrowserCapability::Integrated, LoadState::Ready, true),
            (BrowserCapability::Integrated, LoadState::Failed, true),
            (BrowserCapability::Integrated, LoadState::Suspended, false),
            (
                BrowserCapability::ExternalOnly,
                LoadState::Unavailable,
                false,
            ),
        ] {
            let mut element: Element<'_, ()> = surface(
                card,
                &location,
                capability,
                state,
                focused,
                None,
                Element::new(Probe),
            );
            let tree = retained.get_or_insert_with(|| Tree::new(&element));
            tree.diff(element.as_widget_mut());
            let node = element.as_widget_mut().layout(
                tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(400.0, 200.0)),
            );
            let layout = Layout::new(&node).with_virtual_offset(Vector::new(0.0, 37.0));
            let accessible =
                element
                    .as_widget()
                    .a11y_nodes(layout, tree, mouse::Cursor::Unavailable);
            assert_eq!(accessible.root().len(), 1);
            let host = &accessible.root()[0];
            assert_eq!(host.node().role(), Role::Group);
            assert_eq!(host.node().label(), Some("Browser host"));
            let description = host.node().description().unwrap();
            assert!(description.contains(state.label()));
            assert!(!description.contains(&card.to_string()));
            assert!(description.contains("https://example.test/path"));
            assert!(description.contains("Embedded webpage accessibility is unavailable"));
            assert!(!host.node().supports_action(Action::Focus));
            assert!(!host.node().supports_action(Action::Click));
            for node in accessible.root().iter().chain(accessible.children()) {
                // AccessKit formats structural NodeIds as #123. Inspect all
                // semantic properties without mistaking child references for
                // a leaked URL fragment delimiter.
                let mut properties = node.node().clone();
                properties.clear_children();
                for forbidden in ["alice", "password", "oauth", "secret", "token", "?", "#"] {
                    assert!(
                        !format!("{properties:?}").contains(forbidden),
                        "browser property exposed {forbidden}",
                    );
                }
            }
            let child = accessible
                .children()
                .iter()
                .find(|n| n.node().label() == Some("Retained child"))
                .unwrap();
            let expected = Rect::new(0.0, -37.0, 400.0, 163.0);
            assert_eq!(host.node().bounds(), Some(expected));
            assert_eq!(child.node().bounds(), Some(expected));
            if let Some(id) = &child_id {
                assert!(IdEq::eq(child.id(), id));
            } else {
                child_id = Some(child.id().clone());
            }
            if let Some(id) = &host_id {
                assert_eq!(
                    iced_accessibility::accesskit::NodeId::from(host.id().clone()),
                    iced_accessibility::accesskit::NodeId::from(id.clone())
                );
            } else {
                host_id = Some(host.id().clone());
            }
            assert!(host.node().children().contains(&child.id().clone().into()));
        }
        // No draw required: this exercises the actual retained semantic tree.
    }

    #[test]
    fn replacing_a_browser_card_in_a_retained_slot_changes_host_identity() {
        let first = CardId::new();
        let second = CardId::new();
        let locations = [
            SanitizedLocation::from(&Url::parse("https://first.example.test/").unwrap()),
            SanitizedLocation::from(&Url::parse("https://second.example.test/").unwrap()),
        ];
        let make = |card| {
            surface::<()>(
                card,
                &locations[usize::from(card == second)],
                BrowserCapability::Integrated,
                LoadState::Loading,
                false,
                None,
                iced::widget::Space::new().into(),
            )
        };
        let mut element = make(first);
        let mut tree = Tree::new(&element);
        let node = layout::Node::new(Size::new(400.0, 200.0));
        let accessible =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let old_id: iced_accessibility::accesskit::NodeId =
            accessible.root()[0].id().clone().into();
        element = make(second);
        tree.diff(element.as_widget_mut());
        let accessible =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let new_id: iced_accessibility::accesskit::NodeId =
            accessible.root()[0].id().clone().into();
        assert_ne!(old_id, new_id);
        let description = accessible.root()[0].node().description().unwrap();
        // The new host describes its own page, and names no card by its ID.
        assert!(description.contains("second.example.test"));
        assert!(!description.contains("first.example.test"));
        assert!(!description.contains(&second.to_string()));
        assert!(!description.contains(&first.to_string()));
    }

    #[derive(Default)]
    struct FocusCount {
        total: usize,
        focused: usize,
    }
    impl Operation for FocusCount {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            _: Option<&widget::Id>,
            _: Rectangle,
            state: &mut dyn cosmic::iced::advanced::widget::operation::Focusable,
        ) {
            self.total += 1;
            self.focused += usize::from(state.is_focused());
        }
    }

    #[test]
    fn load_and_capability_updates_preserve_child_keyboard_focus() {
        let card = CardId::new();
        let location = SanitizedLocation::from(&Url::parse("https://example.test/").unwrap());
        let id = card_control_id(card, "browser.system");
        let renderer = headless_renderer();
        let make = |capability, load| {
            surface(
                card,
                &location,
                capability,
                load,
                true,
                None,
                crate::ui_controls::button::secondary("Open in system browser")
                    .id(id.clone())
                    .on_press(())
                    .into(),
            )
        };
        let mut element = make(BrowserCapability::Integrated, LoadState::Loading);
        let mut tree = Tree::new(&element);
        let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 200.0));
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut cosmic::iced::advanced::widget::operation::focusable::focus::<()>(id.clone()),
        );
        for (capability, load) in [
            (BrowserCapability::Integrated, LoadState::Ready),
            (BrowserCapability::Integrated, LoadState::Failed),
            (BrowserCapability::ExternalOnly, LoadState::Unavailable),
        ] {
            element = make(capability, load);
            tree.diff(element.as_widget_mut());
            let node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let mut count = FocusCount::default();
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut count);
            assert_eq!((count.total, count.focused), (1, 1));
        }
    }

    #[test]
    fn actual_card_trees_contain_one_host_and_never_echo_page_titles_or_failure_text() {
        let raw = "https://alice:password@example.test/page?oauth=secret#token";
        let (mut app, card, _) = app(raw);
        app.refresh_ui.focused = true;
        drop(app.sync_chrome());
        let renderer = headless_renderer();
        let mut retained = None;
        let mut id = None;
        for runtime in [
            CardRuntime::Loading,
            CardRuntime::Failed(format!("Backend failed at {raw}").into()),
        ] {
            app.cards.insert(card, runtime);
            let mut element = app.card_view(card, true, true);
            let tree = retained.get_or_insert_with(|| Tree::new(&element));
            tree.diff(element.as_widget_mut());
            let node = element.as_widget_mut().layout(
                tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(900.0, 600.0)),
            );
            let accessible = element.as_widget().a11y_nodes(
                Layout::new(&node),
                tree,
                mouse::Cursor::Unavailable,
            );
            let nodes: Vec<_> = accessible
                .root()
                .iter()
                .chain(accessible.children())
                .collect();
            let hosts: Vec<_> = nodes
                .iter()
                .filter(|n| n.node().label() == Some("Browser host"))
                .collect();
            assert_eq!(hosts.len(), 1);
            if let Some(previous) = &id {
                assert!(IdEq::eq(hosts[0].id(), previous));
            } else {
                id = Some(hosts[0].id().clone());
            }
            assert!(nodes.iter().any(|n| n.node().role() == Role::Button
                && n.node().label() == Some("Open in system browser")));
            for forbidden in [
                "alice",
                "password",
                "oauth",
                "secret",
                "token",
                "Backend failed",
            ] {
                assert!(!format!("{accessible:?}").contains(forbidden));
            }
        }
    }

    #[test]
    fn opaque_payloads_never_enter_host_properties() {
        let card = CardId::new();
        for raw in [
            "data:text/html,secret-token",
            "javascript:secret-token",
            "file:///home/secret-token/private",
            "about:secret-token",
        ] {
            let location = SanitizedLocation::from(&Url::parse(raw).unwrap());
            let element: Element<'_, ()> = surface(
                card,
                &location,
                BrowserCapability::Integrated,
                LoadState::Ready,
                false,
                None,
                iced::widget::Space::new().into(),
            );
            let tree = Tree::new(&element);
            let node = layout::Node::new(Size::new(400.0, 200.0));
            let accessible = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            assert!(!format!("{accessible:?}").contains("secret-token"));
        }
    }

    #[test]
    fn a_real_fallback_button_action_crosses_the_host_wrapper() {
        let card = CardId::new();
        let location = SanitizedLocation::from(&Url::parse("https://example.test/").unwrap());
        let id = card_control_id(card, "browser.system");
        let mut element: Element<'_, CardId> = surface(
            card,
            &location,
            BrowserCapability::Integrated,
            LoadState::Ready,
            true,
            None,
            crate::ui_controls::button::secondary("Open in system browser")
                .id(id.clone())
                .on_press(card)
                .into(),
        );
        let mut tree = Tree::new(&element);
        let renderer = headless_renderer();
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 200.0)),
        );
        let layout = Layout::new(&node);
        let accessible = element
            .as_widget()
            .a11y_nodes(layout, &tree, mouse::Cursor::Unavailable);
        let button = accessible
            .children()
            .iter()
            .find(|n| n.node().role() == Role::Button)
            .unwrap();
        assert_eq!(button.node().label(), Some("Open in system browser"));
        assert!(button.node().supports_action(Action::Click));
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::A11y(
                id,
                ActionRequest {
                    action: Action::Click,
                    target_tree: iced_accessibility::accesskit::TreeId::ROOT,
                    target_node: button.id().clone().into(),
                    data: None,
                },
            ),
            layout,
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &Rectangle::with_size(Size::new(400.0, 200.0)),
        );
        assert_eq!(messages, vec![card]);
    }

    #[test]
    fn activation_reads_the_latest_descriptor_and_completion_preserves_focus() {
        let (mut app, card, browser) =
            app("https://alice:password@example.test/old?secret=one#token");
        let newer = Url::parse("https://bob:new-password@example.test/new?secret=two#second-token")
            .unwrap();
        if let CardKind::Browser(session) = &mut app.card_state_mut(card).unwrap().kind {
            session.current_url = newer.clone();
        }
        assert_eq!(app.browser_system_request(card), Some((browser, newer)));
        let focus = app.workspace.focused();
        let saved = app.durable.focused;
        for opened in [Ok(file_manager::Opened::WithApplication), Err(())] {
            app.browser_system_opened(card, browser, opened);
            assert_eq!(app.workspace.focused(), focus);
            assert_eq!(app.durable.focused, saved);
            let message = &app.status.as_ref().unwrap().message;
            assert!(!message.contains(&card.to_string()));
            for forbidden in ["password", "secret", "token", "https", "bob"] {
                assert!(!message.contains(forbidden));
            }
        }
        let previous = app.status.clone();
        app.browser_system_opened(card, crate::model::BrowserId::new(), Err(()));
        assert_eq!(app.status, previous);
        app.card_state_mut(card).unwrap().existence = Existence::Closed {
            tombstone: crate::model::Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: None,
            },
        };
        assert!(app.browser_system_request(card).is_none());
        app.browser_system_opened(card, browser, Err(()));
        assert_eq!(app.status, previous);
    }

    #[test]
    fn a_page_title_an_earlier_build_saved_shows_nowhere() {
        let raw = "https://alice:password@example.test/page?secret=oauth#token";
        let (mut app, card, _) = app(raw);
        assert_eq!(
            app.card_display_title(app.card_state(card).unwrap()),
            "example.test"
        );
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        assert_eq!(
            app.workspace.card(card).unwrap().accessible_name,
            "example.test"
        );
        drop(app.sync_chrome());
        let chrome = &app.card_chrome[&card];
        for presented in [
            &chrome.title,
            &chrome.tooltip,
            &chrome.focused_name,
            &chrome.unfocused_name,
            &chrome.close_name,
            &chrome.resize_name,
        ] {
            for forbidden in ["alice", "password", "secret", "oauth", "token"] {
                assert!(!presented.contains(forbidden));
            }
        }
        assert_eq!(app.card_state(card).unwrap().title, raw);
        assert_eq!(
            presentation_title(&app.card_state(card).unwrap().kind, raw),
            "example.test"
        );
        app.chrome_ui
            .user_titles
            .insert(card, "Documentation".into());
        assert_eq!(
            app.card_display_title(app.card_state(card).unwrap()),
            "Documentation"
        );
        drop(app.sync_chrome());
        assert_eq!(app.card_chrome[&card].title, "Documentation");
        assert_eq!(
            app.workspace.card(card).unwrap().accessible_name,
            "Documentation"
        );
        assert_eq!(app.card_state(card).unwrap().title, raw);
        assert!(user_workspace_message_blocked_while_modal(
            &Message::OpenBrowserInSystem(card)
        ));
    }
    #[test]
    fn a_page_is_named_by_its_site() {
        for (address, name) in [
            (
                "https://www.example.test/guide?key=secret#token",
                "example.test",
            ),
            ("http://alice:password@localhost:5173/", "localhost:5173"),
            ("https://example.test:443/", "example.test"),
            ("https://www./", "www."),
            ("http://[::1]:8080/", "[::1]:8080"),
            ("about:blank", crate::model::BrowserSession::UNSITED),
            (
                "data:text/plain,secret",
                crate::model::BrowserSession::UNSITED,
            ),
            (
                "file:///home/alice/secret.html",
                crate::model::BrowserSession::UNSITED,
            ),
        ] {
            let (app, card, _) = app(address);
            let card = app.card_state(card).unwrap();
            assert_eq!(app.card_display_title(card), name, "{address}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_pane_takes_the_name_of_the_site_it_goes_to() {
        let (mut app, card, _) = app("https://example.test/");
        drop(app.sync_chrome());
        let to = Url::parse("http://localhost:5173/").unwrap();
        drop(app.handle_browser_event(card, crate::browser::BrowserEvent::UrlChanged(to)));
        drop(app.sync_chrome());
        assert_eq!(app.card_chrome[&card].title, "localhost:5173");
        let pane = app.workspace.card(card).unwrap();
        assert_eq!(pane.accessible_name, "localhost:5173");
    }

    #[test]
    fn missing_protocol_is_exact_in_host_semantics_without_registry_payloads() {
        let missing = crate::capability::MissingWaylandProtocols::from_advertised([
            ("wl_compositor", 1),
            ("wl_subcompositor", 1),
            ("page-secret-token", 99),
        ]);
        let card = CardId::new();
        let location =
            SanitizedLocation::from(&Url::parse("https://example.test/?secret=private").unwrap());
        let element: Element<'_, ()> = surface(
            card,
            &location,
            BrowserCapability::Integrated,
            LoadState::Unavailable,
            true,
            Some(crate::capability::BrowserUnavailable::MissingProtocols(
                missing,
            )),
            iced::widget::Space::new().into(),
        );
        let tree = Tree::new(&element);
        let node = layout::Node::new(Size::new(400.0, 200.0));
        let accessible =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let description = accessible.root()[0].node().description().unwrap();
        assert!(description.contains("Unavailable"));
        assert!(description.contains("missing required Wayland protocols: wp_viewporter"));
        assert!(description.contains("Open in system browser"));
        assert!(!format!("{accessible:?}").contains("secret"));
        assert!(!format!("{accessible:?}").contains("private"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_unsandboxed_notice_says_how_to_turn_the_sandbox_on() {
        use cagents_browser::protocol::Unsandboxed;
        let host = std::path::Path::new("/opt/cagents/bin/browser/cagents-browser");
        let notice = unsandboxed_notice(Unsandboxed::AppArmor, Some(host));
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert_eq!(notice.key, Some(NoticeKey::BrowserSandbox));
        let details = notice.details.unwrap();
        assert!(details.contains(".deb"), "{details}");
        assert!(
            details.contains("/opt/cagents/bin/browser/cagents-browser"),
            "{details}"
        );
        assert!(details.ends_with("could reach your files."), "{details}");
        // The package's menu entry gives way to an installed copy's, so that
        // copy is removed first, by its own uninstaller.
        let host = std::path::Path::new(
            "/home/a b/.local/share/cagents-install/versions/1.2.3/bin/browser/cagents-browser",
        );
        let details = unsandboxed_notice(Unsandboxed::AppArmor, Some(host))
            .details
            .unwrap();
        assert!(
            details.contains(
                "'/home/a b/.local/share/cagents-install/current/bin/cagents-uninstall' --prefix '/home/a b/.local/share/cagents-install'"
            ),
            "{details}"
        );
        assert!(details.contains(".deb"), "{details}");
        let details = unsandboxed_notice(Unsandboxed::UsernsCloneOff, None)
            .details
            .unwrap();
        assert!(
            details.contains("kernel.unprivileged_userns_clone"),
            "{details}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_no_keyring_notice_explains_how_to_enable_one() {
        let notice = cookies_without_keyring_notice();
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert_eq!(notice.key, Some(NoticeKey::BrowserKeyring));
        assert_eq!(
            notice.message,
            "Cookies are stored without the system keyring"
        );
        let details = notice.details.as_deref().expect("actionable details");
        assert!(details.contains("Secret Service"), "{details}");
        assert!(details.contains("KWallet"), "{details}");
        assert!(details.contains("restart cagents"), "{details}");
    }
}
