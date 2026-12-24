//! Channel rows whose titles take a second line; see [`long_titles`].

use cosmic::iced::{
    Event, Point, Vector,
    advanced::{Shell, clipboard, mouse, widget::operation},
    runtime::user_interface::{Cache, UserInterface},
};

use super::*;
use crate::settings::SidebarTitles;

const LONG: &str = "Find why the export keeps the old file name after a rename";

fn channel(id: u128, title: &str) -> SidebarChannel {
    SidebarChannel::new(
        ChannelId::from_uuid(Uuid::from_u128(id)),
        title.into(),
        false,
        None,
        false,
        1,
        true,
        1,
    )
}

struct Row {
    height: f32,
    title: Rectangle,
    controls: Vec<(Id, Rectangle)>,
}

impl Row {
    fn control(&self, id: &Id) -> Rectangle {
        self.controls
            .iter()
            .find(|(control, _)| control == id)
            .expect("the row mounts it")
            .1
    }
}

/// `channel`'s row in a list `width` wide, searched for `query`, with the
/// pointer over its end if `hovered`.
fn row(channel: &SidebarChannel, width: f32, query: &str, hovered: bool) -> Row {
    let mut element = channel_view(
        &project(),
        channel,
        Listing::Live,
        channel.attention,
        false,
        false,
        Some(1),
        query,
        false,
        Some(&Default::default()),
    );
    let renderer = headless_renderer();
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(width, 1000.0));
    let mut node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    if hovered {
        let at = Point::new(width - 8.0, 16.0);
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::CursorMoved { position: at }),
            Layout::new(&node),
            mouse::Cursor::Available(at),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &Rectangle::with_size(limits.max()),
        );
        node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
    }
    let mut collect = TextsAndControls::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut collect);
    Row {
        height: node.size().height,
        title: collect
            .texts
            .iter()
            .find(|(text, _)| *text == channel.title)
            .expect("the title is laid out whole")
            .1,
        controls: collect.controls,
    }
}

/// `title`'s row in every state that says something at its end, or sets the
/// title differently.
fn states(title: &str) -> Vec<(&'static str, SidebarChannel, &'static str)> {
    use crate::agent::ActivityState;
    let idle = channel(1, title);
    let with = |change: &dyn Fn(&mut SidebarChannel)| {
        let mut channel = idle.clone();
        change(&mut channel);
        channel
    };
    let working = SidebarChannel::new(
        idle.id,
        title.into(),
        false,
        Some(ActivityState::Working),
        false,
        1,
        true,
        1,
    );
    vec![
        ("at rest", idle.clone(), ""),
        ("spinner", working, ""),
        (
            "unread",
            with(&|row| {
                row.unread = true;
                row.attention.unread = 3;
            }),
            "",
        ),
        ("count", with(&|row| row.chats = 4), ""),
        ("long count", with(&|row| row.chats = 40), ""),
        (
            "loop mark",
            with(&|row| row.scheduled = Some("Every hour".into())),
            "",
        ),
        ("failed", with(&|row| row.attention.failed = 1), ""),
        (
            "unfinished",
            with(&|row| {
                row.unfinished = Some(Unfinished {
                    settles: true,
                    words: Some("Stopped early".into()),
                    limit: None,
                    described: "Stopped early".into(),
                    counted: AttentionSummary::default(),
                });
            }),
            "",
        ),
        ("members", crowded(title), ""),
        ("current", with(&|row| row.selected = true), ""),
        (
            "deleting",
            with(&|row| row.deletion = Some(RowDeletion::Deleting)),
            "",
        ),
        (
            "not deleted",
            with(&|row| {
                row.deletion = Some(RowDeletion::Failed {
                    reason: "The folder is in use".into(),
                    can_keep: true,
                    review: false,
                });
            }),
            "",
        ),
        ("searched", idle.clone(), "export"),
    ]
}

