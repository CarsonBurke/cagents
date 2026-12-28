//! Draws an [`Article`]: how it opens, then a line for each section.

use super::{Action, Article, Section, arrange::is_pictured, read::plain};
use crate::{
    design::{self, space},
    picture_grid,
    table_layout::Columns,
    text_selection::{self, markdown_blocks},
    ui_controls::{self, FadeText, Icon},
};
use cosmic::{
    Element,
    iced::{
        self, Alignment, Length, Padding,
        alignment::Horizontal,
        widget::{
            Stack, scrollable,
            text::{LineHeight, Shaping, Wrapping},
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
/// The widest pictures are drawn, two beside each other or one alone, and
/// the tallest one is.
const PICTURES: f32 = 2.0 * design::READABLE_MEASURE;
const TALLEST_PICTURE: f32 = 720.0;
/// Above and below a section.
const SECTION_AIR: f32 = 5.0;

/// Where a section is pressed to fold it: its first line.
fn section_head() -> f32 {
    let line = LineHeight::default().to_absolute(design::text_transcript().into());
    line.0 + 2.0 * SECTION_AIR
}

impl Article {
    /// The article on a page `width` wide.
    pub fn view(&self, width: f32) -> Element<'_, Action> {
        let page = Page {
            article: self,
            settings: design::markdown_settings(
                &cosmic::theme::active(),
                design::text_transcript(),
            ),
            headings: if width < WIDE {
                NARROW_HEADINGS
            } else {
                HEADINGS
            },
        };
        let outline = &self.outline;
        let mut parts = widget::column::with_capacity(2).spacing(space::M);
        if !outline.opening.is_empty() {
            let label = outline.label.as_deref().map(|label| heading(label, true));
            parts = parts.push(page.said(label, &outline.opening));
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
        text_selection::scope(widget::container(parts).width(Length::Fill))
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
        let heading = heading(&section.label, open);
        if section.whole {
            return self.said(Some(heading), &section.items);
        }
        // The control over them is named by the heading.
        let heading = ui_controls::decorative(heading);
        let row = if open {
            self.said(Some(heading), &section.items)
        } else {
            // Set on the line it stands on once the section is open, letter
            // for letter as that is.
            let line = FadeText::transcript(section.line.as_str())
                .line_height(LineHeight::default())
                .font(self.settings.style.font)
                .shaping(Shaping::Advanced)
                .width(Length::Fill);
            self.under(heading, line.into())
        };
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
        Stack::with_children([row])
            .push_under(measured(turn))
            .into()
    }

    /// The items at `range` under `heading`: words in the column beside it,
    /// and pictures beneath both, across the page.
    fn said(
        &self,
        mut heading: Option<Element<'a, Action>>,
        range: &Range<usize>,
    ) -> Element<'a, Action> {
        let items = &self.article.items[range.clone()];
        let labelled = heading.is_some();
        let mut parts = widget::column::with_capacity(1);
        let mut rest = items;
        // A heading stands on a line of its own over a picture.
        let mut starts = labelled;
        while starts || !rest.is_empty() {
            starts = false;
            let words = rest
                .iter()
                .position(|item| self.stands_alone(item))
                .unwrap_or(rest.len());
            let (said, after) = rest.split_at(words);
            if !said.is_empty() || heading.is_some() {
                parts = parts.push(if labelled {
                    let heading = heading.take().unwrap_or_else(|| Space::new().into());
                    self.under(heading, self.items(said))
                } else {
                    measured(widget::container(self.items(said)).padding([0.0, space::S]))
                });
            }
            let pictures = after
                .iter()
                .take_while(|item| matches!(item, Item::Image { .. }))
                .count()
                // A table stands alone.
                .max(usize::from(!after.is_empty()));
            let (pictures, after) = after.split_at(pictures);
            if let Some(first) = pictures.first() {
                let shown = match first {
                    Item::Table { columns, rows } => self.pictured_table(columns, rows),
                    _ => picture_grid::grid(
                        pictures
                            .iter()
                            .map(|item| markdown::item(self, self.settings, item, 0))
                            .collect(),
                        Some(picture_grid::least_width(None)),
                        space::M,
                    ),
                };
                parts = parts.push(
                    widget::container(shown)
                        .width(Length::Fill)
                        .max_width(PICTURES + 2.0 * space::S)
                        .padding([SECTION_AIR, space::S]),
                );
            }
            rest = after;
        }
        parts.into()
    }

    /// Whether `item` is given the page's width: a picture, or a table that
    /// sets some beside each other.
    fn stands_alone(&self, item: &Item) -> bool {
        matches!(item, Item::Image { .. } | Item::Table { .. })
            && is_pictured(item, &self.article.outline.tables)
    }

    /// A table that sets pictures beside each other, a column too narrow to
    /// judge them in: what each row says, then its pictures, each under the
    /// name of its column.
    fn pictured_table(&self, columns: &'a [Column], rows: &'a [Row]) -> Element<'a, Action> {
        let tables = &self.article.outline.tables;
        let pictured = |cell: &[Item]| cell.iter().any(|item| is_pictured(item, tables));
        // Pictures may stand in the row that would name the columns.
        let unnamed = columns.iter().any(|column| pictured(&column.header));
        let first = unnamed.then(|| {
            columns
                .iter()
                .map(|column| &column.header)
                .collect::<Vec<_>>()
        });
        let rows = first
            .into_iter()
            .chain(rows.iter().map(|row| row.cells.iter().collect()));
        let mut parts = widget::column::with_capacity(rows.size_hint().0).spacing(space::S);
        for cells in rows {
            let mut pictures = Vec::new();
            for (column, cell) in columns.iter().zip(cells) {
                if cell.is_empty() {
                    continue;
                }
                // A picture's own words may be its column's.
                let told = matches!(
                    (&cell[..], &column.header[..]),
                    ([Item::Image { alt, .. }], [Item::Paragraph(name)])
                        if plain(alt).eq_ignore_ascii_case(plain(name).trim())
                );
                let name = (!unnamed && !told && !column.header.is_empty())
                    .then(|| markdown::view_with(&column.header, self.settings, self));
                let said = widget::column::with_capacity(2)
                    .push_maybe(name)
                    .push(markdown::view_with(cell, self.settings, self))
                    .spacing(space::XS);
                if pictured(cell) {
                    pictures.push(said.into());
                } else {
                    parts = parts.push(measured(said));
                }
            }
            if !pictures.is_empty() {
                parts = parts.push(picture_grid::grid(
                    pictures,
                    Some(picture_grid::least_width(None)),
                    space::M,
                ));
            }
        }
        parts.into()
    }

    /// `said` beside the `heading` it stands under.
    fn under(
        &self,
        heading: Element<'a, Action>,
        said: Element<'a, Action>,
    ) -> Element<'a, Action> {
        let row = widget::row::with_capacity(3)
            .push(
                widget::container(heading)
                    .width(self.headings)
                    .padding(Padding::ZERO.right(space::M)),
            )
            .push(widget::container(said).width(Length::Fill))
            .push(Space::new().width(space::XS + f32::from(design::COMPACT_ICON_SIZE)))
            .padding([SECTION_AIR, space::S]);
        measured(row)
    }

    fn items(&self, items: &'a [Item]) -> Element<'a, Action> {
        widget::column::with_children(
            items
                .iter()
                .enumerate()
                .map(|(index, item)| markdown::item(self, self.settings, item, index))
                .collect::<Vec<_>>(),
        )
        .spacing(self.settings.spacing.0)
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
                    let said = markdown::view_with(items, self.settings, self);
                    widths.cell(
                        index,
                        widget::container(markdown_blocks::table_cell(index, said))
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

    /// A picture as large as there is room for, beneath its name, which opens
    /// where it is from.
    fn image(
        &self,
        settings: Settings,
        url: &'a Uri,
        _title: &'a str,
        alt: &Text,
    ) -> Element<'a, Action> {
        let said = plain(alt);
        let Some(picture) = self.article.picture(url) else {
            return self.paragraph(settings, alt);
        };
        let picture = widget::container(
            iced::widget::image(picture.clone())
                .width(Length::Shrink)
                .height(Length::Shrink)
                .content_fit(iced::ContentFit::Contain),
        )
        .max_height(TALLEST_PICTURE);
        let name = if said.is_empty() {
            "Picture"
        } else {
            said.as_str()
        };
        let picture = button::custom(picture)
            .class(ui_controls::media_control_style())
            .padding(0)
            .name(name.to_owned())
            .on_press(Action::Open(url.clone()));
        widget::column::with_capacity(2)
            .push_maybe((!said.is_empty()).then(|| design::caption(said)))
            .push(picture)
            .spacing(space::XS)
            .into()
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

    fn list_item(
        &self,
        number: Option<u64>,
        bullet: &'a markdown::Bullet,
        contents: Element<'a, Action>,
    ) -> Element<'a, Action> {
        markdown_blocks::list_item(number, bullet, contents)
    }

    fn table_cell(&self, column: usize, contents: Element<'a, Action>) -> Element<'a, Action> {
        markdown_blocks::table_cell(column, contents)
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
            return markdown_blocks::table(markdown::table(self, settings, columns, rows));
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
        markdown_blocks::table(
            widths.fitted(
                widget::scrollable(body)
                    .direction(scrollable::Direction::Horizontal(design::scrollbar()))
                    .spacing(settings.spacing.0 / 2.0),
            ),
        )
    }
}

/// `content` no wider than text is read at, on a page that may be.
fn measured<'a>(content: impl Into<Element<'a, Action>>) -> Element<'a, Action> {
    widget::container(content)
        .width(Length::Fill)
        .max_width(design::READABLE_MEASURE + 2.0 * space::S)
        .into()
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
        widget::image::Handle,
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

    /// Where each of the controls named `names` is, `article` being `width`
    /// wide.
    fn places(article: &Article, width: f32, names: &[&str]) -> Vec<Rectangle> {
        let controls = control_bounds(article.view(width), width);
        names
            .iter()
            .map(|name| {
                controls
                    .iter()
                    .find(|(control, _)| control == name)
                    .unwrap_or_else(|| panic!("{name} among {controls:?}"))
                    .1
            })
            .collect()
    }

    /// Two pictures as reviews are given them: in a table's cells, one with
    /// words of its own and one named by its column.
    #[test]
    fn a_pair_is_beside_each_other_only_where_each_is_large() {
        let addresses = ["https://example.com/a.png", "https://example.com/b.png"];
        let mut article = Article::new(SyntaxTheme::default(), false);
        article.show_pictured_now(
            &format!(
                "Opens it.\n\n## Screenshots\n\n| Before | After |\n| --- | --- |\n| <img alt=\"The old list\" src=\"{}\" width=\"300\"> | <img alt=\"After\" src=\"{}\"> |\n\nThe list.",
                addresses[0], addresses[1]
            ),
            None,
            addresses
                .map(|address| {
                    let picture = Handle::from_rgba(1200, 800, vec![0; 1200 * 800 * 4]);
                    (address.to_owned(), picture)
                })
                .into(),
        );
        let names = ["The old list", "After"];
        let wide = places(&article, 1000.0, &names);
        assert!(wide[0].width > 400.0 && wide[1].width > 400.0, "{wide:?}");
        assert!(wide[1].x > wide[0].x + wide[0].width, "{wide:?}");

        let narrow = places(&article, 600.0, &names);
        assert!(narrow[0].width > 500.0, "{narrow:?}");
        assert_eq!(narrow[1].x, narrow[0].x);
        assert!(narrow[1].y > narrow[0].y + narrow[0].height, "{narrow:?}");
    }

    /// Opening a section shows more of it and moves nothing that was there,
    /// wherever on the screen's grid it lies. The line starts with a pair of
    /// letters that kerning draws together.
    #[test]
    fn a_section_opens_without_moving_what_was_read() {
        let mut article = Article::new(SyntaxTheme::default(), false);
        article.show_now(
            "Opens it.\n\n## Testing\n\nToday every case ran. Twice, on both machines.\n\n```sh\nmise run test\n```",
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
