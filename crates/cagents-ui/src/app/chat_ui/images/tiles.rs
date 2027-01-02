//! Pictures shown one after another, such as the screenshots a turn read or
//! the images a prompt attached, are drawn together as a gallery: a grid of
//! tiles of one size, each holding its whole picture, that wraps to the width
//! it is given. A tile's room is fixed before its pixels arrive, so a gallery
//! never moves the conversation as it loads.
use super::*;
use iced::widget::grid::Sizing;

/// The widest a tile is drawn. A narrower column fits more, narrower tiles
/// rather than fewer wide ones, so a gallery's rows keep one height.
pub(in crate::app::chat_ui) const TILE_WIDTH: f32 = 224.0;
/// The height of a tile's picture, whatever its width.
pub(in crate::app::chat_ui) const TILE_HEIGHT: f32 = 168.0;
/// The space between tiles, across and down.
const TILE_GAP: f32 = step::GAP_S;
/// The line under a tile that names its file: its caption's line box, so
/// the name is neither clipped nor pushed off its line.
fn caption_height() -> f32 {
    design::line_caption()
}
/// The ring a picture's hover and focus highlight draws around it.
pub(in crate::app::chat_ui) const INSET: u16 = 2;

/// Whether `item` is a picture that can share a gallery: one with pixels to
/// show. An image a provider refused, or one whose file was never named,
/// keeps the line that says so.
pub(in crate::app::chat_ui) fn joins(item: &chat::Item) -> bool {
    super::super::is_picture(&item.content)
        && matches!(&item.content, ItemContent::Image { path, reference, .. }
            if reference.is_some() || !path.is_empty())
}

/// How many of `members`, from the first, are pictures drawn together. One
/// alone is not a gallery, so this is 0 or 1 unless at least two are.
pub(in crate::app::chat_ui) fn run_length(members: impl IntoIterator<Item = bool>) -> usize {
    members.into_iter().take_while(|&member| member).count()
}

/// The file a picture is named for, when it has one: the name a provider
/// gave it, such as the file a Read returned, or the file its path names.
/// An inline picture, or one a prompt pasted, has none.
pub(in crate::app::chat_ui) fn file_name(content: &ItemContent) -> Option<&str> {
    let ItemContent::Image {
        path,
        description,
        reference,
        ..
    } = content
    else {
        return None;
    };
    fn named(name: &str) -> Option<&str> {
        let extension = Path::new(name)
            .extension()?
            .to_string_lossy()
            .to_ascii_lowercase();
        let image = matches!(
            extension.as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "avif" | "tif" | "tiff"
        );
        let leaf = name.rsplit('/').next().unwrap_or(name);
        (image && !leaf.is_empty()).then_some(leaf)
    }
    // An inline image the transcript decoded into its private cache is
    // named for its digest, which says nothing to the reader.
    named(description).or_else(|| {
        (reference.is_none()
            && !path.starts_with("data:")
            && !chat::is_cached_inline_image(Path::new(path)))
        .then(|| named(path))
        .flatten()
    })
}

/// Button styling for a gallery image tile: an opaque thumbnail fills the
/// tile interior, so hover, press, and keyboard focus (never after a click)
/// draw a subtle neutral border instead of an accent ring.
fn tile_button_style() -> cosmic::theme::Button {
    let appearance = |focused: bool, theme: &cosmic::Theme| {
        let keyboard_focused = focused && !crate::interaction::pointer_pressed_last();
        widget::button::Style {
            border_width: if keyboard_focused {
                design::BORDER_WIDTH
            } else {
                0.0
            },
            border_color: if keyboard_focused {
                design::focus_edge(theme)
            } else {
                iced::Color::TRANSPARENT
            },
            ..design::button_style()
        }
    };
    cosmic::theme::Button::Custom {
        active: Box::new(appearance),
        disabled: Box::new(move |theme| appearance(false, theme)),
        hovered: Box::new(move |focused, theme| {
            let keyboard_focused = focused && !crate::interaction::pointer_pressed_last();
            widget::button::Style {
                background: Some(iced::Background::Color(crate::ui_controls::hover_fill(
                    theme,
                ))),
                border_width: design::BORDER_WIDTH,
                border_color: if keyboard_focused {
                    design::focus_edge(theme)
                } else {
                    design::field_edge_hovered(theme)
                },
                ..appearance(focused, theme)
            }
        }),
        pressed: Box::new(move |focused, theme| widget::button::Style {
            background: Some(iced::Background::Color(crate::ui_controls::pressed_fill(
                theme,
            ))),
            border_width: design::BORDER_WIDTH,
            border_color: design::focus_edge(theme),
            ..appearance(focused, theme)
        }),
    }
}

