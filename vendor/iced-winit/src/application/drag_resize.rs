use cursor_icon::CursorIcon;
use winit::window::ResizeDirection;

#[cfg(any(
    all(
        unix,
        not(target_vendor = "apple"),
        not(target_os = "android"),
        not(target_os = "emscripten"),
    ),
    target_os = "windows",
))]
const DRAG_RESIZE_SUPPORTED: bool = true;

#[cfg(not(any(
    all(
        unix,
        not(target_vendor = "apple"),
        not(target_os = "android"),
        not(target_os = "emscripten"),
    ),
    target_os = "windows",
)))]
const DRAG_RESIZE_SUPPORTED: bool = false;

/// What the resize border makes of a window event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Border {
    /// The event goes on to the application.
    Pass,
    /// The pointer came onto the border or along it to another edge or
    /// corner, whose cursor this is, or off it (`None`). The event still goes
    /// on to the application, so that it knows where the pointer is; while
    /// the pointer is on the border, the window shows the border's cursor.
    Crossed(Option<CursorIcon>),
    /// A press that starts a resize, which the application does not see.
    Consumed,
}

/// What the border does with one window event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Nothing: the event is not the border's.
    Pass,
    /// The pointer came onto the border, moved along it to another edge or
    /// corner, or left it for content (`None`). The window shows the cursor
    /// of where it now is; the event still reaches the application.
    Cross(Option<ResizeDirection>),
    /// A press on the border starts a resize from there, and the application
    /// does not see it.
    Resize(ResizeDirection),
}

impl Step {
    fn border(self) -> Border {
        match self {
            Step::Pass => Border::Pass,
            Step::Cross(direction) => Border::Crossed(direction.map(|on| {
                resize_direction_cursor_icon(Some(on))
            })),
            Step::Resize(_) => Border::Consumed,
        }
    }
}

/// Where on the border the pointer last was, if it was on it.
#[derive(Debug, Default)]
struct Tracker {
    direction: Option<ResizeDirection>,
}

impl Tracker {
    /// What the border does with `event`, given the resize direction at a
    /// position in the window, and whether the pointer is over a scroller,
    /// which takes its press even where it lies under the border. So a
    /// scrollbar can lie against the window's edge, which still resizes
    /// beside the rest of its rail. A touch has no pointer over anything
    /// before it lands.
    ///
    /// Only a press is ever kept from the application. A motion that crossed
    /// the border used to be consumed too, which left the application's
    /// pointer where it was before that motion: content the pointer came to
    /// rest on just past the border showed no hover until the pointer moved
    /// again (#3205).
    fn step(
        &mut self,
        event: &winit::event::WindowEvent,
        over_scroller: bool,
        direction_at: impl Fn(
            winit::dpi::PhysicalPosition<f64>,
        ) -> Option<ResizeDirection>,
    ) -> Step {
        match event {
            // Only a mouse has a cursor to show on the border: a touch is
            // located by its own press. Entering the window places the
            // pointer without a motion, so an entry counts as one: the
            // pointer can come in over the border, and a resize hands it
            // back on the edge it dragged. Leaving the window changes
            // nothing, so a pointer that comes back where it left keeps the
            // cursor it had.
            winit::event::WindowEvent::PointerEntered {
                position,
                kind: winit::event::PointerKind::Mouse,
                ..
            }
            | winit::event::WindowEvent::PointerMoved {
                position,
                source: winit::event::PointerSource::Mouse,
                ..
            } => {
                let direction = direction_at(*position);
                if direction == self.direction {
                    return Step::Pass;
                }
                self.direction = direction;
                Step::Cross(direction)
            }
            winit::event::WindowEvent::PointerButton {
                state: winit::event::ElementState::Pressed,
                button:
                    button @ (winit::event::ButtonSource::Mouse(
                        winit::event::MouseButton::Left,
                    )
                    | winit::event::ButtonSource::Touch { .. }),
                primary: true,
                position,
                ..
            } => {
                // The press is located by its own position, not the last
                // motion: the window state can change under a still
                // pointer.
                let mouse =
                    matches!(button, winit::event::ButtonSource::Mouse(_));
                match direction_at(*position) {
                    Some(direction)
                        if mouse
                            && over_scroller
                            && yields_to_scroller(
                                resize_direction_cursor_icon(Some(direction)),
                            ) =>
                    {
                        Step::Pass
                    }
                    Some(direction) => Step::Resize(direction),
                    None => Step::Pass,
                }
            }
            _ => Step::Pass,
        }
    }
}