/// A row is as tall as its title needs at its width, whatever else it shows:
/// an agent that starts, stops or fails moves no row under the pointer.
#[test]
fn a_status_never_changes_a_rows_height() {
    let resting = channel(1, LONG);
    let heights = |channel: &SidebarChannel, query: &str, hovered| {
        (172..=480)
            .step_by(4)
            .map(|width| row(channel, width as f32, query, hovered).height)
            .collect::<Vec<_>>()
    };
    let rest = heights(&resting, "", false);
    assert_eq!(rest.first(), Some(&50.0));
    assert_eq!(rest.last(), Some(&WORKTREE_ROW_HEIGHT));
    assert!(
        rest.is_sorted_by(|narrow, wide| narrow >= wide),
        "a wider sidebar never makes a row taller: {rest:?}"
    );
    for (state, channel, query) in states(LONG) {
        for hovered in [false, true] {
            assert_eq!(
                heights(&channel, query, hovered),
                rest,
                "{state}, hovered {hovered}"
            );
        }
    }
}

/// The widest a title is set, in bold beside a mark, still fits on the one
/// line of the narrowest row that keeps it there.
#[test]
fn a_one_line_row_holds_its_title_in_bold() {
    let mut unread = channel(1, LONG);
    unread.unread = true;
    unread.attention.unread = 1;
    let narrowest = (172..=480)
        .map(|width| row(&unread, width as f32, "", false))
        .find(|row| row.height == WORKTREE_ROW_HEIGHT)
        .expect("the title fits somewhere");
    let bold = crate::ui_controls::MeasuredWidth::default().of(
        LONG,
        CHILD_ROW_TEXT_SIZE,
        search_label_font(TitleWeight::Unread),
    );
    let room = narrowest.title.width;
    assert!((bold..=bold + 1.0).contains(&room), "{bold} in {room}");
}

/// The mark, the status and the controls stand beside the first line, where
/// they are in a row of one line.
#[test]
fn a_two_line_row_keeps_everything_else_on_its_first_line() {
    const WIDTH: f32 = 244.0;
    let title_at = |channel: &SidebarChannel| row(channel, WIDTH, "", false).title;
    let resting = title_at(&channel(1, LONG));
    assert_eq!((resting.y, resting.height), (7.0, 36.0));
    assert_eq!(title_at(&channel(1, "Short title")).center_y(), 16.0);
    for (state, channel, query) in states(LONG) {
        let row = row(&channel, WIDTH, query, true);
        assert_eq!(
            (row.title.x, row.title.y, row.title.height),
            (resting.x, 7.0, 36.0),
            "{state}"
        );
        // A mark, a spinner or a short count takes the column kept for it.
        if matches!(
            state,
            "spinner" | "unread" | "count" | "loop mark" | "members"
        ) {
            assert_eq!(row.title, resting, "{state}");
        }
        assert_eq!(row.control(&channel.open_id).height, 50.0, "{state}");
        let delete = row.control(&channel.delete_id);
        assert_eq!((delete.y, delete.height), (0.0, WORKTREE_ROW_HEIGHT));
        for action in ["channel.retry-delete", "channel.dismiss-delete"] {
            let id = entity_id(action, channel.id);
            if state == "not deleted" {
                assert_eq!(row.control(&id).center_y(), 16.0, "{action}");
            }
        }
    }
    // The icon sits where it does in a row of one line.
    let icon = |title: &str| {
        let channel = crowded(title);
        let texts = laid_out_texts(
            channel_view(
                &project(),
                &channel,
                Listing::Live,
                channel.attention,
                false,
                false,
                Some(1),
                "",
                false,
                Some(&Default::default()),
            ),
            Size::new(WIDTH, 1000.0),
        );
        texts
            .into_iter()
            .find(|(text, _)| text == "4")
            .expect("the mark counts its members")
            .1
    };
    assert_eq!(icon(LONG), icon("Short title"));
}

fn model(channels: Vec<SidebarChannel>) -> SidebarModel {
    let mut project = project();
    project.worktrees.clear();
    project.channels = channels;
    SidebarModel::ready(SidebarMode::Expanded, vec![project])
}

/// Every third title is short, the rest take two lines at the default width
/// and one at the widest.
fn mixed(count: u128) -> Vec<SidebarChannel> {
    (0..count)
        .map(|index| {
            let title = if index % 3 == 0 {
                format!("Short {index}")
            } else {
                format!("{index} Tidy up the invoice table on phones")
            };
            channel(1000 + index, &title)
        })
        .collect()
}

