//! Draws an [`Article`]: how it opens, then a line for each section.

use super::{
    Action, Article, Section,
    pictures::{Picture, Unread},
    read::plain,
};
use crate::{
    design::{self, space},
    image_preview,
    table_layout::Columns,
    text_selection::{self, markdown_blocks},
    ui_controls::{self, FadeText, Icon},
};
use cosmic::{
    Element,
    iced::{
        Alignment, Length, Padding,
        alignment::Horizontal,
        widget::{
            Stack, scrollable,
            text::{LineHeight, Wrapping},
        },
    },
    widget::{
        self, Space, button,
        markdown::{self, Column, HeadingLevel, Item, Row, Settings, Text, Uri},
    },
};
use pulldown_cmark::Alignment as ColumnAlignment;
use std::ops::Range;

/// The column of headings, the room after them included, and what it is on a
/// page narrower than [`WIDE`].
const HEADINGS: f32 = 128.0;
const NARROW_HEADINGS: f32 = 112.0;
const WIDE: f32 = 560.0;
/// Above and below a section.
const SECTION_AIR: f32 = 5.0;
/// The ring around a picture that is hovered or has the keyboard.
const PICTURE_RING: u16 = 2;
/// The room a picture has before its size is known.
const PICTURE_ROOM: f32 = 120.0;

/// Where a section is pressed to fold it: its first line.
fn section_head() -> f32 {
    let line = LineHeight::default().to_absolute(design::TEXT_TRANSCRIPT.into());
    line.0 + 2.0 * SECTION_AIR
}

impl Article {
    /// The article on a page `width` wide.
    pub fn view(&self, width: f32) -> Element<'_, Action> {
        let page = Page {
            article: self,
            settings: design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT),
            headings: if width < WIDE {
                NARROW_HEADINGS
            } else {
                HEADINGS
            },
        };
        let outline = &self.outline;
        let mut parts = widget::column::with_capacity(2).spacing(space::M);
        if !outline.opening.is_empty() {
            let opening = page.items(&outline.opening);
            parts = parts.push(match &outline.label {
                Some(label) => page.under(heading(label, true), opening),
                None => widget::container(opening).padding([0.0, space::S]).into(),
            });
        }
        if !outline.sections.is_empty() {
            parts = parts.push(widget::column::with_children(
                outline
                    .sections
                    .iter()
                    .enumerate()
                    .map(|(index, section)| page.section(index, section))
                    .collect::<Vec<_>>(),
            ));
        }
        text_selection::scope(
            widget::container(parts)
                .width(Length::Fill)
                .max_width(design::READABLE_MEASURE + 2.0 * space::S),
        )
    }
}

/// An article as it is drawn at one width.
struct Page<'a> {
    article: &'a Article,
    settings: Settings,
    headings: f32,
}

impl<'a> Page<'a> {
    fn section(&self, index: usize, section: &'a Section) -> Element<'a, Action> {
        let open = section.whole || self.article.shows(index);
        let said = if open {
            self.items(&section.items)
        } else {
            // Set on the line it stands on once the section is open.
            FadeText::transcript(section.line.as_str())
                .line_height(LineHeight::default())
                .width(Length::Fill)
                .into()
        };
        let heading = heading(&section.label, open);
        if section.whole {
            return self.under(heading, said);
        }
        // The control over them is named by the heading.
        let row = self.under(ui_controls::decorative(heading), said);
        // The text lies over the control, so that a press on it selects and a
        // press beside it turns the section. The control stays in its place
        // when the section turns, and so keeps the keyboard.
        let turn = button::custom(
            widget::container(chevron(open))
                .width(Length::Fill)
                .height(section_head())
                .align_x(Horizontal::Right)
                .align_y(Alignment::Center),
        )
        .class(turn_class())
        .name(turn_name(&section.label, open))
        .padding([0.0, space::S])
        .width(Length::Fill)
        .height(if open {
            Length::Fixed(section_head())
        } else {
            Length::Fill
        })
        .on_press(Action::Turn(index));
        Stack::with_children([row]).push_under(turn).into()
    }

    /// `said` beside the `heading` it stands under.
    fn under(
        &self,
        heading: Element<'a, Action>,
        said: Element<'a, Action>,
    ) -> Element<'a, Action> {
        widget::row::with_capacity(3)
            .push(
                widget::container(heading)
                    .width(self.headings)
                    .padding(Padding::ZERO.right(space::M)),
            )
            .push(widget::container(said).width(Length::Fill))
            .push(Space::new().width(space::XS + f32::from(design::COMPACT_ICON_SIZE)))
            .padding([SECTION_AIR, space::S])
            .into()
    }