/// The line under a tile that names its picture's file. It fades at its
/// start, as pictures side by side are often named alike up to their end,
/// such as `settings-page-before.png` and `settings-page-after.png`.
fn caption(name: String) -> crate::ui_controls::FadeText<'static> {
    crate::ui_controls::FadeText::caption(name)
        .edge(crate::ui_controls::FadeEdge::Start)
        .width(Length::Fill)
}

/// What a picture is called where it is shown: its description, else the
/// file it names, else its place among the pictures beside it.
pub(in crate::app::chat_ui) fn label(content: &ItemContent, number: usize) -> String {
    match content {
        ItemContent::Image { description, .. } if !description.is_empty() => description.clone(),
        content => file_name(content).map_or_else(|| format!("Image {number}"), str::to_owned),
    }
}

/// About how tall a gallery of `pictures` is in a column `width` wide, for
/// placing it before it is drawn.
pub(in crate::app::chat_ui) fn height(pictures: &[&chat::Item], width: f32) -> f32 {
    let count = pictures.len();
    let columns = ((width + TILE_GAP) / (TILE_WIDTH + TILE_GAP))
        .ceil()
        .max(1.0) as usize;
    let rows = count.div_ceil(columns.min(count).max(1)) as f32;
    let caption = if captioned(pictures) {
        step::GAP_XS + caption_height()
    } else {
        0.0
    };
    let tile = TILE_HEIGHT + 2.0 * f32::from(INSET) + caption;
    rows * tile + (rows - 1.0).max(0.0) * TILE_GAP
}

/// Whether a gallery's tiles are captioned: every one keeps a caption line
/// once any is named, so its rows stay one height.
fn captioned(pictures: &[&chat::Item]) -> bool {
    pictures
        .iter()
        .any(|item| file_name(&item.content).is_some())
}

impl Runtime {
    /// Whether `item` is drawn as a tile when pictures beside it are too:
    /// a picture with pixels to show, prepared and not shown as a failure.
    pub(in crate::app::chat_ui) fn tiled(&self, item: &chat::Item) -> bool {
        joins(item)
            && self.presentation_cache().contains_key(&item.id)
            && match self.selected_subagent.as_deref() {
                Some(agent) => self.failure_ui.child_item(agent, &item.id).is_none(),
                None => self.failure_ui.item(&item.id).is_none(),
            }
    }

    /// Whether `item` is a picture that joins a gallery of `role`'s pictures.
    /// A gallery holds one sender's pictures, so the reader's never share one
    /// with an agent's.
    pub(in crate::app::chat_ui) fn tiled_from(&self, item: &chat::Item, role: chat::Role) -> bool {
        item.role == role && self.tiled(item)
    }