/// The heights of `channels`' rows in the list as `state` draws it.
fn list_heights(channels: &[SidebarChannel], state: &SidebarState, compact: bool) -> Vec<f32> {
    let rows: Vec<_> = channels.iter().map(|row| row.open_id.clone()).collect();
    row_heights(&model(channels.to_vec()), state, compact, &rows)
}

/// The heights of those of `rows` that the list of `model` draws.
fn row_heights(model: &SidebarModel, state: &SidebarState, compact: bool, rows: &[Id]) -> Vec<f32> {
    let mut element = project_list(model, state, compact, false);
    let renderer = headless_renderer();
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(260.0, 600.0)),
    );
    let mut collect = TextsAndControls::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut collect);
    rows.iter()
        .filter_map(|id| {
            let found = collect.controls.iter().find(|(control, _)| control == id);
            found.map(|(_, bounds)| bounds.height)
        })
        .collect()
}

#[test]
fn only_the_full_list_with_the_setting_on_grows_its_rows() {
    let channels = [channel(1, "Short title"), channel(2, LONG)];
    let mut state = expanded_worktree_state();
    assert_eq!(list_heights(&channels, &state, false), [32.0, 50.0]);
    state.set_long_titles(SidebarTitles::OneLine);
    assert_eq!(list_heights(&channels, &state, false), [32.0, 32.0]);
    state.set_long_titles(SidebarTitles::TwoLines);

    let rail = list_heights(&channels, &state, true);
    state.set_long_titles(SidebarTitles::OneLine);
    assert_eq!(rail, list_heights(&channels, &state, true));
    state.set_long_titles(SidebarTitles::TwoLines);

    // The Attention list names panes, one line each.
    let (mut model, mut durable, cards) = relocated_attention_model(1);
    Arc::make_mut(&mut durable).cards[0].title = LONG.into();
    let project = &model.projects[0];
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    state.set_agent_activity(
        cards[0],
        project.id,
        project.worktrees[0].id,
        crate::agent::Activity::new(
            crate::agent::Provider::Claude,
            crate::agent::ActivityState::Waiting,
        ),
    );
    refresh_attention(&mut state, &mut model, &durable);
    let pane = &model.projects[0].panes[0];
    assert_eq!(pane.title, LONG);
    let row = pane.open_id.clone();
    assert_eq!(row_heights(&model, &state, false, &[row]), [32.0]);
}

/// Where the list is scrolled to, and where each control is in its content.
#[derive(Default)]
struct Placed {
    offset: f32,
    viewport: Rectangle,
    controls: Vec<(Id, Rectangle)>,
}

impl cosmic::iced::advanced::widget::Operation for Placed {
    fn traverse(
        &mut self,
        visit: &mut dyn FnMut(&mut dyn cosmic::iced::advanced::widget::Operation),
    ) {
        visit(self);
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        _: Rectangle,
        translation: Vector,
        _: &mut dyn operation::Scrollable,
    ) {
        if id == Some(&stable_id("projects.scroll")) {
            self.offset = translation.y;
            self.viewport = bounds;
        }
    }
    fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn operation::Focusable) {
        if let Some(id) = id {
            self.controls.push((id.clone(), bounds));
        }
    }
}

impl Placed {
    /// Where `channel`'s row is on screen.
    fn on_screen(&self, channel: &SidebarChannel) -> f32 {
        let row = self.controls.iter().find(|(id, _)| *id == channel.open_id);
        row.expect("the list holds the row").1.y - self.offset
    }

    /// The first row that shows below the pinned header.
    fn first<'a>(&self, channels: &'a [SidebarChannel]) -> &'a SidebarChannel {
        channels
            .iter()
            .find(|channel| {
                let row = self.controls.iter().find(|(id, _)| *id == channel.open_id);
                let height = row.expect("the list holds the row").1.height;
                self.on_screen(channel) + height > self.viewport.y + PROJECT_HEADER_HEIGHT
            })
            .expect("a row is in view")
    }
}

