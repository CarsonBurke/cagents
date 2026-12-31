//! What a search lists. It can find thousands of rows, of which only those near
//! the view are built, and every other has to stay within reach.

use super::*;
use cosmic::iced::{
    Event, Point, Vector,
    advanced::{
        mouse,
        widget::{Operation, operation},
    },
    keyboard, window,
};

/// Over the middle of the list.
const LIST: Point = Point::new(100.0, 400.0);

/// Three projects with 1,000 worktrees each, all of them found.
fn searching() -> Sidebar {
    let mut sidebar = Sidebar::sized(700.0);
    let projects = (1..=3).map(|at| {
        SidebarProject::new(
            project_id(at),
            RepositoryId(Uuid::from_u128(at)),
            format!("Project {at}"),
            format!("/repo/project-{at}").into(),
            (0..1000)
                .map(|row| worktree(10_000 * at + row, &format!("branch-{at}-{row:03}"), false))
                .collect(),
            Vec::new(),
        )
    });
    sidebar.model = SidebarModel::ready(SidebarMode::Expanded, projects.collect());
    sidebar.state.nav.query = "branch".into();
    sidebar.redraw();
    sidebar
}

/// What an operation meets, in order.
#[derive(Default)]
struct Met {
    controls: Vec<Id>,
    focused: Option<(Id, Rectangle)>,
    list: Option<List>,
}

#[derive(Clone, Copy)]
struct List {
    bounds: Rectangle,
    /// The height of all it lists.
    content: f32,
    scrolled: f32,
}

impl Operation for Met {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }

    fn focusable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if let Some(id) = id {
            self.controls.push(id.clone());
            if state.is_focused() {
                self.focused = Some((id.clone(), bounds));
            }
        }
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        translation: Vector,
        _: &mut dyn operation::Scrollable,
    ) {
        if id == Some(&stable_id("projects.scroll")) {
            self.list = Some(List {
                bounds,
                content: content.height,
                scrolled: translation.y,
            });
        }
    }
}

impl Sidebar {
    /// What a frame does before it is drawn.
    fn redraw(&mut self) {
        let now = std::time::Instant::now();
        let messages = self.feed(&[Event::Window(window::Event::RedrawRequested(now))], LIST);
        assert!(messages.is_empty(), "{messages:?}");
    }

    fn meet(&mut self) -> Met {
        let mut met = Met::default();
        self.operate(&mut met);
        met
    }

    fn operate(&mut self, operation: &mut dyn Operation) {
        let mut interface = interface(
            &self.model,
            &self.state,
            self.bounds,
            std::mem::take(&mut self.cache),
            &mut self.renderer,
        );
        interface.operate(&self.renderer, operation);
        self.cache = interface.into_cache();
    }

    /// Runs the widget operations of `task`.
    fn run(&mut self, task: cosmic::iced::Task<()>) {
        use cosmic::iced::{
            futures::{StreamExt, executor::block_on_stream},
            runtime::{Action, task::into_stream},
        };
        for action in block_on_stream(into_stream(task).unwrap().boxed_local()) {
            let Action::Widget(mut operation) = action else {
                panic!("it only operates on widgets");
            };
            loop {
                self.operate(operation.as_mut());
                match operation.finish() {
                    operation::Outcome::Chain(next) => operation = next,
                    _ => break,
                }
            }
        }
    }

    /// The worktrees whose rows are built, from the top, with where they are.
    fn built(&mut self) -> Vec<(String, [f64; 4])> {
        let (controls, _) = self.attention_frame();
        let mut rows = controls
            .into_iter()
            .filter_map(|(name, bounds)| {
                let from = name.find("branch-")?;
                Some((name[from..][.."branch-1-000".len()].to_owned(), bounds))
            })
            .collect::<Vec<_>>();
        rows.sort_by(|(_, one), (_, other)| one[1].total_cmp(&other[1]));
        rows.dedup_by(|(one, _), (other, _)| one == other);
        rows
    }
}

fn found(sidebar: &Sidebar) -> Vec<SelectionRow> {
    visible_selection_rows(&sidebar.model, &sidebar.state, false)
}

fn opens(actions: &[SidebarAction], row: SelectionRow) -> bool {
    actions.iter().any(
        |action| matches!(action, SidebarAction::ActivateRow(activation) if activation.row() == row),
    )
}

