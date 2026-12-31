//! Compact, keyboard-accessible icon targets and the flat surface they share.

use std::borrow::Cow;

use cosmic::{
    Element,
    iced::{self, Length},
    widget,
};

use crate::{
    design::{self, Tone, space},
    interaction::{
        DisabledReason, TipBody, disabled_tooltip, tooltip, tooltip_above, tooltip_above_described,
        tooltip_described,
    },
};

/// How large an icon target is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Scale {
    /// A toolbar or row control.
    #[default]
    Regular,
    /// A control in a dense list, such as a source-control row: as tall as
    /// the row, with the row's leading glyph size.
    Dense,
    /// A control that belongs to a message rather than to a toolbar, drawn at
    /// caption scale.
    Compact,
}

impl Scale {
    fn target(self) -> f32 {
        match self {
            Self::Regular => design::PRIMARY_CONTROL_SIZE,
            Self::Dense => design::DENSE_ROW_HEIGHT,
            Self::Compact => design::COMPACT_CONTROL_SIZE,
        }
    }

    fn glyph(self) -> u16 {
        match self {
            Self::Regular => design::ROW_ICON_SIZE,
            Self::Dense => design::LEADING_ICON_SIZE,
            Self::Compact => design::COMPACT_ICON_SIZE,
        }
    }
}

/// A centered, fixed-size icon target with a quiet selected surface.
///
/// The label is its tooltip, and its title is its accessible name. The native button
/// underneath keeps keyboard focus, accessibility and the enabled cursor.
pub struct IconButton<'a, Message> {
    glyph: Glyph,
    label: TipBody<'a>,
    scale: Scale,
    selected: bool,
    /// Whether a toggle is on, announced as well as drawn; `None` for a
    /// command.
    pressed: Option<bool>,
    /// The accessible name, where it differs from the tooltip's title.
    name: Option<Cow<'a, str>>,
    /// What the tooltip says, and the description announces, while the
    /// control can't be pressed.
    disabled_reason: Option<Cow<'a, str>>,
    focus_stop: bool,
    tab_stop: bool,
    tone: Option<Tone>,
    /// Drawn on [`design::lift`] rather than the quiet surface.
    soft: bool,
    /// Whether the tooltip opens above the control rather than below it.
    tip_above: bool,
    /// Shared opacity handle for hover-revealed corner controls so their
    /// symbolic SVG glyphs fade smoothly on the GPU.
    fade: Option<super::Fade>,
    /// How far along what the control leads to is, from 0 to 1, drawn
    /// beneath the glyph.
    progress: Option<f32>,
    on_press: Option<Message>,
    id: Option<widget::Id>,
}

/// What an icon target draws.
enum Glyph {
    Icon(widget::icon::Handle),
    /// An [`activity_spinner`](super::activity_spinner) in this tone, for
    /// work under way.
    Activity(fn(&cosmic::Theme) -> iced::Color),
}

pub fn icon_button<'a, Message>(
    icon: impl Into<widget::icon::Handle>,
    label: impl Into<TipBody<'a>>,
) -> IconButton<'a, Message> {
    control(Glyph::Icon(icon.into()), label.into())
}

/// An icon target whose glyph is an activity spinner in `tone`, for a control
/// that stands for work still under way. The spinner keeps its own clock, so
/// the control asks nothing of the application while it turns. Without a
/// press message it dims as a disabled icon does.
pub fn activity_button<'a, Message>(
    tone: fn(&cosmic::Theme) -> iced::Color,
    label: impl Into<TipBody<'a>>,
) -> IconButton<'a, Message> {
    control(Glyph::Activity(tone), label.into())
}

fn control<'a, Message>(glyph: Glyph, label: TipBody<'a>) -> IconButton<'a, Message> {
    IconButton {
        glyph,
        label,
        scale: Scale::default(),
        selected: false,
        pressed: None,
        name: None,
        disabled_reason: None,
        focus_stop: false,
        tab_stop: true,
        tone: None,
        soft: false,
        tip_above: false,
        fade: None,
        progress: None,
        on_press: None,
        id: None,
    }
}

impl<'a, Message> IconButton<'a, Message> {
    /// A control without a press message is drawn and announced as disabled:
    /// whether it can be pressed and whether it looks pressable are one fact.
    pub fn on_press(mut self, message: Message) -> Self {
        self.on_press = Some(message);
        self
    }

    pub fn on_press_maybe(mut self, message: Option<Message>) -> Self {
        self.on_press = message;
        self
    }

    /// Lifts the control off the surface it sits on with
    /// a borderless [`design::lift`], as the composer's Send is: the
    /// one control there that stands for what pressing Enter does.
    pub fn soft(mut self) -> Self {
        self.soft = true;
        self
    }

    /// Opens the tooltip above the control, for one just over a surface that
    /// would cover it, such as a web page.
    pub fn tip_above(mut self) -> Self {
        self.tip_above = true;
        self
    }

    /// Keeps the control a Tab stop while it has no press message, for one
    /// disabled for a moment, such as while its action runs: the keyboard
    /// can land on it, read why from its tooltip, and stay until it is back.
    /// While disabled, its tooltip opens to the pointer and to focus, so its
    /// label should say why it is disabled then.
    pub fn focus_stop(mut self) -> Self {
        self.focus_stop = true;
        self
    }

    /// Whether Tab stops at the control, as it does by default. A chevron
    /// whose row folds as it does would otherwise be a second stop for one
    /// action.
    pub fn tab_stop(mut self, tab_stop: bool) -> Self {
        self.tab_stop = tab_stop;
        self
    }

    /// Marks the control as the current choice of its group.
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    /// Makes the control a toggle that is on while `pressed`: drawn as the
    /// selected control is, and announced as pressed, so a toggle with a
    /// fixed name reads differently in its two states. A toggle that is on
    /// still shows it, muted, while it can't be pressed.
    pub fn pressed(mut self, pressed: bool) -> Self {
        self.pressed = Some(pressed);
        self
    }