/// If supported by winit, returns a closure that implements cursor resize support.
/// It takes whether the pointer is over a scroller.
///
/// `resize_border` is in logical pixels. It is scaled by the window's current
/// scale factor on every event, so the border follows the window between
/// outputs of different scales.
pub fn event_func(
    window: &dyn winit::window::Window,
    resize_border: f64,
) -> Option<
    Box<
        dyn FnMut(
            &dyn winit::window::Window,
            &winit::event::WindowEvent,
            bool,
        ) -> Border,
    >,
> {
    if DRAG_RESIZE_SUPPORTED {
        let mut tracker = Tracker::default();

        Some(Box::new(
            move |window: &dyn winit::window::Window,
                  window_event: &winit::event::WindowEvent,
                  over_scroller: bool|
                  -> Border {
                let border_size = resize_border * window.scale_factor();
                let step = tracker.step(window_event, over_scroller, |position| {
                    resize_direction(window, position, border_size)
                });
                match step {
                    Step::Pass => {}
                    Step::Cross(direction) => window.set_cursor(
                        resize_direction_cursor_icon(direction).into(),
                    ),
                    Step::Resize(direction) => {
                        let _res = window.drag_resize_window(direction);
                    }
                }
                step.border()
            },
        ))
    } else {
        None
    }
}

/// The window edges the application may resize from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Edges {
    left: bool,
    right: bool,
    top: bool,
    bottom: bool,
}

impl Edges {
    const ALL: Self = Self {
        left: true,
        right: true,
        top: true,
        bottom: true,
    };
}

/// The resize direction under `position`, if that point lies on an edge the
/// application may resize from.
fn resize_direction(
    window: &dyn winit::window::Window,
    position: winit::dpi::PhysicalPosition<f64>,
    border_size: f64,
) -> Option<ResizeDirection> {
    cursor_resize_direction(
        window.surface_size(),
        position,
        border_size,
        resizable_edges(window)?,
    )
}

/// A maximized or fullscreen window has no resizable edge. On Wayland, an
/// edge the compositor reports as tiled borders another part of its layout:
/// xdg-shell asks clients not to offer resizing there, and doing so would take
/// presses from content that reaches that edge, such as a scrollbar.
fn resizable_edges(window: &dyn winit::window::Window) -> Option<Edges> {
    if window.is_decorated()
        || window.is_maximized()
        || window.fullscreen().is_some()
    {
        return None;
    }

    #[cfg(wayland_platform)]
    {
        use winit::platform::wayland::WindowExtWayland;

        if let Some(state) = window.window_state() {
            return wayland_edges(state);
        }
    }

    Some(Edges::ALL)
}

#[cfg(wayland_platform)]
fn wayland_edges(
    state: cctk::sctk::reexports::csd_frame::WindowState,
) -> Option<Edges> {
    use cctk::sctk::reexports::csd_frame::WindowState;

    if state.intersects(WindowState::MAXIMIZED | WindowState::FULLSCREEN) {
        return None;
    }
    let edges = Edges {
        left: !state.contains(WindowState::TILED_LEFT),
        right: !state.contains(WindowState::TILED_RIGHT),
        top: !state.contains(WindowState::TILED_TOP),
        bottom: !state.contains(WindowState::TILED_BOTTOM),
    };
    (edges.left || edges.right || edges.top || edges.bottom).then_some(edges)
}