    fn items(&self, range: &Range<usize>) -> Element<'a, Action> {
        widget::column::with_children(
            self.article.items[range.clone()]
                .iter()
                .enumerate()
                .map(|(index, item)| markdown::item(self, self.settings, item, index))
                .collect::<Vec<_>>(),
        )
        .spacing(self.settings.spacing.0)
        .into()
    }

    /// The link to a picture that isn't shown, and why it isn't.
    fn unread(
        &self,
        settings: Settings,
        url: &'a Uri,
        alt: &Text,
        why: Unread,
    ) -> Element<'a, Action> {
        let link = markdown_blocks::paragraph(settings, alt, None, Action::Open);
        let mut said = widget::row::with_capacity(2)
            .push(design::caption(why.said()))
            .spacing(space::XS)
            .align_y(Alignment::Center);
        if why.may_pass() {
            said = said.push(
                ui_controls::button::quiet("Try again").on_press(Action::Reread(url.clone())),
            );
        }
        widget::column::with_capacity(2)
            .push(link)
            .push(said.wrap())
            .into()
    }

    fn table_row(
        &self,
        widths: &Columns,
        columns: &'a [Column],
        cells: impl Iterator<Item = &'a Vec<Item>>,
    ) -> Element<'a, Action> {
        widget::row::with_children(
            cells
                .zip(columns)
                .enumerate()
                .map(|(index, (items, column))| {
                    widths.cell(
                        index,
                        widget::container(markdown::view_with(items, self.settings, self))
                            .width(Length::Fill)
                            .align_x(match column.alignment {
                                ColumnAlignment::Center => Horizontal::Center,
                                ColumnAlignment::Right => Horizontal::Right,
                                ColumnAlignment::Left | ColumnAlignment::None => Horizontal::Left,
                            })
                            .padding(self.cell_padding()),
                    )
                })
                .collect::<Vec<_>>(),
        )
        .into()
    }

    fn cell_padding(&self) -> [f32; 2] {
        [self.settings.spacing.0 / 2.0, self.settings.spacing.0]
    }
}

impl<'a> markdown::Viewer<'a, Action, cosmic::Theme, cosmic::Renderer> for Page<'a> {
    fn on_link_click(url: Uri) -> Action {
        Action::Open(url)
    }

    fn heading(
        &self,
        settings: Settings,
        level: &'a HeadingLevel,
        text: &'a Text,
        index: usize,
    ) -> Element<'a, Action> {
        markdown_blocks::heading(settings, level, text, index, None, Action::Open)
    }

    fn paragraph(&self, settings: Settings, text: &Text) -> Element<'a, Action> {
        markdown_blocks::paragraph(settings, text, None, Action::Open)
    }

    fn task(&self, settings: Settings, done: bool) -> Element<'a, Action> {
        markdown_blocks::task(settings, done)
    }

    fn image(
        &self,
        settings: Settings,
        url: &'a Uri,
        _title: &'a str,
        alt: &Text,
    ) -> Element<'a, Action> {
        let name = plain(alt);
        let size = match self.article.pictures.get(url) {
            Some(Picture::Shown(handle)) => {
                let picture = button::custom(image_preview::image(handle.clone()))
                    .name(format!("Open {name} on GitHub"))
                    .class(ui_controls::control_style(false, None))
                    .padding(PICTURE_RING)
                    .on_press(Action::Open(url.clone()));
                return crate::interaction::tooltip(picture, name).into();
            }
            Some(Picture::Unread(why)) => return self.unread(settings, url, alt, *why),
            Some(Picture::Reading { size, .. }) => *size,
            None => None,
        };
        let room = match size {
            Some((width, height)) => image_preview::room(width, height),
            None => widget::container(Space::new())
                .width(Length::Fill)
                .height(PICTURE_ROOM)
                .class(design::surface(
                    Some(design::sunken),
                    [design::RADIUS_S; 4],
                    false,
                ))
                .into(),
        };
        let note = widget::container(FadeText::caption("Loading picture…"))
            .padding([0.0, space::S])
            .center(Length::Fill);
        widget::container(cosmic::iced::widget::stack![room, note])
            .padding(PICTURE_RING)
            .into()
    }

    fn code_block(
        &self,
        settings: Settings,
        language: Option<&'a str>,
        code: &'a str,
        _lines: &'a [Text],
    ) -> Element<'a, Action> {
        self.article
            .fences
            .view(settings, language, code, None, None)
    }

    fn rule(&self, _settings: Settings) -> Element<'a, Action> {
        design::horizontal_rule()
    }

    /// Columns are fitted to the room there is, as the chat's are.
    fn table(
        &self,
        settings: Settings,
        columns: &'a [Column],
        rows: &'a [Row],
    ) -> Element<'a, Action> {
        let address = columns.as_ptr() as usize;
        let Some(table) = self.article.outline.tables.get(&address) else {
            return markdown::table(self, settings, columns, rows);
        };
        let widths = Columns::new(
            &table.measures,
            settings.text_size.0,
            2.0 * self.cell_padding()[1],
        );
        let header = table.headed.then(|| {
            self.table_row(
                &widths,
                columns,
                columns.iter().map(|column| &column.header),
            )
        });
        let rows = rows
            .iter()
            .map(|row| self.table_row(&widths, columns, row.cells.iter()));
        let body = widths.body(widget::column::with_children(
            header.into_iter().chain(rows).collect::<Vec<_>>(),
        ));
        widths.fitted(
            widget::scrollable(body)
                .direction(scrollable::Direction::Horizontal(design::scrollbar()))
                .spacing(settings.spacing.0 / 2.0),
        )
    }
}