    /// The accessible name, for a toggle whose tooltip says what a press
    /// does ("Show all projects") while its name stays the same in either
    /// state, or one that also says what the control acts on ("Dismiss the
    /// offer for studio" for "Dismiss"). Defaults to the tooltip's title.
    pub fn name(mut self, name: impl Into<Cow<'a, str>>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Why the control can't be pressed while it has no press message: its
    /// tooltip says this instead of hiding, and it is the control's
    /// accessible description. Ignored while the control can be pressed.
    pub fn disabled_reason(mut self, reason: impl Into<Cow<'a, str>>) -> Self {
        self.disabled_reason = Some(reason.into());
        self
    }

    /// Draws the control at a dense list's scale, as tall as its rows.
    pub fn dense(mut self) -> Self {
        self.scale = Scale::Dense;
        self
    }

    /// Draws the control at caption scale, for a control that belongs to a
    /// message rather than to a toolbar.
    pub fn compact(mut self) -> Self {
        self.scale = Scale::Compact;
        self
    }

    /// Draws the glyph in `tone` instead of the neutral ink. A semantic tone
    /// is resolved from the drawing theme, so a row builder never locks the
    /// process-global theme to name a color.
    ///
    /// A tone says what something is, such as a notice's severity or a
    /// microphone that is listening, not that a toggle is on:
    /// [`Self::selected`] and [`Self::pressed`] show that with the selected
    /// fill, and an accent glyph beside it would set the toggle apart from
    /// every other one.
    pub fn tone(mut self, tone: impl Into<Tone>) -> Self {
        self.tone = Some(tone.into());
        self
    }

    pub fn id(mut self, id: widget::Id) -> Self {
        self.id = Some(id);
        self
    }

    /// Drives the glyph's GPU opacity from `fade`, for controls hosted inside
    /// [`super::corner_actions`].
    pub fn fade(mut self, fade: super::Fade) -> Self {
        self.fade = Some(fade);
        self
    }

    /// Draws a short muted line beneath the glyph, filled as far as
    /// `progress`, from 0 to 1, goes: for a control that leads to work under
    /// way, whose tooltip says what that is. The control's size, its glyph's
    /// place and its state stay as they are while the line comes and goes.
    pub fn progress(mut self, progress: Option<f32>) -> Self {
        self.progress = progress;
        self
    }

    /// Shows the chord bound to `action` beside the tooltip's title, read
    /// from the user's bindings, so the tooltip follows a rebind and says
    /// nothing for an action left unbound.
    pub fn shortcut(
        self,
        action: crate::workspace_widget::GlobalShortcut,
        shortcuts: &crate::settings::KeyboardShortcuts,
    ) -> Self {
        self.chord(crate::workspace_widget::primary_shortcut(action, shortcuts))
    }

    /// Shows `chord` beside the tooltip's title, for a key the control's own
    /// surface handles, such as Escape, or a binding outside the workspace's
    /// table. Prefer [`Self::shortcut`] for a workspace action.
    pub fn chord(mut self, chord: Option<impl Into<crate::interaction::KeyChord<'a>>>) -> Self {
        self.label = self.label.shortcut(chord);
        self
    }
}

impl<'a, Message: Clone + 'a> From<IconButton<'a, Message>> for Element<'a, Message> {
    fn from(control: IconButton<'a, Message>) -> Self {
        let IconButton {
            glyph,
            label,
            scale,
            selected,
            pressed,
            name,
            disabled_reason,
            focus_stop,
            tab_stop,
            tone,
            soft,
            tip_above,
            fade,
            progress,
            on_press,
            id,
        } = control;
        let enabled = on_press.is_some();
        // A disabled toggle that is on keeps its state in sight, as it is
        // still announced; a disabled choice of a group isn't one.
        let on = pressed == Some(true);
        let selected = (selected && enabled) || on;
        let glyph: Element<'a, Message> = match glyph {
            Glyph::Icon(icon) => match fade {
                Some(fade) => super::corner_actions::faded_icon(icon, scale.glyph(), fade),
                None => widget::icon(icon).size(scale.glyph()).into(),
            },
            // The spinner draws its own colour, so it takes the disabled
            // glyph's dimming here rather than from the button's style.
            Glyph::Activity(tone) => super::activity_spinner(
                f32::from(scale.glyph()),
                if enabled {
                    tone
                } else {
                    design::disabled_icon_color
                },
            ),
        };
        let name = name.unwrap_or_else(|| Cow::Owned(label.title().to_owned()));
        let content: Element<'a, Message> = widget::container(glyph)
            .class(design::transparent())
            .center(Length::Fill)
            .into();
        let content = match progress {
            Some(progress) => iced::widget::stack([content, progress_line(progress)]).into(),
            None => content,
        };
        let mut button = widget::button::custom(content)
            .name(name.clone())
            .selected(selected)
            .focus_stop(focus_stop)
            .tab_stop(tab_stop)
            .class(if soft {
                soft_control_style(selected, tone)
            } else {
                control_style(selected, tone)
            })
            .width(scale.target())
            .height(scale.target())
            .padding(0)
            .on_press_maybe(on_press);
        let titled = says_in_full(&name, label.title());
        let disabled_reason = DisabledReason::new(disabled_reason, enabled);
        if let Some(description) = disabled_reason
            .description(&name)
            .or_else(|| label.description().map(Cow::Owned))
        {
            button = button.description(description);
        }
        if let Some(id) = id {
            button = button.id(id);
        }
        let button: Element<'a, Message> = match pressed {
            Some(pressed) => crate::interaction::pressed(button, pressed),
            None => button.into(),
        };
        // The style answers the pointer by itself. A hover overlay around it
        // would lay a second tint on that one, and a hovered peer would read
        // as more chosen than the selected control.
        // A reason given for a disabled control is what its tooltip says
        // then; one kept a Tab stop says why through its label.
        disabled_reason.wrap(button, |button| {
            if focus_stop && !enabled {
                disabled_tooltip(button, label)
            } else if titled && tip_above {
                tooltip_above_described(button, label, "")
            } else if titled {
                tooltip_described(button, label, "")
            } else if tip_above {
                tooltip_above(button, label)
            } else {
                tooltip(button, label)
            }
        })
    }
}

/// How long and how thick the line under a control's glyph is, and how far
/// above the control's edge.
const PROGRESS_LENGTH: f32 = 14.0;
const PROGRESS_THICKNESS: f32 = 2.0;
const PROGRESS_INSET: f32 = 3.0;