/// The view is full of rows wherever the list is scrolled to, and the list is
/// as long as it says from the start.
#[test]
fn a_search_builds_only_the_rows_near_the_view() {
    let mut sidebar = searching();
    let start = sidebar.meet().list.unwrap();
    assert!(start.content > 3000.0 * WORKTREE_ROW_HEIGHT);
    let fit = (start.bounds.height / WORKTREE_ROW_HEIGHT) as usize;
    let step = 0.37 * start.bounds.height;
    let jump = start.content / 20.0;
    for (by, times) in [(-step, 12), (-jump, 21), (step, 4), (jump, 21)] {
        for _ in 0..times {
            sidebar.scroll(by, LIST);
            sidebar.redraw();
            let list = sidebar.meet().list.unwrap();
            assert_eq!(list.content, start.content);
            let built = sidebar.built();
            assert!(built.len() < 4 * fit, "{}", built.len());
            let bounds = list.bounds;
            let shown = built
                .iter()
                .filter(|(_, [_, top, _, bottom])| {
                    *bottom > f64::from(bounds.y) && *top < f64::from(bounds.y + bounds.height)
                })
                .count();
            // The rest is at most two projects' headings.
            assert!(shown + 3 >= fit, "{shown} of {fit} at {}", list.scrolled);
        }
    }
    assert_eq!(sidebar.meet().list.unwrap().scrolled, 0.0);
}

#[test]
fn the_keyboard_goes_through_all_a_search_found_in_the_order_it_is_listed() {
    let mut sidebar = searching();
    let found = found(&sidebar);
    assert_eq!(found.len(), 3003);
    let rows: Vec<Id> = found
        .iter()
        .map(|row| selection_row_focus_id(*row))
        .collect();
    let listed: HashSet<&Id> = rows.iter().collect();
    for scroll in [0.0, -0.5 * sidebar.meet().list.unwrap().content] {
        sidebar.scroll(scroll, LIST);
        sidebar.redraw();
        let mut met = sidebar.meet().controls;
        met.retain(|id| listed.contains(id));
        assert_eq!(met, rows);
    }
}

#[test]
fn a_found_row_out_of_view_takes_the_keyboard_and_opens() {
    let mut sidebar = searching();
    let found = found(&sidebar);
    // To the end, back into the second project, and to the first row.
    for row in [found[3002], found[1500], found[1]] {
        let id = selection_row_focus_id(row);
        sidebar.run(focus_and_reveal(id.clone()));
        sidebar.redraw();
        let met = sidebar.meet();
        let (focused, bounds) = met.focused.unwrap();
        assert_eq!(focused, id);
        let list = met.list.unwrap();
        let top = bounds.y - list.scrolled;
        assert!(
            top >= list.bounds.y && top + bounds.height <= list.bounds.y + list.bounds.height,
            "{top} in {:?}",
            list.bounds
        );
        let enter = keyboard::Key::Named(keyboard::key::Named::Enter);
        let opened = sidebar.feed(
            &[Event::Keyboard(keyboard::Event::KeyPressed {
                key: enter.clone(),
                modified_key: enter,
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            })],
            LIST,
        );
        assert!(opens(&opened, row), "{opened:?}");
    }
}

/// The list gets shorter than it was scrolled, and what is left is there in
/// the next frame.
#[test]
fn a_letter_more_shows_what_is_still_found_at_once() {
    let mut sidebar = searching();
    sidebar.scroll(-1.0e6, LIST);
    sidebar.redraw();
    let (last, _) = sidebar.built().pop().unwrap();
    assert_eq!(last, "branch-3-999");
    sidebar.state.nav.query = "branch-2-99".into();
    sidebar.redraw();
    let built = sidebar.built();
    let names: Vec<_> = built.iter().map(|(name, _)| name.as_str()).collect();
    let best: Vec<_> = (990..1000).map(|row| format!("branch-2-{row}")).collect();
    assert_eq!(names[..best.len()], best);
    // Their project is listed above them.
    assert_eq!(names.len() + 1, found(&sidebar).len());
    // The list is at its end still, where a click goes to the row under the
    // pointer.
    let (_, [x0, y0, x1, y1]) = built[built.len() - 1];
    let middle = Point::new((x0 + x1) as f32 / 2.0, (y0 + y1) as f32 / 2.0);
    let last = *found(&sidebar).last().unwrap();
    let opened = sidebar.click(mouse::Button::Left, middle);
    assert!(opens(&opened, last), "{opened:?}");
}