    /// `pictures`, one after another in the conversation, as one gallery.
    pub(in crate::app::chat_ui) fn image_tiles(
        &self,
        pictures: &[&chat::Item],
    ) -> Element<'static, Message> {
        let captioned = captioned(pictures);
        let tiles = pictures.iter().enumerate().map(|(position, item)| {
            let (tile, tip) = self.image_tile(item, position + 1);
            let content: Element<'static, Message> = if !captioned {
                tile
            } else {
                let name = file_name(&item.content).unwrap_or_default().to_owned();
                widget::column::with_children(vec![
                    tile,
                    widget::container(caption(name))
                        .padding([0, INSET])
                        .height(caption_height())
                        .into(),
                ])
                .spacing(step::GAP_XS)
                .into()
            };
            // Below the tile (and any caption beneath it), so it covers
            // neither the step header above nor the file name below.
            crate::interaction::tooltip(content, tip)
        });
        // At most as wide as its tiles side by side, so two pictures are
        // two full tiles rather than two narrow ones in a wide row.
        let count = pictures.len() as f32;
        let widest = count * TILE_WIDTH + (count - 1.0).max(0.0) * TILE_GAP;
        widget::container(
            iced::widget::Grid::with_children(tiles)
                .fluid(TILE_WIDTH)
                .spacing(TILE_GAP)
                .height(Sizing::EvenlyDistribute(Length::Shrink)),
        )
        .max_width(widest)
        .into()
    }

    /// One tile of a gallery: the picture, fit whole within the tile, which
    /// opens it in the viewer, or what stands in for it until it is read, along
    /// with its tooltip text.
    fn image_tile(&self, item: &chat::Item, number: usize) -> (Element<'static, Message>, String) {
        let label = label(&item.content, number);
        let cached = self.presentation_cache().get(self.cache_key(item));
        // `sync` stops every read the transcript no longer wants.
        let loading = cached.is_some_and(|cached| cached.image_source.is_some());
        let owner = self.row_target(item);
        let (picture, press, tip): (Element<'static, Message>, _, _) =
            match cached.map(|cached| (cached, &cached.image)) {
                Some((_, Some(handle))) => (
                    iced::widget::image(handle.clone())
                        .content_fit(iced::ContentFit::Contain)
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .into(),
                    Some(Action::OpenImage(self.target, owner.clone())),
                    label.clone(),
                ),
                // Its stored copy was read; only drawing it here failed, so
                // the tile opens the viewer, which offers another app and
                // keeps the gallery's arrows.
                Some((cached, None)) if super::openable(item, cached) => (
                    widget::column::with_children(vec![
                        design::caption("Preview unavailable").into(),
                        design::caption("Open to see why").into(),
                    ])
                    .align_x(Alignment::Center)
                    .into(),
                    Some(Action::OpenImage(self.target, owner.clone())),
                    cached.image_error.clone().unwrap_or_else(|| label.clone()),
                ),
                Some((cached, None)) if cached.image_unavailable && cached.image_passing => (
                    widget::column::with_children(vec![
                        design::caption("Preview unavailable").into(),
                        design::caption(CommonAction::TryAgain.label()).into(),
                    ])
                    .align_x(Alignment::Center)
                    .into(),
                    Some(Action::LoadImage(self.target, owner.clone())),
                    cached.image_error.clone().unwrap_or_else(|| label.clone()),
                ),
                Some((cached, None)) if cached.image_unavailable => (
                    design::caption("Preview unavailable").into(),
                    None,
                    cached.image_error.clone().unwrap_or_else(|| label.clone()),
                ),
                Some((cached, None)) if cached.image_wait.is_some() => (
                    design::caption("Waiting for preview memory…").into(),
                    Some(Action::OpenImage(self.target, owner.clone())),
                    label.clone(),
                ),
                // Read in a moment; the empty tile already holds its room.
                Some(_) if loading => (
                    widget::Space::new().into(),
                    Some(Action::OpenImage(self.target, owner.clone())),
                    label.clone(),
                ),
                _ => (
                    design::caption("Load preview").into(),
                    Some(Action::LoadImage(self.target, owner.clone())),
                    format!("{label} · Load preview"),
                ),
            };
        let frame = widget::container(picture)
            .center(Length::Fill)
            .height(TILE_HEIGHT)
            .clip(true)
            .class(design::surface(
                Some(design::sunken),
                [design::RADIUS_S; 4],
                false,
            ));
        // A tile that loads rather than opens says so to assistive
        // technology as it does on screen.
        let name = match press {
            Some(Action::OpenImage(..))
                if cached.is_some_and(|cached| {
                    cached.image.is_none() && super::openable(item, cached)
                }) =>
            {
                format!("{label} · Open to see why")
            }
            Some(Action::LoadImage(..))
                if cached.is_some_and(|cached| cached.image_unavailable) =>
            {
                format!("{label} · Try again")
            }
            Some(Action::LoadImage(..)) => tip.clone(),
            _ => label,
        };
        let tile = crate::interaction::a11y_target(
            widget::button::custom(frame)
                .name(name)
                .class(tile_button_style())
                .padding(INSET)
                .width(Length::Fill)
                .on_press_maybe(press.map(action)),
        );
        let tile = crate::ui_controls::owned(owner, tile);
        let tile = match cached.and_then(|cached| cached.image.as_ref()) {
            Some(handle) => {
                let image = ImageRef::Transcript(self.target, handle.id());
                let path = clipboard::has_copyable_path(self, &item.content);
                crate::interaction::context_menu_lazy(tile, move || {
                    clipboard::menu(image, path, None)
                })
            }
            None => tile,
        };
        (tile, tip)
    }

    /// The size the picture `id` names is read at: a tile's when it is drawn
    /// in a gallery, by the rule that draws it, and otherwise a picture
    /// alone's.
    pub(in crate::app::chat_ui) fn image_fit(&self, id: &str) -> Fit {
        if self.image_run(id).len() > 1 {
            Fit::Tile
        } else {
            Fit::Alone
        }
    }

    /// The pictures drawn in one gallery with the one `id` names, in order;
    /// just that one when it is drawn alone.
    pub(in crate::app::chat_ui) fn image_run(&self, id: &str) -> Vec<&Arc<chat::Item>> {
        if self.selected_subagent.is_some() {
            return self.run_around(items(self).iter().collect(), id);
        }
        let all = &self.snapshot.items;
        let Some(index) = all.iter().position(|item| {
            matches!(item.content, ItemContent::Image { .. }) && self.cache_key(item) == id
        }) else {
            return Vec::new();
        };
        let Some(turn) = self.turns.iter().find(|turn| {
            turn.prompt.contains(&index) || turn.prose.iter().any(|placed| placed.index == index)
        }) else {
            return vec![&all[index]];
        };
        let side = if turn.prompt.contains(&index) {
            turn.prompt
                .iter()
                .filter_map(|&index| all.get(index))
                .collect()
        } else {
            turn.prose
                .iter()
                .filter_map(|placed| all.get(placed.index))
                .collect()
        };
        self.run_around(side, id)
    }

    /// The pictures of `members`, drawn one after another from one sender,
    /// that include the one `id` names.
    fn run_around<'a>(
        &self,
        members: Vec<&'a Arc<chat::Item>>,
        id: &str,
    ) -> Vec<&'a Arc<chat::Item>> {
        let Some(at) = members.iter().position(|item| {
            matches!(item.content, ItemContent::Image { .. }) && self.cache_key(item) == id
        }) else {
            return Vec::new();
        };
        if !self.tiled(members[at]) {
            return vec![members[at]];
        }
        let role = members[at].role;
        let joins = |item: &&Arc<chat::Item>| self.tiled_from(item, role);
        let start = at - run_length(members[..at].iter().rev().map(joins));
        let end = at + run_length(members[at..].iter().map(joins));
        members[start..end].to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tile_is_named_for_its_file_and_otherwise_for_its_place() {
        let named = |path: &str, description: &str, managed: bool| ItemContent::Image {
            path: path.into(),
            description: description.into(),
            reference: managed.then(|| chat::ImageReference {
                id: uuid::Uuid::nil(),
                number: 17,
                device: uuid::Uuid::nil(),
                name: "pasted.png".into(),
                sha256: String::new(),
                extension: "png".into(),
            }),
            steered: false,
        };
        for (content, file, named) in [
            (
                named("data:image/png;base64,AAAA", "big-red.png", false),
                Some("big-red.png"),
                "big-red.png",
            ),
            (
                named("/home/me/shots/after.PNG", "", false),
                Some("after.PNG"),
                "after.PNG",
            ),
            (
                named("docs/local/before.webp", "", false),
                Some("before.webp"),
                "before.webp",
            ),
            // A pasted image's description is its place among a prompt's
            // attachments, not a file.
            (
                named("/cache/pasted.png", "Image 17", true),
                None,
                "Image 17",
            ),
            (
                named("data:image/png;base64,AAAA", "", false),
                None,
                "Image 3",
            ),
            (
                named(
                    &format!(
                        "/state/chat-{}/image-{}.png",
                        uuid::Uuid::nil(),
                        "0".repeat(64)
                    ),
                    "",
                    false,
                ),
                None,
                "Image 3",
            ),
            (named("/tmp/render", "", false), None, "Image 3"),
        ] {
            assert_eq!(file_name(&content), file, "{content:?}");
            assert_eq!(label(&content, 3), named, "{content:?}");
        }
    }

    #[test]
    fn a_caption_too_long_for_its_tile_is_shaped_whole_to_fade() {
        use iced::advanced::{layout, widget::Tree};
        type TextState = iced::advanced::widget::text::State<
            <cosmic::Renderer as iced::advanced::text::Renderer>::Paragraph,
        >;
        let shown = |name: &str| {
            let mut line: Element<'_, Message> = caption(name.to_owned()).into();
            let mut tree = Tree::new(line.as_widget());
            let node = line.as_widget_mut().layout(
                &mut tree,
                &crate::app::tests::headless_renderer(),
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(TILE_WIDTH / 2.0, 100.0)),
            );
            assert!(node.size().width <= TILE_WIDTH / 2.0 + 0.5, "{node:?}");
            let buffer = tree.children[0]
                .state
                .downcast_ref::<TextState>()
                .paragraph
                .raw()
                .buffer();
            let run = buffer.layout_runs().next().expect("one line");
            run.glyphs
                .iter()
                .map(|glyph| &run.text[glyph.start..glyph.end])
                .collect::<String>()
        };
        // Held to the tile, the name keeps every glyph, so what overflows
        // fades and no ellipsis stands in for it.
        for name in [
            "dashboard-settings-page-narrow-before.png",
            "dashboard-settings-page-narrow-after.png",
        ] {
            assert_eq!(shown(name), name);
        }
    }

    #[test]
    fn a_run_is_the_pictures_from_the_first() {
        assert_eq!(run_length([true, true, false, true]), 2);
        assert_eq!(run_length([false, true]), 0);
        assert_eq!(run_length([true; 7]), 7);
        assert_eq!(run_length(std::iter::empty()), 0);
    }

    #[test]
    fn tile_button_style_draws_neutral_focus_and_hover_in_light_and_dark_themes() {
        let cosmic::theme::Button::Custom {
            active,
            hovered,
            pressed,
            ..
        } = tile_button_style()
        else {
            panic!("expected custom button style");
        };
        for theme in [cosmic::Theme::light(), cosmic::Theme::dark()] {
            let accent = design::accent_color(&theme);
            let resting = active(false, &theme);
            assert_eq!(resting.border_width, 0.0);

            let focused = active(true, &theme);
            assert_eq!(focused.border_width, design::BORDER_WIDTH);
            assert_eq!(focused.border_color, design::focus_edge(&theme));
            assert_ne!(focused.border_color, accent);

            let hover = hovered(false, &theme);
            assert_eq!(hover.border_width, design::BORDER_WIDTH);
            assert_eq!(hover.border_color, design::field_edge_hovered(&theme));
            assert_ne!(hover.border_color, accent);

            let down = pressed(false, &theme);
            assert_eq!(down.border_width, design::BORDER_WIDTH);
            assert_eq!(down.border_color, design::focus_edge(&theme));
            assert_ne!(down.border_color, accent);
        }
    }

    #[test]
    fn openable_undrawable_tile_hints_that_clicking_opens_the_viewer() {
        use iced::advanced::{Layout, layout, mouse, widget::Tree};

        let item = chat::Item {
            id: "undrawable-tile".into(),
            role: chat::Role::User,
            content: ItemContent::Image {
                path: "/cache/oversized.png".into(),
                description: "oversized.png".into(),
                reference: Some(chat::ImageReference {
                    id: uuid::Uuid::nil(),
                    number: 1,
                    device: uuid::Uuid::nil(),
                    name: "oversized.png".into(),
                    sha256: String::new(),
                    extension: "png".into(),
                }),
                steered: false,
            },
            started_at: None,
            at: None,
        };
        let (mut runtime, _handle) = view::prepared_runtime_for_test(&[item.clone()]);
        {
            let cached = runtime
                .cache
                .edit()
                .get_mut(&item.id)
                .expect("prepared image cache entry");
            cached.image = None;
            cached.image_unavailable = true;
            cached.image_unreadable = false;
            cached.image_passing = false;
            cached.image_error = Some("Can't preview oversized.png.".into());
        }

        let (mut tile, tip) = runtime.image_tile(&item, 1);
        assert_eq!(tip, "Can't preview oversized.png.");
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(tile.as_widget());
        let node = tile.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(TILE_WIDTH, 300.0)),
        );
        let a11y =
            tile.as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let labels: Vec<String> = a11y
            .root()
            .iter()
            .chain(a11y.children())
            .filter_map(|entry| entry.node().label().map(str::to_owned))
            .collect();
        assert!(
            labels
                .iter()
                .any(|name| name == "oversized.png · Open to see why"),
            "expected action hint in tile accessible name, got {labels:?}"
        );
    }
}