/// The line [`IconButton::progress`] draws at the foot of its control.
fn progress_line<'a, Message: 'a>(progress: f32) -> Element<'a, Message> {
    let line = |length: f32, color: fn(&cosmic::Theme) -> iced::Color| {
        widget::container(widget::Space::new())
            .width(length)
            .height(PROGRESS_THICKNESS)
            .class(cosmic::theme::Container::custom(move |theme| {
                widget::container::Style {
                    background: Some(iced::Background::Color(color(theme))),
                    border: iced::Border {
                        radius: (PROGRESS_THICKNESS / 2.0).into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }
            }))
    };
    let track = line(PROGRESS_LENGTH, |theme| {
        design::faint_color(theme).scale_alpha(0.4)
    });
    let filled = line(
        PROGRESS_LENGTH * progress.clamp(0.0, 1.0),
        design::muted_icon_color,
    );
    widget::container(iced::widget::stack![track, filled])
        .center_x(Length::Fill)
        .align_y(iced::Alignment::End)
        .height(Length::Fill)
        .padding(iced::Padding::ZERO.bottom(PROGRESS_INSET))
        .into()
}

/// Whether `name` is `title` said in full: every word of the title in its
/// order, with others among them, as "Copy the command ls" is of "Copy
/// command". The title then tells a screen reader nothing more.
fn says_in_full(name: &str, title: &str) -> bool {
    let mut words = name.split_whitespace();
    title
        .split_whitespace()
        .all(|word| words.any(|said| said == word))
}

/// Independent toolbar commands, grouped by spacing without a selector surface.
pub fn toolbar_actions<'a, Message: 'a>(
    controls: Vec<Element<'a, Message>>,
) -> Element<'a, Message> {
    widget::container(widget::row::with_children(controls).align_y(iced::Alignment::Center))
        .padding(space::XXS)
        .into()
}

/// A connected mode selector using the same compact targets as toolbar actions.
/// Pass [`icon_button`] children; each retains its own focus and tooltip.
pub fn segmented_controls<'a, Message: 'a>(
    controls: Vec<Element<'a, Message>>,
) -> Element<'a, Message> {
    segmented_track(controls, space::XXS)
}

/// [`segmented_controls`] of [`IconButton::dense`] children on a line of
/// [`design::PRIMARY_CONTROL_SIZE`] controls: its track is as tall as they
/// are, so it doesn't make the line any taller.
pub fn inline_segmented_controls<'a, Message: 'a>(
    controls: Vec<Element<'a, Message>>,
) -> Element<'a, Message> {
    segmented_track(
        controls,
        (design::PRIMARY_CONTROL_SIZE - design::DENSE_ROW_HEIGHT) / 2.0,
    )
}

fn segmented_track<'a, Message: 'a>(
    controls: Vec<Element<'a, Message>>,
    inset: f32,
) -> Element<'a, Message> {
    widget::container(
        widget::row::with_children(controls)
            .spacing(space::XXS)
            .align_y(iced::Alignment::Center),
    )
    .padding(inset)
    .class(super::segmented_track_style(inset))
    .into()
}

/// The shell's flat control surface: no border, no fill until hovered.
///
/// Exposed so a surface that composes its own row - a transcript step, a
/// navigation entry - presses the same treatment as the icon controls beside
/// it instead of reaching for a stock button class.
pub fn control_style(selected: bool, tone: Option<Tone>) -> cosmic::theme::Button {
    styled_control(selected, tone, false)
}

/// [`control_style`] for an opaque media target (such as an inline picture)
/// whose content fills the button interior so a background focus fill would be
/// hidden beneath it: draws a subtle neutral edge outside the media on
/// keyboard focus (nothing after a pointer click) and never uses the accent.
pub fn media_control_style() -> cosmic::theme::Button {
    let appearance = |focused: bool, theme: &cosmic::Theme, fill: Option<iced::Color>| {
        let keyboard_focused = focused && !crate::interaction::pointer_pressed_last();
        let hc = theme.cosmic().is_high_contrast;
        widget::button::Style {
            background: fill.map(iced::Background::Color),
            outline_width: if keyboard_focused {
                if hc {
                    2.0 * design::BORDER_WIDTH
                } else {
                    design::BORDER_WIDTH
                }
            } else {
                0.0
            },
            outline_color: if keyboard_focused {
                design::focus_edge(theme)
            } else {
                iced::Color::TRANSPARENT
            },
            ..design::button_style()
        }
    };
    cosmic::theme::Button::Custom {
        active: Box::new(move |focused, theme| appearance(focused, theme, None)),
        disabled: Box::new(move |theme| appearance(false, theme, None)),
        hovered: Box::new(move |focused, theme| {
            appearance(focused, theme, Some(hover_fill(theme)))
        }),
        pressed: Box::new(move |focused, theme| {
            appearance(focused, theme, Some(pressed_fill(theme)))
        }),
    }
}

/// [`control_style`] with a resting outline, for a control set among text
/// that would otherwise read as more text, such as a chip inside a row.
pub fn outlined_control_style(selected: bool) -> cosmic::theme::Button {
    styled_control(selected, None, true)
}

fn styled_control(selected: bool, tone: Option<Tone>, outlined: bool) -> cosmic::theme::Button {
    let appearance = move |focused: bool, theme: &cosmic::Theme| {
        let component = &theme.current_container().component;
        let border = if outlined {
            widget::button::Style {
                border_width: design::BORDER_WIDTH,
                border_color: component.divider.into(),
                ..design::button_style()
            }
        } else {
            design::button_style()
        };
        let keyboard_focused = focused && !crate::interaction::pointer_pressed_last();
        // Selection gives the control its quiet fill; keyboard focus gives an
        // unselected control a distinct neutral fill (and brightens its glyph)
        // or a subtle neutral edge on an already-selected control. Pointer
        // clicks never leave a focus ring behind.
        focus_ring(
            widget::button::Style {
                background: selected.then(|| iced::Background::Color(selected_fill(theme))),
                icon_color: Some(match tone {
                    Some(tone) => tone.resolve(theme),
                    None if selected || keyboard_focused => component.on.into(),
                    None => design::muted_icon_color(theme),
                }),
                ..border
            },
            focused,
            theme,
        )
    };
    cosmic::theme::Button::Custom {
        active: Box::new(appearance),
        // Selected while disabled is only a toggle that is on: its state
        // stays in sight at a hover's strength, below an enabled selection.
        disabled: Box::new(move |theme| widget::button::Style {
            icon_color: Some(design::disabled_icon_color(theme)),
            background: selected.then(|| iced::Background::Color(hover_fill(theme))),
            ..appearance(false, theme)
        }),
        hovered: Box::new(move |focused, theme| {
            let component = &theme.current_container().component;
            let base = appearance(focused, theme);
            widget::button::Style {
                background: base
                    .background
                    .or_else(|| Some(iced::Background::Color(hover_fill(theme)))),
                icon_color: Some(tone.map_or(component.on.into(), |tone| tone.resolve(theme))),
                ..base
            }
        }),
        pressed: Box::new(move |focused, theme| widget::button::Style {
            background: Some(iced::Background::Color(pressed_fill(theme))),
            ..appearance(focused, theme)
        }),
    }
}