/// The real list in a window, a frame at a time.
struct Window {
    model: SidebarModel,
    state: SidebarState,
    renderer: cosmic::Renderer,
    cache: Cache,
}

impl Window {
    fn new(channels: &[SidebarChannel]) -> Self {
        Self {
            model: model(channels.to_vec()),
            state: expanded_worktree_state(),
            renderer: headless_renderer(),
            cache: Cache::new(),
        }
    }

    /// One frame at `width`, which first scrolls to `scroll`, if anywhere.
    fn frame(&mut self, width: f32, scroll: Option<f32>) -> Placed {
        let mut ui = UserInterface::build(
            project_list(&self.model, &self.state, false, false),
            Size::new(width, 300.0),
            std::mem::take(&mut self.cache),
            &mut self.renderer,
        );
        if let Some(y) = scroll {
            ui.operate(
                &self.renderer,
                &mut operation::scrollable::scroll_to::<()>(
                    stable_id("projects.scroll"),
                    operation::scrollable::AbsoluteOffset {
                        x: None,
                        y: Some(y),
                    },
                ),
            );
        }
        ui.update(
            &[Event::Window(cosmic::iced::window::Event::RedrawRequested(
                cosmic::iced::time::Instant::now(),
            ))],
            mouse::Cursor::Unavailable,
            &mut self.renderer,
            &mut clipboard::Null,
            &mut Vec::new(),
        );
        ui.draw(
            &mut self.renderer,
            &cosmic::Theme::dark(),
            &cosmic::iced::advanced::renderer::Style::default(),
            mouse::Cursor::Unavailable,
        );
        let mut placed = Placed::default();
        ui.operate(&self.renderer, &mut placed);
        self.cache = ui.into_cache();
        placed
    }
}

/// Dragging the sidebar wraps titles above what the list shows, and the list
/// scrolls by as much: the row at its top stays where it is, there and back.
#[test]
fn rows_out_of_view_change_height_without_moving_the_list() {
    let channels = mixed(120);
    for scroll in [900.0, f32::MAX] {
        let mut window = Window::new(&channels);
        window.frame(420.0, None);
        let start = window.frame(420.0, Some(scroll));
        assert!(start.offset > 0.0);
        let top = start.first(&channels);
        for width in [380.0, 340.0, 320.0, 300.0, 280.0, 260.0, 220.0, 180.0] {
            let now = window.frame(width, None);
            assert!(
                (now.on_screen(top) - start.on_screen(top)).abs() < 0.5,
                "{} from {} to {} at {width}",
                top.title,
                start.on_screen(top),
                now.on_screen(top),
            );
        }
        let narrow = window.frame(180.0, None);
        assert!(narrow.offset > start.offset + 100.0, "rows above grew");
        let back = window.frame(420.0, None);
        assert_eq!(back.on_screen(top), start.on_screen(top));
        assert_eq!(back.offset, start.offset);
    }
    // At the top of the list, the list stays at its top.
    let mut window = Window::new(&channels);
    window.frame(420.0, None);
    assert_eq!(window.frame(200.0, None).offset, 0.0);
}

/// A title that changes above what the list shows moves nothing either.
#[test]
fn a_retitled_row_out_of_view_leaves_the_list_in_place() {
    let mut channels = mixed(60);
    let mut window = Window::new(&channels);
    window.frame(260.0, None);
    let start = window.frame(260.0, Some(700.0));
    let top = start.first(&channels).clone();
    channels[3] = channel(1003, LONG);
    window.model = model(channels.clone());
    let after = window.frame(260.0, None);
    assert_eq!(after.offset, start.offset + 18.0);
    assert_eq!(after.on_screen(&top), start.on_screen(&top));
}

