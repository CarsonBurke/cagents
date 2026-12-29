//! A plan as the Markdown it is, by the rules of the card that asks about one:
//! nothing it says may be left undrawn, or it shows as it was written.

use super::*;
use cagents_ui_transcript::chat_ui::plan_text;
use cosmic::widget::markdown::{Bullet, HeadingLevel, Item, Settings, Text};
use iced::widget::text::Span;

/// `plan` drawn, or `None` for one to show as it was written.
pub(super) fn view(plan: &str, target: Target) -> Option<Element<'static, Message>> {
    let source = crate::chat::subject::spelled_out(plan);
    let items = crate::code_fence::parse(&plan_text::drawable(&source)?);
    let settings = design::markdown_settings(&cosmic::theme::active(), design::text_body());
    blocks(&items, settings, target)
}

fn blocks(items: &[Item], settings: Settings, target: Target) -> Option<Element<'static, Message>> {
    let rows = items
        .iter()
        .enumerate()
        .map(|(at, item)| block(item, at, settings, target))
        .collect::<Option<Vec<_>>>()?;
    Some(
        widget::column::with_children(rows)
            .spacing(settings.spacing.0)
            .width(Length::Fill)
            .into(),
    )
}

fn block(
    item: &Item,
    at: usize,
    settings: Settings,
    target: Target,
) -> Option<Element<'static, Message>> {
    Some(match item {
        Item::Heading(level, text) => {
            let size = match level {
                HeadingLevel::H1 => settings.h1_size,
                HeadingLevel::H2 => settings.h2_size,
                HeadingLevel::H3 => settings.h3_size,
                HeadingLevel::H4 => settings.h4_size,
                HeadingLevel::H5 => settings.h5_size,
                HeadingLevel::H6 => settings.h6_size,
            };
            let above = if at > 0 {
                settings.text_size.0 / 2.0
            } else {
                0.0
            };
            widget::container(words(text, size, settings, target))
                .padding(iced::Padding::ZERO.top(above))
                .into()
        }
        Item::Paragraph(text) => words(text, settings.text_size, settings, target),
        Item::CodeBlock { language, code, .. } => {
            // A fence's code ends with the line break before its closing one.
            let code = code.strip_suffix('\n').unwrap_or(code);
            step::code_surface(code, language.as_deref(), None, None, target)
        }
        Item::List { start, bullets } => list(*start, bullets, settings, target)?,
        Item::Quote(items) => iced::widget::row![
            iced::widget::rule::vertical(4),
            blocks(items, settings, target)?,
        ]
        .height(Length::Shrink)
        .spacing(settings.spacing.0)
        .into(),
        Item::Rule => iced::widget::rule::horizontal(2).into(),
        Item::Table { .. } | Item::Image { .. } => return None,
    })
}

fn list(
    start: Option<u64>,
    bullets: &[Bullet],
    settings: Settings,
    target: Target,
) -> Option<Element<'static, Message>> {
    let nested = Settings {
        spacing: settings.spacing * 0.6,
        ..settings
    };
    let marker = |text: String| {
        iced::widget::text(text)
            .font(settings.style.font)
            .size(settings.text_size)
    };
    let last = start
        .unwrap_or_default()
        .saturating_add(bullets.len() as u64);
    let digits = last.max(1).ilog10() + 1;
    let rows = bullets
        .iter()
        .zip(start.unwrap_or_default()..)
        .map(|(bullet, number)| {
            let (Bullet::Point { items } | Bullet::Task { items, .. }) = bullet;
            let number = start.map(|_| format!("{number}."));
            let mut prefix = number.clone().unwrap_or_else(|| "-".to_owned());
            let mut row = Vec::new();
            if let Some(number) = number {
                row.push(
                    marker(number)
                        .align_x(iced::alignment::Horizontal::Right)
                        .width(settings.text_size * ((digits as f32 / 2.0).ceil() + 1.0))
                        .into(),
                );
            }
            if let Bullet::Task { done, .. } = bullet {
                prefix.push_str(if *done { " [x]" } else { " [ ]" });
                row.push(
                    widget::container(crate::text_selection::markdown_blocks::task(
                        settings, *done,
                    ))
                    .center_y(
                        iced::widget::text::LineHeight::default().to_absolute(settings.text_size),
                    )
                    .into(),
                );
            } else if start.is_none() {
                row.push(marker("\u{2022}".to_owned()).into());
            }
            row.push(selection::wrap(
                blocks(items, nested, target)?,
                selection::Kind::ListItem(prefix),
            ));
            Some(
                widget::row::with_children(row)
                    .spacing(settings.spacing.0)
                    .into(),
            )
        })
        .collect::<Option<Vec<_>>>()?;
    let sides = if start.is_none() {
        settings.spacing.0
    } else {
        0.0
    };
    Some(
        widget::column::with_children(rows)
            .spacing(settings.spacing.0 * 0.75)
            .padding(iced::Padding::ZERO.left(sides).right(sides))
            .into(),
    )
}

/// `text`, with the address of each link that isn't its own words after it:
/// nothing here shows it under the pointer, as the plan's card does.
fn words(
    text: &Text,
    size: iced::Pixels,
    settings: Settings,
    target: Target,
) -> Element<'static, Message> {
    let spans = text.spans(settings.style);
    let mut drawn: Vec<Span<'static, markdown::Uri>> = Vec::with_capacity(spans.len());
    let mut linked = String::new();
    for (at, span) in spans.iter().enumerate() {
        drawn.push(Span {
            text: span.text.clone(),
            size: span.size,
            line_height: span.line_height,
            relative_size: span.relative_size,
            font: span.font,
            color: span.color,
            link: span.link.as_deref().map(Into::into),
            highlight: span.highlight,
            padding: span.padding,
            inline_padding: span.inline_padding,
            inline_box: span.inline_box,
            underline: span.underline,
            strikethrough: span.strikethrough,
        });
        let Some(address) = &span.link else { continue };
        linked.push_str(&span.text);
        if spans.get(at + 1).and_then(|next| next.link.as_ref()) == Some(address) {
            continue;
        }
        if linked != *address {
            drawn.push(
                Span::new(format!(" ({})", crate::hidden_text::shown_line(address)))
                    .font(settings.style.font),
            );
        }
        linked.clear();
    }
    selectable_prose::text(drawn.into(), size, settings.style.font, target, None)
}
