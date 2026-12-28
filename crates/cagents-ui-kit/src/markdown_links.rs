//! Markdown heading fragment navigation for rendered Iced documents.
use cosmic::iced::{
    self, Rectangle, Vector,
    advanced::widget::{Id, Operation, operation},
};
use cosmic::widget::markdown;

pub fn heading_index(items: &[markdown::Item], fragment: &str) -> Option<usize> {
    let mut used = std::collections::HashSet::new();
    // Each base slug resumes after its last suffix, instead of retrying every
    // preceding duplicate when a generated document repeats a heading.
    let mut suffixes = std::collections::HashMap::<String, usize>::new();
    let style =
        crate::design::markdown_settings(&cosmic::theme::active(), crate::design::text_body())
            .style;
    for (index, item) in items.iter().enumerate() {
        if let markdown::Item::Heading(_, text) = item {
            let text: String = text
                .spans(style)
                .iter()
                .map(|span| span.text.as_ref())
                .collect();
            let slug: String = text
                .to_lowercase()
                .chars()
                .filter_map(|c| {
                    if c.is_whitespace() {
                        Some('-')
                    } else if c.is_alphanumeric() || c == '-' || c == '_' {
                        Some(c)
                    } else {
                        None
                    }
                })
                .collect();
            let mut unique = slug.clone();
            if !used.insert(unique.clone()) {
                let suffix = suffixes.entry(slug.clone()).or_default();
                loop {
                    *suffix += 1;
                    unique = format!("{slug}-{suffix}");
                    if used.insert(unique.clone()) {
                        break;
                    }
                }
            }
            if unique == fragment {
                return Some(index);
            }
        }
    }
    None
}

pub fn heading_id(card: crate::model::CardId, index: usize) -> Id {
    Id::new(format!("document-heading-{card}-{index}"))
}

pub fn scroll_to_heading<T: Send + 'static>(scroll: Id, target: Id) -> iced::Task<T> {
    scroll_to_item_fraction(scroll, target, 0.0)
}

/// Scrolls `scroll` so `target` sits at the top of the viewport, advanced by
/// `fraction` (in `0.0..=1.0`) of `target`'s laid-out height (#7819).
pub fn scroll_to_item_fraction<T: Send + 'static>(
    scroll: Id,
    target: Id,
    fraction: f32,
) -> iced::Task<T> {
    struct Find {
        scroll: Id,
        target: Id,
        top: Option<f32>,
        offset: Option<f32>,
        fraction: f32,
        travel: f32,
    }
    impl<T: 'static> Operation<T> for Find {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&Id>,
            viewport: Rectangle,
            content: Rectangle,
            _: Vector,
            _: &mut dyn operation::Scrollable,
        ) {
            if id == Some(&self.scroll) {
                self.top = Some(content.y);
                self.travel = (content.height - viewport.height).max(0.0);
            }
        }
        fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
            if id == Some(&self.target) {
                self.offset = self.top.map(|top| {
                    (bounds.y - top + bounds.height * self.fraction).clamp(0.0, self.travel)
                });
            }
        }
        fn finish(&self) -> operation::Outcome<T> {
            self.offset.map_or(operation::Outcome::None, |y| {
                operation::Outcome::Chain(Box::new(operation::scrollable::scroll_to(
                    self.scroll.clone(),
                    operation::scrollable::AbsoluteOffset {
                        x: None,
                        y: Some(y),
                    },
                )))
            })
        }
    }
    iced::advanced::widget::operate(Find {
        scroll,
        target,
        top: None,
        offset: None,
        fraction: fraction.clamp(0.0, 1.0),
        travel: 0.0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heading_fragments_preserve_duplicate_and_explicit_suffix_collisions() {
        let items: Vec<_> =
            markdown::parse("# Repeated\n# Repeated-1\n# Repeated\n# Repeated-1\n# Repeated\n")
                .collect();
        for (fragment, index) in [
            ("repeated", 0),
            ("repeated-1", 1),
            ("repeated-2", 2),
            ("repeated-1-1", 3),
            ("repeated-3", 4),
        ] {
            assert_eq!(heading_index(&items, fragment), Some(index));
        }
        assert_eq!(heading_index(&items, "missing"), None);
    }

    #[test]
    fn heading_fragments_reach_late_duplicates_in_generated_documents() {
        let items: Vec<_> = markdown::parse(&"# Result\n".repeat(4096)).collect();
        assert_eq!(heading_index(&items, "result-4095"), Some(4095));
    }
}