/// A section's heading, on the line of the text beside it and whole over an
/// `open` one.
fn heading(text: &str, open: bool) -> Element<'_, Action> {
    let muted = cosmic::theme::Text::Custom(design::muted_text);
    if open {
        design::transcript(text)
            .line_height(LineHeight::default())
            .class(muted)
            .wrapping(Wrapping::WordOrGlyph)
            .into()
    } else {
        FadeText::transcript(text)
            .line_height(LineHeight::default())
            .class(muted)
            .lines(2)
            .into()
    }
}

fn chevron<'a>(open: bool) -> Element<'a, Action> {
    widget::icon(
        if open {
            Icon::ChevronDown
        } else {
            Icon::ChevronRight
        }
        .into(),
    )
    .size(design::COMPACT_ICON_SIZE)
    .into()
}

/// What a press does to the section named `name`.
fn turn_name(name: &str, open: bool) -> String {
    format!("{} {name}", if open { "Collapse" } else { "Expand" })
}

/// A quiet control whose chevron stands back until a press would turn it.
fn turn_class() -> cosmic::theme::Button {
    let quiet = ui_controls::button::quiet_class();
    let cosmic::theme::Button::Custom {
        active,
        disabled,
        hovered,
        pressed,
    } = quiet
    else {
        return quiet;
    };
    cosmic::theme::Button::Custom {
        active: Box::new(move |focused, theme| {
            let style = active(focused, theme);
            button::Style {
                icon_color: if focused {
                    style.icon_color
                } else {
                    Some(design::muted_color(theme))
                },
                ..style
            }
        }),
        disabled,
        hovered,
        pressed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        settings::SyntaxTheme,
        ui_controls::accessibility_probe::{control_bounds, headless_renderer_in},
    };
    use cosmic::iced::{
        Color, Rectangle, Size,
        advanced::{
            mouse,
            renderer::{Headless as _, Style},
        },
        runtime::{UserInterface, user_interface::Cache},
    };

    const PAGE: Size = Size::new(640.0, 160.0);

    /// Where the article's only section is turned.
    fn turn(article: &Article) -> Rectangle {
        let controls = control_bounds(article.view(PAGE.width), PAGE.width);
        let [(name, bounds)] = &controls[..] else {
            panic!("one control: {controls:?}");
        };
        assert!(name.ends_with(" Testing"), "{name}");
        *bounds
    }

    /// The pixels of `area`, the article being drawn `down` the page and
    /// `scale` times as large.
    fn drawn(
        article: &Article,
        renderer: &mut cosmic::Renderer,
        area: Rectangle,
        scale: f32,
        down: f32,
    ) -> Vec<[u8; 4]> {
        let page = widget::container(article.view(PAGE.width)).padding(Padding::ZERO.top(down));
        let mut interface = UserInterface::build(page, PAGE, Cache::new(), renderer);
        interface.draw(
            renderer,
            &cosmic::Theme::dark(),
            &Style {
                text_color: Color::WHITE,
                ..Style::default()
            },
            mouse::Cursor::Unavailable,
        );
        let pixel = |length: f32| (length * scale) as usize;
        let size = Size::new(pixel(PAGE.width) as u32, pixel(PAGE.height) as u32);
        let pixels = renderer.screenshot(size, scale, Color::BLACK);
        let (pixels, _) = pixels.as_chunks::<4>();
        pixels
            .chunks_exact(size.width as usize)
            .skip(pixel(area.y + down))
            .take(pixel(area.height))
            .flat_map(|row| &row[pixel(area.x)..pixel(area.x + area.width)])
            .copied()
            .collect()
    }

    /// Opening a section shows more of it and moves nothing that was there,
    /// wherever on the screen's grid it lies.
    #[test]
    fn a_section_opens_without_moving_what_was_read() {
        let mut article = Article::new(SyntaxTheme::default(), false);
        article.show_now(
            "Opens it.\n\n## Testing\n\nRan every case. Twice, on both machines.",
            None,
        );
        let mut renderer = headless_renderer_in(cosmic::font::default());
        let folded = turn(&article);
        // Its heading, and as much of its text as is certain to be the first
        // sentence's.
        let read = Rectangle {
            width: space::S + HEADINGS + 80.0,
            ..folded
        };
        let mut looks = |article: &Article| {
            let mut looks = Vec::new();
            for scale in [1.0, 1.25, 1.5, 2.0] {
                for down in [0.0, 0.25, 0.5, 0.75] {
                    let look = drawn(article, &mut renderer, read, scale, down);
                    looks.push(((scale, down), look));
                }
            }
            looks
        };
        let before = looks(&article);
        assert!(before[0].1.iter().any(|pixel| pixel[..3] != [0, 0, 0]));

        assert_eq!(article.update(Action::Turn(0)), None);
        let open = turn(&article);
        assert_eq!((open.x, open.y), (folded.x, folded.y));
        for ((at, before), (_, after)) in before.into_iter().zip(looks(&article)) {
            let moved = before.iter().zip(&after).filter(|(a, b)| a != b).count();
            assert_eq!(moved, 0, "pixels, at scale and offset {at:?}");
        }
    }
}