/// How far a selected soft control's fill leans toward its tone, or toward
/// the ink when it has none, beyond the soft lift it rests on.
const SOFT_SELECTED_TINT: f32 = 0.18;

/// An icon control on [`design::lift`], borderless, deepening under the
/// pointer as the composer's other soft controls do. Selected, as an armed
/// Stop is, its fill leans toward its tone, so the state reads in the body
/// and not the glyph alone. Keyboard focus rings it.
pub fn soft_control_style(selected: bool, tone: Option<Tone>) -> cosmic::theme::Button {
    let appearance = move |focused: bool, theme: &cosmic::Theme, fill: iced::Color| {
        let component = &theme.current_container().component;
        let fill = if selected {
            let toward = tone.map_or(component.on.into(), |tone| tone.resolve(theme));
            design::layered(
                fill,
                iced::Color {
                    a: SOFT_SELECTED_TINT,
                    ..toward
                },
            )
        } else {
            fill
        };
        focus_ring(
            widget::button::Style {
                background: Some(iced::Background::Color(fill)),
                icon_color: Some(tone.map_or(component.on.into(), |tone| tone.resolve(theme))),
                ..design::button_style()
            },
            focused,
            theme,
        )
    };
    cosmic::theme::Button::Custom {
        active: Box::new(move |focused, theme| appearance(focused, theme, design::lift(theme))),
        disabled: Box::new(move |theme| widget::button::Style {
            icon_color: Some(design::disabled_icon_color(theme)),
            ..appearance(false, theme, design::lift_disabled(theme))
        }),
        hovered: Box::new(move |focused, theme| {
            appearance(focused, theme, design::lift_hovered(theme))
        }),
        pressed: Box::new(move |focused, theme| {
            appearance(focused, theme, design::lift_pressed(theme))
        }),
    }
}

/// A chip that opens what it names, such as a file attached to a message.
/// At rest it keeps the sunken face of a chip that does nothing, so the two
/// read alike; under the pointer and when pressed it deepens as a control
/// does, and keyboard focus rings it.
pub fn sunken_control_style() -> cosmic::theme::Button {
    let appearance = |focused: bool, theme: &cosmic::Theme, over: Option<iced::Color>| {
        let fill = over.map_or_else(
            || design::sunken(theme),
            |over| design::mix(design::sunken(theme), over, over.a),
        );
        focus_ring(
            widget::button::Style {
                background: Some(iced::Background::Color(fill)),
                border_radius: design::RADIUS_S.into(),
                ..design::button_style()
            },
            focused,
            theme,
        )
    };
    cosmic::theme::Button::Custom {
        active: Box::new(move |focused, theme| appearance(focused, theme, None)),
        disabled: Box::new(move |theme| appearance(false, theme, None)),
        hovered: Box::new(move |focused, theme| {
            appearance(focused, theme, Some(hover_fill(theme)))
        }),
        pressed: Box::new(move |focused, theme| {
            appearance(focused, theme, Some(pressed_fill(theme)))
        }),
    }
}

/// A control floating over content that scrolls beneath it, such as the
/// jump to a transcript's latest activity: an opaque raised pill with a
/// hairline edge, so the rows passing under it never show through. Disabled,
/// it keeps its surface and mutes its label, rather than turning into bare
/// text over the content.
pub fn floating_control_style() -> cosmic::theme::Button {
    let appearance = |focused: bool, theme: &cosmic::Theme, fill: iced::Color| {
        focus_ring(
            widget::button::Style {
                background: Some(iced::Background::Color(fill)),
                border_radius: (design::COMPACT_CONTROL_SIZE).into(),
                border_width: design::BORDER_WIDTH,
                border_color: design::hairline(theme),
                text_color: Some(theme.current_container().component.on.into()),
                icon_color: Some(theme.current_container().component.on.into()),
                ..design::button_style()
            },
            focused,
            theme,
        )
    };
    cosmic::theme::Button::Custom {
        active: Box::new(move |focused, theme| appearance(focused, theme, design::raised(theme))),
        disabled: Box::new(move |theme| widget::button::Style {
            text_color: Some(design::disabled_color(theme)),
            ..appearance(false, theme, design::raised(theme))
        }),
        hovered: Box::new(move |focused, theme| {
            appearance(
                focused,
                theme,
                design::mix(
                    design::raised(theme),
                    hover_fill(theme),
                    hover_fill(theme).a,
                ),
            )
        }),
        pressed: Box::new(move |focused, theme| {
            appearance(
                focused,
                theme,
                design::mix(
                    design::raised(theme),
                    pressed_fill(theme),
                    pressed_fill(theme).a,
                ),
            )
        }),
    }
}

/// The fill of the selected control in a group: the chosen tab or view, or
/// a toggle that is on.
///
/// The fill is the surface's ink, translucent, so it reads on whichever
/// surface the control sits on: the pane, a segmented control's track or a
/// popover. COSMIC's own selected color is opaque and is made for a
/// component's fill; a light theme lifts that nearly white fill with a white
/// overlay, which left a selected control in a popover or a segmented
/// control the color of the surface under it. On a dark component this
/// matches COSMIC's; on a dark pane it is quieter than COSMIC's was, as the
/// sidebar's selected rows are.
pub fn selected_fill(theme: &cosmic::Theme) -> iced::Color {
    design::chosen_fill(theme)
}

