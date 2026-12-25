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

/// The advice a lost connection's report leads with: the person's request
/// can be made again once cagents is back.
pub const RECONNECT_ADVICE: &str = "Try again once cagents reconnects.";

/// What a surface that tries again on its own says beneath its headline:
/// `retrying`, its own word on that, after the failure's sentence when the
/// sentence is all there is, or else above the failure's report, left as the
/// component wrote it. A report's advice to try again once cagents reconnects
/// is dropped: the surface does so itself.
pub fn failure_retrying(failure: &str, retrying: &str) -> String {
    match failure_parts(failure) {
        (_, Some(_)) => match retried_report(failure) {
            Some(report) => format!("{retrying}\n{report}"),
            None => retrying.to_owned(),
        },
        (sentence, None) => {
            let sentence = sentence.trim();
            if sentence.is_empty() {
                retrying.to_owned()
            } else if sentence.chars().next().is_some_and(char::is_lowercase) {
                // A bare lowercase report (e.g. "database is locked") was not
                // written as prose for the reader; keep it verbatim beneath
                // `retrying` rather than punctuating it into a sentence.
                format!("{retrying}\n{sentence}")
            } else if sentence.ends_with(['.', '!', '?']) {
                format!("{sentence} {retrying}")
            } else {
                format!("{sentence}. {retrying}")
            }
        }
    }
}

/// `failure`'s report as the component wrote it, for a surface that tries
/// again on its own or offers to, without the advice to try again once
/// cagents reconnects.
pub fn retried_report(failure: &str) -> Option<&str> {
    let report = failure_parts(failure).1?;
    let report = report
        .strip_prefix(RECONNECT_ADVICE)
        .map_or(report, |rest| rest.trim_start_matches('\n'));
    (!report.trim().is_empty()).then_some(report)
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
    fn a_surface_that_retries_gives_one_word_on_it_and_leaves_the_report_as_written() {
        assert_eq!(
            failure_retrying(
                &format!("Couldn't view candidates.\n{RECONNECT_ADVICE}\nconnection closed"),
                "Retrying…"
            ),
            "Retrying…\nconnection closed"
        );
        assert_eq!(
            failure_retrying("Couldn't view candidates.\ndatabase is locked", "Retrying…"),
            "Retrying…\ndatabase is locked"
        );
        assert_eq!(
            failure_retrying("The daemon isn't running", "Retrying…"),
            "The daemon isn't running. Retrying…"
        );
        assert_eq!(
            failure_retrying("An update is in progress.", "Retrying…"),
            "An update is in progress. Retrying…"
        );
        assert_eq!(
            failure_retrying("database is locked", "Cagents tries again on its own."),
            "Cagents tries again on its own.\ndatabase is locked"
        );
        assert_eq!(
            failure_retrying(
                &format!("Couldn't view candidates.\n{RECONNECT_ADVICE}"),
                "Retrying…"
            ),
            "Retrying…"
        );
        assert_eq!(failure_retrying("   ", "Retrying…"), "Retrying…");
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
