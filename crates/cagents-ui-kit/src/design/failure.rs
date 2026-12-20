//! A failure told as one block of text, the form a request's failure takes
//! on its way to a surface that holds a single message: its first line says,
//! in the person's terms, what didn't happen, and any lines beneath keep the
//! failing component's own report, or guidance it wrote for the person.

use cosmic::{
    Element, Renderer, Theme,
    iced::widget::text,
    widget::{self, text::Text},
};

use super::{body, caption, destructive_text, space};

/// `failure`'s sentence, and the report beneath it if it keeps one.
pub fn failure_parts(failure: &str) -> (&str, Option<&str>) {
    match failure.split_once('\n') {
        Some((sentence, report)) if !report.trim().is_empty() => (sentence, Some(report)),
        Some((sentence, _)) => (sentence, None),
        None => (failure, None),
    }
}

/// What `failure` adds beneath a surface's own headline: its report when it
/// keeps one, since its sentence would only repeat the headline, or else its
/// sentence, which then says all there is.
pub fn failure_cause(failure: &str) -> &str {
    let (sentence, report) = failure_parts(failure);
    report.unwrap_or(sentence)
}

/// `failure`'s sentence in destructive body text, with its report as a muted
/// caption beneath, so a raw report never reads as the message.
pub fn failure<'a, Message: 'a>(failure: &str) -> Element<'a, Message> {
    failure_styled(failure, body, destructive_text)
}

/// [`failure`] for a surface that states its failures in caption text.
pub fn failure_caption<'a, Message: 'a>(failure: &str) -> Element<'a, Message> {
    failure_styled(failure, caption, destructive_text)
}

/// [`failure`] with the sentence in `sentence` text, colored by `tone`.
fn failure_styled<'a, Message: 'a>(
    failure: &str,
    sentence: fn(String) -> Text<'a, Theme, Renderer>,
    tone: fn(&Theme) -> text::Style,
) -> Element<'a, Message> {
    let (headline, report) = failure_parts(failure);
    let headline = sentence(headline.to_owned()).class(cosmic::theme::Text::Custom(tone));
    match report {
        Some(report) => {
            widget::column::with_children(vec![headline.into(), caption(report.to_owned()).into()])
                .spacing(space::XXS)
                .into()
        }
        None => headline.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_splits_its_sentence_from_the_report_beneath() {
        assert_eq!(
            failure_parts("Couldn't pin this card."),
            ("Couldn't pin this card.", None)
        );
        assert_eq!(
            failure_parts("Couldn't change automations.\nConfirm unattended execution"),
            (
                "Couldn't change automations.",
                Some("Confirm unattended execution")
            )
        );
        assert_eq!(
            failure_parts("Couldn't view agents.\nTry again once cagents reconnects.\nclosed"),
            (
                "Couldn't view agents.",
                Some("Try again once cagents reconnects.\nclosed")
            )
        );
        assert_eq!(failure_parts("Refused.\n "), ("Refused.", None));
    }

    #[test]
    fn beneath_a_headline_a_failure_gives_its_report_or_else_its_sentence() {
        assert_eq!(
            failure_cause("Couldn't change automations.\nThe provider is still busy"),
            "The provider is still busy"
        );
        assert_eq!(
            failure_cause("An update is in progress. Try again shortly."),
            "An update is in progress. Try again shortly."
        );
    }
}