/// Going to a row by keyboard or from elsewhere shows all of it, both lines.
#[test]
fn a_two_line_row_is_scrolled_into_view_whole() {
    let channels = mixed(60);
    let target = channels.last().unwrap();
    let mut window = Window::new(&channels);
    window.frame(260.0, None);
    let mut ui = UserInterface::build(
        project_list(&window.model, &window.state, false, false),
        Size::new(260.0, 300.0),
        std::mem::take(&mut window.cache),
        &mut window.renderer,
    );
    let id = selection_row_focus_id(SelectionRow::Channel(target.id));
    let mut stream = cosmic::iced::runtime::task::into_stream(focus_and_reveal::<()>(id)).unwrap();
    cosmic::iced::futures::executor::block_on(async {
        use cosmic::iced::futures::StreamExt;
        while let Some(cosmic::iced::runtime::Action::Widget(mut operation)) = stream.next().await {
            loop {
                ui.operate(&window.renderer, operation.as_mut());
                match operation.finish() {
                    operation::Outcome::Chain(next) => operation = next,
                    _ => break,
                }
            }
        }
    });
    let mut placed = Placed::default();
    ui.operate(&window.renderer, &mut placed);
    let top = placed.on_screen(target);
    let viewport = placed.viewport;
    assert!(placed.offset > 0.0);
    assert!(top >= viewport.y, "{top}");
    assert!(top + 50.0 <= viewport.y + viewport.height, "{top}");
}

/// A dragged row lands before the row whose upper half it is over, however
/// tall the rows are.
#[test]
fn a_dragged_row_lands_by_the_rows_own_heights() {
    // Tall, short, tall, short: 0 to 50, 82, 132 and 164.
    let channels = [
        channel(1, LONG),
        channel(2, "Short title"),
        channel(3, LONG),
        channel(4, "Last one"),
    ];
    let rows: Vec<_> = channels
        .iter()
        .map(|channel| SelectionRow::Channel(channel.id))
        .collect();
    let drop = |from: f32, to: f32| {
        let content = widget::column::with_children(channels.iter().map(|channel| {
            channel_view(
                &project(),
                channel,
                Listing::Live,
                channel.attention,
                false,
                false,
                Some(1),
                "",
                false,
                Some(&Default::default()),
            )
        }))
        .width(Length::Fill);
        let mut element = RowInteraction::members(
            content.into(),
            project_id(9),
            rows.clone(),
            Vec::new(),
            true,
        );
        let renderer = headless_renderer();
        let mut tree = Tree::new(&element);
        let viewport = Rectangle::with_size(Size::new(244.0, 164.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        assert_eq!(node.size().height, 164.0);
        let mut messages = Vec::new();
        let (from, to) = (Point::new(100.0, from), Point::new(100.0, to));
        for (event, at) in [
            (mouse::Event::ButtonPressed(mouse::Button::Left), from),
            (mouse::Event::CursorMoved { position: to }, to),
            (mouse::Event::ButtonReleased(mouse::Button::Left), to),
        ] {
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(event),
                Layout::new(&node),
                mouse::Cursor::Available(at),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
        }
        messages
    };
    let moved = |source: usize, before: Option<usize>| {
        vec![SidebarAction::ReorderMember {
            project: project_id(9),
            source: rows[source],
            before: before.map(|before| rows[before]),
        }]
    };
    // The last row, over the upper half of the first, over the lower half of
    // it, and over either half of the third.
    assert_eq!(drop(150.0, 24.0), moved(3, Some(0)));
    assert_eq!(drop(150.0, 26.0), moved(3, Some(1)));
    assert_eq!(drop(150.0, 106.0), moved(3, Some(2)));
    // The first row's second line drags it too, below the third.
    assert_eq!(drop(44.0, 108.0), moved(0, Some(3)));
    assert_eq!(drop(44.0, 150.0), moved(0, None));
}

/// A long list measures each title once, and shapes two lines only for the
/// rows it draws, once each.
#[test]
fn only_rows_in_view_shape_their_two_lines() {
    use crate::ui_controls::TWO_LINE_TITLES_SHAPED as SHAPED;
    let channels = mixed(300);
    let mut window = Window::new(&channels);
    SHAPED.with(|shaped| shaped.set(0));
    window.frame(260.0, None);
    let first = SHAPED.with(std::cell::Cell::get);
    assert!((1..=8).contains(&first), "{first} titles shaped");
    window.frame(260.0, None);
    assert_eq!(SHAPED.with(std::cell::Cell::get), first);
}