/// The fill of a hovered control that is not selected: about half the
/// selected fill, which still answers the pointer while a hovered peer never reads as
/// a second selection.
pub fn hover_fill(theme: &cosmic::Theme) -> iced::Color {
    design::ink_tint(theme, design::pointed_tint(theme))
}

/// The track of a segmented control: recessed into the surface it sits on
/// by a hover's step. The selected segment's tint lays over it, so the
/// chosen one is the strongest of the group on a light pane as on a dark
/// one. The component fill it used to be is lighter than a light pane, and a
/// selected segment's ink tint brought it back to the pane's own shade.
#[cfg(test)]
pub fn segment_track_fill(theme: &cosmic::Theme) -> iced::Color {
    design::ink_tint(theme, design::pointed_tint(theme))
}

/// The fill of a control held down by the pointer.
pub fn pressed_fill(theme: &cosmic::Theme) -> iced::Color {
    design::ink_tint(theme, design::pressed_tint(theme))
}

/// How far a [`focus_ring`] reaches outside its control's bounds: the
/// control's border and then the outline past it. A widget that clips what
/// it draws to a control's bounds clips this much further out, or the ring
/// loses its edges.
pub const FOCUS_RING_REACH: f32 = design::BORDER_WIDTH * 2.0;

/// The layer to clip `bounds` to when a focused control in it may sit at
/// its edge: out as far as the control's ring reaches, within `viewport`.
pub fn ring_clip(bounds: iced::Rectangle, viewport: &iced::Rectangle) -> Option<iced::Rectangle> {
    bounds.expand(FOCUS_RING_REACH).intersection(viewport)
}

/// `style` with the shell's keyboard focus treatment: nothing after a pointer
/// press; on a quiet control, a soft neutral fill distinct from hover and
/// selection (plus a neutral edge in high contrast); on an already-filled or
/// selected control, a subtle neutral edge outside the control. Never draws an
/// accent-colored outline.
pub fn focus_ring(
    style: widget::button::Style,
    focused: bool,
    theme: &cosmic::Theme,
) -> widget::button::Style {
    if !focused || crate::interaction::pointer_pressed_last() {
        return style;
    }
    if style.background.is_none() {
        let hc = theme.cosmic().is_high_contrast;
        widget::button::Style {
            background: Some(iced::Background::Color(design::focus_fill(theme))),
            outline_width: if hc { design::BORDER_WIDTH } else { 0.0 },
            outline_color: if hc {
                design::focus_edge(theme)
            } else {
                iced::Color::TRANSPARENT
            },
            ..style
        }
    } else {
        widget::button::Style {
            outline_width: design::BORDER_WIDTH,
            outline_color: design::focus_edge(theme),
            ..style
        }
    }
}

/// `style`, a chosen row's, with the line around it a high-contrast theme
/// asks for ([`design::chosen_edge`]), inside the row if it can sit flush with
/// the edge of its scroll area. The keyboard's ring replaces it.
pub(crate) fn chosen_ring(
    style: widget::button::Style,
    inside: bool,
    theme: &cosmic::Theme,
) -> widget::button::Style {
    let Some(edge) = design::chosen_edge(theme) else {
        return style;
    };
    if inside {
        widget::button::Style {
            border_width: design::BORDER_WIDTH,
            border_color: edge,
            ..style
        }
    } else {
        widget::button::Style {
            outline_width: design::BORDER_WIDTH,
            outline_color: edge,
            ..style
        }
    }
}

/// [`focus_ring`] drawn inside the control when an edge is needed, for one
/// that can sit flush with the edge of its scroll area, as a header pinned to
/// the top does: that edge would clip an outline drawn outside the control.
pub fn focus_ring_within(
    style: widget::button::Style,
    focused: bool,
    theme: &cosmic::Theme,
) -> widget::button::Style {
    if !focused || crate::interaction::pointer_pressed_last() {
        return style;
    }
    if style.background.is_none() {
        let hc = theme.cosmic().is_high_contrast;
        widget::button::Style {
            background: Some(iced::Background::Color(design::focus_fill(theme))),
            border_width: if hc {
                design::BORDER_WIDTH
            } else {
                style.border_width
            },
            border_color: if hc {
                design::focus_edge(theme)
            } else {
                style.border_color
            },
            ..style
        }
    } else {
        widget::button::Style {
            border_width: design::BORDER_WIDTH,
            border_color: design::focus_edge(theme),
            ..style
        }
    }
}

/// The height of the count [`counted`] pins to a control.
const COUNT_HEIGHT: f32 = 14.0;