/// Get the cursor icon that corresponds to the resize direction.
fn resize_direction_cursor_icon(
    resize_direction: Option<ResizeDirection>,
) -> CursorIcon {
    match resize_direction {
        Some(resize_direction) => match resize_direction {
            ResizeDirection::East => CursorIcon::EResize,
            ResizeDirection::North => CursorIcon::NResize,
            ResizeDirection::NorthEast => CursorIcon::NeResize,
            ResizeDirection::NorthWest => CursorIcon::NwResize,
            ResizeDirection::South => CursorIcon::SResize,
            ResizeDirection::SouthEast => CursorIcon::SeResize,
            ResizeDirection::SouthWest => CursorIcon::SwResize,
            ResizeDirection::West => CursorIcon::WResize,
        },
        None => CursorIcon::Default,
    }
}

/// Whether the part of the border with this cursor leaves a scroller its
/// press: an edge does, which goes on beside the scroller, and a corner does
/// not, as the window resizes both ways only from there.
pub(crate) fn yields_to_scroller(cursor: CursorIcon) -> bool {
    matches!(
        cursor,
        CursorIcon::EResize
            | CursorIcon::NResize
            | CursorIcon::SResize
            | CursorIcon::WResize
    )
}

/// Identifies resize direction based on cursor position, window dimensions
/// and the edges that may be resized.
#[allow(clippy::similar_names)]
fn cursor_resize_direction(
    win_size: winit::dpi::PhysicalSize<u32>,
    position: winit::dpi::PhysicalPosition<f64>,
    border_size: f64,
    edges: Edges,
) -> Option<ResizeDirection> {
    enum XDirection {
        West,
        East,
        Default,
    }

    enum YDirection {
        North,
        South,
        Default,
    }

    let xdir = if edges.left && position.x < border_size {
        XDirection::West
    } else if edges.right && position.x > (win_size.width as f64 - border_size)
    {
        XDirection::East
    } else {
        XDirection::Default
    };

    let ydir = if edges.top && position.y < border_size {
        YDirection::North
    } else if edges.bottom
        && position.y > (win_size.height as f64 - border_size)
    {
        YDirection::South
    } else {
        YDirection::Default
    };

    Some(match xdir {
        XDirection::West => match ydir {
            YDirection::North => ResizeDirection::NorthWest,
            YDirection::South => ResizeDirection::SouthWest,
            YDirection::Default => ResizeDirection::West,
        },

        XDirection::East => match ydir {
            YDirection::North => ResizeDirection::NorthEast,
            YDirection::South => ResizeDirection::SouthEast,
            YDirection::Default => ResizeDirection::East,
        },

        XDirection::Default => match ydir {
            YDirection::North => ResizeDirection::North,
            YDirection::South => ResizeDirection::South,
            YDirection::Default => return None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::dpi::{PhysicalPosition, PhysicalSize};

    const SIZE: PhysicalSize<u32> = PhysicalSize::new(1920, 1200);
    const BORDER: f64 = 8.0;

    fn at(x: f64, y: f64, edges: Edges) -> Option<ResizeDirection> {
        cursor_resize_direction(
            SIZE,
            PhysicalPosition::new(x, y),
            BORDER,
            edges,
        )
    }

    #[test]
    fn a_floating_window_resizes_from_every_edge_and_corner() {
        let edges = Edges::ALL;
        assert_eq!(at(1915.0, 600.0, edges), Some(ResizeDirection::East));
        assert_eq!(at(3.0, 600.0, edges), Some(ResizeDirection::West));
        assert_eq!(at(900.0, 3.0, edges), Some(ResizeDirection::North));
        assert_eq!(at(900.0, 1196.0, edges), Some(ResizeDirection::South));
        assert_eq!(at(1915.0, 1196.0, edges), Some(ResizeDirection::SouthEast));
        assert_eq!(at(3.0, 3.0, edges), Some(ResizeDirection::NorthWest));
        assert_eq!(at(1900.0, 600.0, edges), None);
    }

    /// The border's step for each event, on a floating window.
    fn steps(events: &[winit::event::WindowEvent]) -> Vec<(Step, Border)> {
        let mut tracker = Tracker::default();
        events
            .iter()
            .map(|event| {
                let step = tracker.step(event, false, |position| {
                    cursor_resize_direction(SIZE, position, BORDER, Edges::ALL)
                });
                (step, step.border())
            })
            .collect()
    }

    fn moved(x: f64, y: f64) -> winit::event::WindowEvent {
        winit::event::WindowEvent::PointerMoved {
            device_id: None,
            position: PhysicalPosition::new(x, y),
            primary: true,
            source: winit::event::PointerSource::Mouse,
        }
    }

    fn entered(x: f64, y: f64) -> winit::event::WindowEvent {
        winit::event::WindowEvent::PointerEntered {
            device_id: None,
            position: PhysicalPosition::new(x, y),
            primary: true,
            kind: winit::event::PointerKind::Mouse,
        }
    }

    fn left() -> winit::event::WindowEvent {
        winit::event::WindowEvent::PointerLeft {
            device_id: None,
            position: None,
            primary: true,
            kind: winit::event::PointerKind::Mouse,
        }
    }

    fn pressed(
        x: f64,
        y: f64,
        button: winit::event::ButtonSource,
    ) -> winit::event::WindowEvent {
        winit::event::WindowEvent::PointerButton {
            device_id: None,
            state: winit::event::ElementState::Pressed,
            position: PhysicalPosition::new(x, y),
            primary: true,
            button,
        }
    }

    fn finger() -> winit::event::FingerId {
        winit::event::FingerId::from_raw(0)
    }

    /// A motion that crosses the border reaches the application, which so
    /// knows where the pointer came to rest: one consumed as it left the
    /// border kept the application's pointer on the border, and the content
    /// it came to rest on showed no hover (#3205).
    #[test]
    fn a_motion_across_the_border_reaches_the_application() {
        use ResizeDirection::{North, NorthWest};
        use Step::{Cross, Pass};

        assert_eq!(
            steps(&[
                moved(3.0, 3.0),
                moved(4.0, 4.0),
                moved(900.0, 3.0),
                moved(120.0, 204.0),
                moved(121.0, 204.0),
            ]),
            [
                (Cross(Some(NorthWest)), Border::Crossed(Some(CursorIcon::NwResize))),
                (Pass, Border::Pass),
                (Cross(Some(North)), Border::Crossed(Some(CursorIcon::NResize))),
                (Cross(None), Border::Crossed(None)),
                (Pass, Border::Pass),
            ]
        );
    }

    /// A mouse press on a scroller under an edge is the scroller's, while one
    /// beside it on the same edge resizes, as a touch does. The corner
    /// resizes even over a scroller that ends there.
    #[test]
    fn a_scroller_under_the_border_keeps_its_press() {
        use winit::event::{ButtonSource, MouseButton};

        let step_at = |y, over_scroller, button| {
            Tracker::default().step(
                &pressed(1915.0, y, button),
                over_scroller,
                |position| {
                    cursor_resize_direction(SIZE, position, BORDER, Edges::ALL)
                },
            )
        };
        let step = |over_scroller, button| step_at(600.0, over_scroller, button);
        let left = ButtonSource::Mouse(MouseButton::Left);
        assert_eq!(step(true, left.clone()), Step::Pass);
        assert_eq!(
            step_at(f64::from(SIZE.height) - 3.0, true, left.clone()),
            Step::Resize(ResizeDirection::SouthEast)
        );
        assert_eq!(step(false, left), Step::Resize(ResizeDirection::East));
        let touch = ButtonSource::Touch {
            finger_id: finger(),
            force: None,
        };
        assert_eq!(step(true, touch), Step::Resize(ResizeDirection::East));
    }

    /// Entering the window places the pointer without a motion: an entry
    /// onto the border shows its cursor, and one where the pointer left
    /// keeps the cursor it had, as when a resize hands the pointer back on
    /// the edge it dragged.
    #[test]
    fn an_entry_onto_the_border_is_on_it() {
        use ResizeDirection::East;
        use Step::{Cross, Pass};

        assert_eq!(
            steps(&[
                entered(1915.0, 600.0),
                left(),
                entered(1915.0, 600.0),
                left(),
                entered(900.0, 600.0),
            ]),
            [
                (Cross(Some(East)), Border::Crossed(Some(CursorIcon::EResize))),
                (Pass, Border::Pass),
                (Pass, Border::Pass),
                (Pass, Border::Pass),
                (Cross(None), Border::Crossed(None)),
            ]
        );
    }

    /// Only a left-button or touch press on the border starts a resize and is
    /// kept from the application. A press just past the border, another
    /// button, and a touch moving over the border all reach it.
    #[test]
    fn only_a_press_on_the_border_is_kept_from_the_application() {
        use ResizeDirection::{SouthEast, West};
        use Step::{Pass, Resize};
        use winit::event::{ButtonSource, MouseButton, PointerSource};

        let left_button = ButtonSource::Mouse(MouseButton::Left);
        let touch = ButtonSource::Touch {
            finger_id: finger(),
            force: None,
        };
        assert_eq!(
            steps(&[
                pressed(3.0, 600.0, left_button.clone()),
                pressed(12.0, 600.0, left_button.clone()),
                pressed(3.0, 600.0, ButtonSource::Mouse(MouseButton::Right)),
                pressed(1915.0, 1196.0, touch.clone()),
                pressed(1900.0, 1180.0, touch),
                winit::event::WindowEvent::PointerMoved {
                    device_id: None,
                    position: PhysicalPosition::new(3.0, 600.0),
                    primary: true,
                    source: PointerSource::Touch {
                        finger_id: finger(),
                        force: None,
                    },
                },
            ]),
            [
                (Resize(West), Border::Consumed),
                (Pass, Border::Pass),
                (Pass, Border::Pass),
                (Resize(SouthEast), Border::Consumed),
                (Pass, Border::Pass),
                (Pass, Border::Pass),
            ]
        );
    }

    #[test]
    fn a_tiled_edge_leaves_its_border_to_the_content() {
        let right_tiled = Edges {
            right: false,
            ..Edges::ALL
        };
        // A scrollbar at the right edge keeps its presses.
        assert_eq!(at(1915.0, 600.0, right_tiled), None);
        // The corner falls back to the edge that is still free.
        assert_eq!(
            at(1915.0, 1196.0, right_tiled),
            Some(ResizeDirection::South)
        );
        assert_eq!(at(3.0, 600.0, right_tiled), Some(ResizeDirection::West));

        let tiled = Edges {
            left: false,
            right: false,
            top: false,
            bottom: false,
        };
        for (x, y) in [(1915.0, 600.0), (3.0, 3.0), (900.0, 1196.0)] {
            assert_eq!(at(x, y, tiled), None);
        }
    }

    #[cfg(wayland_platform)]
    #[test]
    fn wayland_states_map_to_resizable_edges() {
        use cctk::sctk::reexports::csd_frame::WindowState;

        assert_eq!(wayland_edges(WindowState::empty()), Some(Edges::ALL));
        assert_eq!(wayland_edges(WindowState::ACTIVATED), Some(Edges::ALL));
        assert_eq!(
            wayland_edges(WindowState::TILED_RIGHT | WindowState::TILED_TOP),
            Some(Edges {
                right: false,
                top: false,
                ..Edges::ALL
            })
        );
        assert_eq!(wayland_edges(WindowState::TILED), None);
        assert_eq!(wayland_edges(WindowState::MAXIMIZED), None);
        assert_eq!(wayland_edges(WindowState::FULLSCREEN), None);
    }
}
