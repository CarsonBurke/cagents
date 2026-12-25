//! Where a link leads, shown while the pointer is on it, as a browser does in
//! the corner of its window.
//!
//! Only a link whose address the program gave apart from its text needs this.
//! `url` spells every address in ASCII, with an international host in
//! punycode, so a character is a cell and a look-alike host shows as one.
use super::{Face, TerminalGeometry, font, links::Link};
use cosmic::{
    Renderer, Theme,
    iced::{
        Border, Color, Pixels, Point, Rectangle, Shadow, Size,
        advanced::{Renderer as _, renderer, text},
        alignment,
    },
};

/// The most rows an address may cover, enough for the longest host name in a
/// terminal of 80 columns.
const MAX_ROWS: usize = 4;

/// The address in at most `limit` characters. The host decides who is reached,
/// and the end of it who owns it, so that is the last part to go. A user name
/// or password is left out: it is private, and `https://example.com@host/`
/// reads as another host.
pub(super) fn address(url: &url::Url, limit: usize) -> String {
    let mut url = url.clone();
    // These refuse only addresses that have neither, such as a file's.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let whole = url.as_str();
    if whole.len() <= limit {
        return whole.to_owned();
    }
    let host_end = whole.len() - url[url::Position::BeforePath..].len();
    let kept = limit.saturating_sub(1);
    if host_end <= kept {
        format!("{}…", &whole[..kept])
    } else {
        format!("…{}", &whole[host_end - kept.min(host_end)..host_end])
    }
}

/// Draws the address of `link` along the bottom of the terminal, or along the
/// top when it would cover the link.
pub(super) fn draw(
    renderer: &mut Renderer,
    theme: &Theme,
    geometry: &TerminalGeometry,
    link: &Link,
) {
    // One cell of margin on either side.
    let columns = usize::from(geometry.columns).saturating_sub(2);
    let rows = usize::from(geometry.rows);
    let most_rows = MAX_ROWS.min(rows / 2);
    if columns == 0 || most_rows == 0 {
        return;
    }
    let characters: Vec<char> = address(&link.url, columns * most_rows).chars().collect();
    let lines: Vec<String> = characters.chunks(columns).map(String::from_iter).collect();
    let top = first_row(rows, lines.len(), link);
    let widest = lines.first().map_or(0, |line| line.chars().count());
    let bounds = Rectangle {
        x: geometry.grid_bounds.x,
        y: geometry.grid_bounds.y + top as f32 * geometry.cell_height,
        width: (widest + 2) as f32 * geometry.cell_width,
        height: lines.len() as f32 * geometry.cell_height,
    };
    let cosmic = theme.cosmic();
    let container = &cosmic.background(false).component;
    renderer.fill_quad(
        renderer::Quad {
            bounds,
            border: Border {
                color: Color::from(container.divider),
                width: 1.0,
                radius: cosmic.radius_xs().into(),
            },
            shadow: Shadow::default(),
            snap: true,
        },
        Color::from(container.base),
    );
    for (index, line) in lines.into_iter().enumerate() {
        text::Renderer::fill_text(
            renderer,
            text::Text {
                content: line,
                bounds: Size::new(bounds.width, geometry.cell_height),
                size: Pixels(geometry.metrics.face_size(Face::PLAIN)),
                line_height: text::LineHeight::Absolute(Pixels(geometry.cell_height)),
                font: font(geometry.metrics.family, Face::PLAIN),
                align_x: text::Alignment::Left,
                align_y: alignment::Vertical::Top,
                shaping: text::Shaping::Advanced,
                wrapping: text::Wrapping::None,
                ellipsize: text::Ellipsize::None,
            },
            Point::new(
                bounds.x + geometry.cell_width,
                bounds.y + index as f32 * geometry.cell_height,
            ),
            Color::from(container.on),
            bounds,
        );
    }
}

/// The row an address of `height` rows starts on.
fn first_row(rows: usize, height: usize, link: &Link) -> usize {
    let bottom = rows - height;
    if link.spans.iter().any(|(row, _, _)| *row >= bottom) {
        0
    } else {
        bottom
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(url: &str, limit: usize) -> String {
        address(&url::Url::parse(url).unwrap(), limit)
    }

    #[test]
    fn an_address_shows_who_is_reached() {
        assert_eq!(shown("https://example.com/a", 80), "https://example.com/a");
        assert_eq!(
            shown("https://example.com:secret@other.test/a", 80),
            "https://other.test/a"
        );
        // A Cyrillic look-alike doesn't read as the host it imitates.
        assert!(shown("https://ех.test/", 80).starts_with("https://xn--"));
        assert_eq!(shown("file:///tmp/a%20b", 80), "file:///tmp/a%20b");
    }

    #[test]
    fn a_shortened_address_keeps_the_end_of_its_host() {
        assert_eq!(
            shown("https://example.com/a/long/path", 24),
            "https://example.com/a/l…"
        );
        assert_eq!(
            shown("https://example.com.login.other.test/a", 12),
            "….other.test"
        );
    }

    #[test]
    fn an_address_never_covers_its_link() {
        let link = |row| Link {
            url: url::Url::parse("https://example.com").unwrap(),
            spans: vec![(row, 0, 4)],
            labelled: true,
        };
        assert_eq!(first_row(10, 2, &link(7)), 8);
        assert_eq!(first_row(10, 2, &link(8)), 0);
        assert_eq!(first_row(2, 1, &link(1)), 0);
    }
}