/// `control` with `count` pinned to its top-right corner as an accent pill:
/// how many things behind it want the user, such as paused automations.
/// Drawn over the control rather than beside it, so a toolbar keeps its
/// rhythm and the control never moves as the count comes and goes. The
/// pill takes no input and is hidden from assistive technology; presses and
/// hovers reach the control. At zero no
/// pill is drawn. Say the count in the control's own name.
pub fn counted<'a, Message: 'a>(
    control: impl Into<Element<'a, Message>>,
    count: usize,
) -> Element<'a, Message> {
    let control = control.into();
    // Always a stack, so a count arriving or clearing keeps the control's
    // widget state and keyboard focus rather than rebuilding it.
    if count == 0 {
        return iced::widget::Stack::with_children(vec![control]).into();
    }
    let label = if count > 99 {
        "99+".to_owned()
    } else {
        count.to_string()
    };
    let pill = super::count_pill(
        label,
        super::CountShape {
            height: COUNT_HEIGHT,
            text_size: 9.5,
            font: design::heading_font(),
            inset: 1.5,
            ring: None,
        },
        |theme| {
            (
                design::accent_color(theme),
                Some(super::on_accent_color(theme)),
            )
        },
    );
    // The control is the stack's first layer, which sizes it, so the pill
    // sits inside the control's top-right corner, clear of its centred glyph.
    iced::widget::Stack::with_children(vec![
        control,
        widget::container(super::decorative(pill))
            .align_x(iced::Alignment::End)
            .align_y(iced::Alignment::Start)
            .width(Length::Fill)
            .height(Length::Fill)
            .into(),
    ])
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A control that fills what clips it, such as a pinned header's
    /// project row, keeps its whole ring: the outline drawn outside its
    /// bounds is inside the clip, until the viewport itself ends.
    #[test]
    fn a_ring_clip_holds_the_whole_ring_of_a_control_that_fills_it() {
        let bounds =
            iced::Rectangle::new(iced::Point::new(10.0, 40.0), iced::Size::new(200.0, 28.0));
        let viewport = iced::Rectangle::new(iced::Point::ORIGIN, iced::Size::new(400.0, 400.0));
        let ring = bounds.expand(design::BORDER_WIDTH * 2.0);
        assert_eq!(
            ring_clip(bounds, &viewport).and_then(|clip| clip.intersection(&ring)),
            Some(ring)
        );
        let short = iced::Rectangle::new(iced::Point::ORIGIN, iced::Size::new(400.0, 50.0));
        assert_eq!(
            ring_clip(bounds, &short),
            bounds.expand(FOCUS_RING_REACH).intersection(&short)
        );
        assert!(
            ring_clip(
                bounds,
                &iced::Rectangle::new(iced::Point::new(0.0, 100.0), iced::Size::new(10.0, 10.0))
            )
            .is_none()
        );
    }

    #[test]
    fn focus_shows_on_a_selected_control_as_well_as_a_resting_one() {
        for theme in [
            cosmic::Theme::dark(),
            cosmic::Theme::light(),
            cosmic::Theme::dark_hc(),
            cosmic::Theme::light_hc(),
        ] {
            let hc = theme.cosmic().is_high_contrast;
            let focus_bg = Some(iced::Background::Color(design::focus_fill(&theme)));
            for selected in [false, true] {
                let cosmic::theme::Button::Custom { active, .. } = control_style(selected, None)
                else {
                    panic!("a custom style");
                };
                let (rest, focused) = (active(false, &theme), active(true, &theme));
                assert_eq!(rest.outline_width, 0.0, "selected: {selected}");
                assert_ne!(
                    focused.outline_color,
                    design::accent_color(&theme),
                    "never draw an accent focus outline"
                );
                if selected {
                    assert!(
                        focused.outline_width > 0.0,
                        "selected control gets neutral edge"
                    );
                    assert_eq!(focused.outline_color, design::focus_edge(&theme));
                } else {
                    assert_eq!(focused.background, focus_bg);
                    assert_eq!(focused.outline_width > 0.0, hc);
                    if hc {
                        assert_eq!(focused.outline_color, design::focus_edge(&theme));
                    }
                }
            }
        }
    }

    /// A selected soft control, as an armed Stop is, is told apart by its
    /// body, which leans toward its tone, not by its glyph alone.
    #[test]
    fn a_selected_soft_control_fills_toward_its_tone() {
        let theme = cosmic::Theme::dark();
        let tone = Some(Tone::Themed(design::destructive_color));
        let fill = |selected| {
            let cosmic::theme::Button::Custom { active, .. } = soft_control_style(selected, tone)
            else {
                panic!("a custom style");
            };
            match active(false, &theme).background {
                Some(iced::Background::Color(color)) => color,
                other => panic!("a solid fill, not {other:?}"),
            }
        };
        let (rest, armed) = (fill(false), fill(true));
        assert_eq!(rest, design::lift(&theme));
        let red = design::destructive_color(&theme);
        let distance = |color: iced::Color| {
            (color.r - red.r).abs() + (color.g - red.g).abs() + (color.b - red.b).abs()
        };
        assert!(
            distance(armed) < distance(rest),
            "{armed:?} leans toward {red:?}"
        );
    }

    /// A control pressed from the keyboard that goes disabled, as Refresh
    /// does while its check runs, has the keyboard when it is back.
    #[test]
    fn a_control_keeps_the_keyboard_as_it_is_disabled_and_enabled() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{
            Layout, layout,
            widget::{
                Operation, Tree,
                operation::{self, Outcome, focusable},
            },
        };
        use std::sync::{Arc, Mutex};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let id = widget::Id::new("refresh");
        let control = |enabled: bool| -> Element<'static, ()> {
            icon_button(crate::ui_controls::Icon::Refresh, "Check now")
                .id(id.clone())
                .focus_stop()
                .on_press_maybe(enabled.then_some(()))
                .into()
        };
        let run = |element: &mut Element<'static, ()>,
                   tree: &mut Tree,
                   mut operation: Box<dyn Operation>| {
            let node = element.as_widget_mut().layout(
                tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(100.0, 100.0)),
            );
            loop {
                element.as_widget_mut().operate(
                    tree,
                    Layout::new(&node),
                    &renderer,
                    operation.as_mut(),
                );
                match operation.finish() {
                    Outcome::Chain(next) => operation = next,
                    _ => break,
                }
            }
        };
        let mut element = control(true);
        let mut tree = Tree::new(&element);
        run(
            &mut element,
            &mut tree,
            Box::new(focusable::focus(id.clone())),
        );
        for enabled in [false, true] {
            let mut element = control(enabled);
            tree.diff(element.as_widget_mut());
            let found: Arc<Mutex<Option<widget::Id>>> = Arc::default();
            let sink = Arc::clone(&found);
            run(
                &mut element,
                &mut tree,
                Box::new(operation::map(focusable::find_focused(), move |id| {
                    *sink.lock().unwrap() = Some(id);
                })),
            );
            assert_eq!(
                *found.lock().unwrap(),
                Some(id.clone()),
                "enabled: {enabled}"
            );
        }
    }

    /// A ring drawn inside a control, as a pinned header's is, stays while the
    /// control is disabled, as one outside it does.
    #[test]
    fn a_ring_inside_a_control_stays_while_it_is_disabled() {
        use cosmic::iced::advanced::{
            Layout, Renderer as _, layout, mouse,
            renderer::{Headless, Style},
            widget::{Tree, operation::focusable},
        };
        use cosmic::iced::{Color, Rectangle, Size};

        const WINDOW: Size<u32> = Size::new(60, 30);
        let window = Size::new(WINDOW.width as f32, WINDOW.height as f32);
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let id = widget::Id::new("header");
        let mut edge = |enabled: bool, focused: bool| {
            let mut header: Element<'_, ()> = widget::button::custom(widget::Space::new())
                .class(crate::sidebar::pinning_row_style(false))
                .id(id.clone())
                .width(Length::Fill)
                .height(Length::Fill)
                .on_press_maybe(enabled.then_some(()))
                .into();
            let mut tree = Tree::new(header.as_widget());
            let node = header.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, window),
            );
            let layout = Layout::new(&node);
            if focused {
                header.as_widget_mut().operate(
                    &mut tree,
                    layout,
                    &renderer,
                    &mut focusable::focus::<()>(id.clone()),
                );
            }
            renderer.reset(Rectangle::with_size(window));
            header.as_widget().draw(
                &tree,
                &mut renderer,
                &cosmic::Theme::dark(),
                &Style::default(),
                layout,
                mouse::Cursor::Unavailable,
                &Rectangle::with_size(window),
            );
            let pixels = renderer.screenshot(WINDOW, 1.0, Color::BLACK);
            let at = 4 * (WINDOW.height / 2 * WINDOW.width) as usize;
            [pixels[at], pixels[at + 1], pixels[at + 2]]
        };
        let ring = edge(true, true);
        assert_ne!(ring, [0, 0, 0]);
        assert_eq!(edge(false, true), ring);
        assert_eq!(edge(false, false), [0, 0, 0]);
    }

    /// Disabled between a press and its release, a control forgets the
    /// press: a later release over it, of a press elsewhere, isn't its own.
    #[test]
    fn a_control_disabled_while_pressed_forgets_the_press() {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, mouse, widget::Tree};
        use cosmic::iced::{Event, Point, Rectangle, Size};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(100.0, 100.0));
        let mut tree: Option<Tree> = None;
        let mut send = |enabled: bool, event: mouse::Event| {
            let mut element: Element<'_, ()> =
                icon_button(crate::ui_controls::Icon::Refresh, "Check now")
                    .on_press_maybe(enabled.then_some(()))
                    .into();
            let tree = tree.get_or_insert_with(|| Tree::new(&element));
            tree.diff(element.as_widget_mut());
            let node = element.as_widget_mut().layout(
                tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            let cursor = mouse::Cursor::Available(node.bounds().center());
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                tree,
                &Event::Mouse(event),
                Layout::new(&node),
                cursor,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            messages.len()
        };
        let pressed = mouse::Event::ButtonPressed(mouse::Button::Left);
        let released = mouse::Event::ButtonReleased(mouse::Button::Left);
        assert_eq!(send(true, pressed), 0);
        assert_eq!(send(false, released), 0);
        assert_eq!(send(true, released), 0);
        assert_eq!(send(true, pressed) + send(true, released), 1);
    }

    /// A selected control sits on the pane, on a segmented control's track
    /// or on a popover, which is the component fill. In every theme its fill
    /// stands apart from each of them, clearly more than a hovered peer's,
    /// and a press shows more than either.
    #[test]
    fn a_selected_control_stands_apart_from_every_surface_it_sits_on() {
        use crate::settings::AppTheme;
        let over = |surface: iced::Color, fill: iced::Color| design::mix(surface, fill, fill.a);
        let system = cosmic::Theme::dark();
        for app_theme in AppTheme::ALL {
            let theme = crate::theme::resolve_theme(app_theme, &system);
            let container = theme.current_container();
            for surface in [container.base.into(), container.component.base.into()] {
                let lift = |fill| design::contrast(over(surface, fill), surface);
                let (hovered, selected, pressed) = (
                    lift(hover_fill(&theme)),
                    lift(selected_fill(&theme)),
                    lift(pressed_fill(&theme)),
                );
                let name = app_theme.label();
                assert!(
                    selected >= 1.2,
                    "{name} selected on {surface:?}: {selected}"
                );
                assert!(hovered >= 1.08, "{name} hovered on {surface:?}: {hovered}");
                assert!(
                    selected > hovered * 1.08 && pressed > selected,
                    "{name} on {surface:?}: hovered {hovered}, selected {selected}, pressed {pressed}"
                );
            }
        }
    }

    /// The accessible node a lone control publishes.
    fn published(element: Element<'static, ()>) -> iced_accessibility::accesskit::Node {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut element = element;
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(100.0, 100.0)),
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .map(|node| node.node().clone())
            .find(|node| node.label().is_some())
            .expect("a named control")
    }

    /// A toggle keeps its name in both states while its tooltip says what a
    /// press does, and announces whether it is on.
    #[test]
    fn a_toggle_keeps_its_name_and_announces_its_state() {
        use iced_accessibility::accesskit::Toggled;
        for (pressed, tip, toggled) in [
            (false, "Show projects needing attention", Toggled::False),
            (true, "Show all projects", Toggled::True),
        ] {
            let node = published(
                icon_button(crate::ui_controls::Icon::Attention, tip)
                    .name("Show projects needing attention")
                    .pressed(pressed)
                    .on_press(())
                    .into(),
            );
            assert_eq!(node.label(), Some("Show projects needing attention"));
            assert_eq!(node.toggled(), Some(toggled), "pressed: {pressed}");
        }
        let disabled = published(
            icon_button(crate::ui_controls::Icon::Attention, "Show all projects")
                .name("Show projects needing attention")
                .pressed(true)
                .into(),
        );
        assert_eq!(disabled.toggled(), Some(Toggled::True), "disabled and on");
        let command = published(
            icon_button(crate::ui_controls::Icon::Refresh, "Check now")
                .on_press(())
                .into(),
        );
        assert_eq!(command.toggled(), None, "a command is not a toggle");
    }

    /// A tooltip shorter than the control's name is not read after it; one
    /// that says something else is.
    #[test]
    fn a_name_that_says_the_tooltip_in_full_is_not_followed_by_it() {
        for (tip, name, description) in [
            ("Dismiss", "Dismiss the offer for studio", None),
            ("Copy command", "Copy the command ls", None),
            (
                "Show all projects",
                "Show projects needing attention",
                Some("Show all projects"),
            ),
        ] {
            for above in [false, true] {
                let control = icon_button(crate::ui_controls::Icon::Close, tip)
                    .name(name)
                    .on_press(());
                let control = if above { control.tip_above() } else { control };
                let node = published(control.into());
                assert_eq!(node.label(), Some(name));
                assert_eq!(node.description(), description, "{name}");
            }
        }
    }

    /// A disabled control's reason is its description, and only while it
    /// can't be pressed; a reason that repeats the name isn't said twice.
    #[test]
    fn a_disabled_reason_describes_the_control_only_while_disabled() {
        let reason = "Wait for the GitHub write to finish";
        let control = |enabled: bool| {
            published(
                icon_button(crate::ui_controls::Icon::Delete, "Delete draft comment")
                    .disabled_reason(reason)
                    .on_press_maybe(enabled.then_some(()))
                    .into(),
            )
        };
        assert_eq!(control(false).label(), Some("Delete draft comment"));
        assert_eq!(control(false).description(), Some(reason));
        assert_eq!(control(true).description(), None);
        let busy = published(
            activity_button(design::muted_color, "Opening agent…")
                .disabled_reason("Opening agent…")
                .into(),
        );
        assert_eq!(busy.label(), Some("Opening agent…"));
        assert_eq!(busy.description(), None);
    }

    /// The style's hover fill is the only tint a hovered control takes: a
    /// hover overlay around it would stack a second on it, and a hovered
    /// peer would outweigh the selected control.
    #[test]
    fn an_icon_button_answers_the_pointer_with_one_tint() {
        for enabled in [false, true] {
            let element: Element<'static, ()> =
                icon_button(crate::ui_controls::Icon::Refresh, "Check now")
                    .on_press_maybe(enabled.then_some(()))
                    .into();
            let tree = cosmic::iced::advanced::widget::Tree::new(&element);
            assert!(
                !crate::interaction::has_hover_overlay(&tree),
                "enabled: {enabled}"
            );
        }
    }

    /// On a segmented control's track, the selected segment is the darkest
    /// of the group on a light surface and the lightest on a dark one: never
    /// the shade of the surface around the track, which read as a gap.
    #[test]
    fn a_selected_segment_is_the_strongest_step_of_its_track() {
        use crate::settings::AppTheme;
        let over = |surface: iced::Color, fill: iced::Color| design::mix(surface, fill, fill.a);
        let system = cosmic::Theme::dark();
        for app_theme in AppTheme::ALL {
            let theme = crate::theme::resolve_theme(app_theme, &system);
            let container = theme.current_container();
            let name = app_theme.label();
            for pane in [container.base.into(), container.component.base.into()] {
                let track = over(pane, segment_track_fill(&theme));
                let (hovered, selected) = (
                    over(track, hover_fill(&theme)),
                    over(track, selected_fill(&theme)),
                );
                let from_pane = |color| design::contrast(color, pane);
                assert!(
                    from_pane(track) > 1.0,
                    "{name}: the track is set into {pane:?}"
                );
                assert!(
                    from_pane(selected) > from_pane(hovered) * 1.05
                        && from_pane(hovered) > from_pane(track),
                    "{name} on {pane:?}: track {track:?}, hovered {hovered:?}, selected {selected:?}"
                );
                assert!(
                    design::contrast(selected, track) >= 1.2,
                    "{name}: selected stands off its track"
                );
            }
        }
    }

    #[test]
    fn only_selection_draws_the_selected_fill() {
        for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
            let selected_fill = Some(iced::Background::Color(selected_fill(&theme)));
            let focus_fill = Some(iced::Background::Color(design::focus_fill(&theme)));
            assert_ne!(focus_fill, selected_fill);
            for selected in [false, true] {
                let cosmic::theme::Button::Custom {
                    active, hovered, ..
                } = control_style(selected, None)
                else {
                    panic!("a custom style");
                };
                let expected_rest = if selected { selected_fill } else { None };
                assert_eq!(active(false, &theme).background, expected_rest);
                // Keyboard focus on a quiet control uses its own neutral fill,
                // distinct from selection and hover, with no accent outline.
                let expected_focused = if selected { selected_fill } else { focus_fill };
                assert_eq!(active(true, &theme).background, expected_focused);
                let hover = hovered(false, &theme).background;
                assert!(hover.is_some());
                assert_ne!(hover, focus_fill);
                assert_eq!(
                    hover == selected_fill,
                    selected,
                    "a hovered peer is not selected"
                );
            }
        }
    }

    #[test]
    fn pointer_click_draws_no_focus_cue_until_the_keyboard_moves() {
        use cosmic::iced::advanced::{clipboard, layout, widget::Tree};
        use cosmic::iced::{Event, Point, Rectangle, Size, keyboard, mouse};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(100.0, 100.0));
        let mut element: Element<'_, ()> =
            crate::interaction::window_input(widget::Space::new().width(100).height(100), true);
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut send = |event: Event| {
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &event,
                cosmic::iced::advanced::Layout::new(&node),
                mouse::Cursor::Available(Point::new(10.0, 10.0)),
                &renderer,
                &mut clipboard::Null,
                &mut cosmic::iced::advanced::Shell::new(&mut messages),
                &viewport,
            );
        };
        let theme = cosmic::Theme::dark();
        send(Event::Mouse(mouse::Event::ButtonPressed(
            mouse::Button::Left,
        )));
        assert!(crate::interaction::pointer_pressed_last());
        for selected in [false, true] {
            let cosmic::theme::Button::Custom { active, .. } = control_style(selected, None) else {
                panic!("a custom style");
            };
            let rest = active(false, &theme);
            let after_click = active(true, &theme);
            assert_eq!(after_click.background, rest.background);
            assert_eq!(after_click.outline_width, 0.0);
            assert_eq!(after_click.border_width, rest.border_width);
        }
        let tab = keyboard::Key::Named(keyboard::key::Named::Tab);
        send(Event::Keyboard(keyboard::Event::KeyPressed {
            key: tab.clone(),
            modified_key: tab,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        }));
        assert!(!crate::interaction::pointer_pressed_last());
        let cosmic::theme::Button::Custom { active, .. } = control_style(false, None) else {
            panic!("a custom style");
        };
        assert_eq!(
            active(true, &theme).background,
            Some(iced::Background::Color(design::focus_fill(&theme)))
        );
    }
}
