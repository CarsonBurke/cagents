//! Arranging the shared workspace from the CLI: a pane's place and width in
//! the strip that shows it, a channel's place in its project's sidebar list,
//! and a project's place among the projects. The daemon commits each as the
//! edit a window's drag would send, so every window shows it at once and a
//! person's later drag replaces it. See
//! [`crate::terminal_ipc::named::Arrange`].
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::model::{CardId, ChannelId};

/// The narrowest share of the strip the CLI gives a pane, a third of it: the
/// narrowest width preset every window offers, where a pane keeps its
/// readable width on an ordinary screen. A window's own presets go narrower
/// only as far as its width fits more readable panes, so a command sent to
/// every window stops at a share each can show.
pub const MIN_WIDTH_FRACTION: f32 = 1.0 / 3.0;

/// Where an arranged item goes among its siblings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Place<T> {
    Before(T),
    After(T),
    First,
    Last,
}

impl<T> Place<T> {
    /// The sibling this place is relative to, when it names one.
    pub fn anchor(&self) -> Option<&T> {
        match self {
            Self::Before(anchor) | Self::After(anchor) => Some(anchor),
            Self::First | Self::Last => None,
        }
    }

    /// The item `source` goes just before when it moves to this place among
    /// `items`, or `None` for the end: what the `before` of a window's own
    /// move edit names. `None` from the outer option when the anchor isn't
    /// among `items`.
    pub fn successor(&self, items: &[T], source: &T) -> Option<Option<T>>
    where
        T: Clone + PartialEq,
    {
        let others = || items.iter().filter(|item| *item != source);
        Some(match self {
            Self::First => others().next().cloned(),
            Self::Last => None,
            Self::Before(anchor) => {
                others().find(|item| *item == anchor)?;
                Some(anchor.clone())
            }
            Self::After(anchor) => {
                let mut rest = others().skip_while(|item| *item != anchor);
                rest.next()?;
                rest.next().cloned()
            }
        })
    }

    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Place<U> {
        match self {
            Self::Before(anchor) => Place::Before(f(anchor)),
            Self::After(anchor) => Place::After(f(anchor)),
            Self::First => Place::First,
            Self::Last => Place::Last,
        }
    }
}

impl<T, E> Place<Result<T, E>> {
    /// The place, or the first error naming its anchor.
    pub fn transpose(self) -> Result<Place<T>, E> {
        Ok(match self {
            Self::Before(anchor) => Place::Before(anchor?),
            Self::After(anchor) => Place::After(anchor?),
            Self::First => Place::First,
            Self::Last => Place::Last,
        })
    }
}

/// One change to how the shared workspace is arranged.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Arrangement {
    /// Moves a pane within the strip of the channel or worktree that shows
    /// it. `None` is the pane showing the caller's own session.
    PaneOrder {
        pane: Option<CardId>,
        place: Place<CardId>,
    },
    /// Sets a pane's width as a share of the strip, between
    /// [`MIN_WIDTH_FRACTION`] and the whole strip. `None` is the caller's
    /// own pane.
    PaneWidth { pane: Option<CardId>, fraction: f32 },
    /// Moves a channel within its project's list in the sidebar. `None` is
    /// the channel showing the caller's own pane.
    ChannelOrder {
        channel: Option<ChannelId>,
        place: Place<ChannelId>,
    },
    /// Moves an open project, named by its shared key, among the projects.
    ProjectOrder {
        repository: PathBuf,
        place: Place<PathBuf>,
    },
}

/// One of the arranged siblings: its ID or key, and the name it shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArrangedItem {
    pub id: String,
    pub name: String,
}

/// What an [`Arrangement`] did.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Arranged {
    /// The arranged pane, channel or project, as [`ArrangedItem::id`] names it.
    pub target: String,
    /// The target and its siblings in the order they now show: the panes of
    /// its strip, the channels of its project, or the projects.
    pub order: Vec<ArrangedItem>,
    /// The pane's width, for a width change.
    pub width: Option<f32>,
    /// Whether anything changed: it may already have been so.
    pub changed: bool,
    /// The model sequence that includes the change.
    pub sequence: u64,
}

/// A width as a person writes one: `0.5`, `50%` or `1/2`, a share of the
/// strip between [`MIN_WIDTH_FRACTION`] and the whole of it.
pub fn parse_width(text: &str) -> Result<f32, String> {
    let text = text.trim();
    let invalid =
        || format!("{text:?} isn't a width; give a share of the strip such as 0.5, 50% or 1/2");
    let number = |text: &str| text.trim().parse::<f32>().map_err(|_| invalid());
    let fraction = if let Some(percent) = text.strip_suffix('%') {
        number(percent)? / 100.0
    } else if let Some((numerator, denominator)) = text.split_once('/') {
        let denominator = number(denominator)?;
        if denominator == 0.0 {
            return Err(invalid());
        }
        number(numerator)? / denominator
    } else {
        number(text)?
    };
    check_width(fraction)?;
    Ok(fraction)
}

/// Refuses a width outside what a window lays out.
pub fn check_width(fraction: f32) -> Result<(), String> {
    // A third written as 0.33 or 33% is a third.
    if !(MIN_WIDTH_FRACTION - 0.005..=1.0).contains(&fraction) {
        return Err(
            "A pane's width is a share of the strip from a third (1/3 or 33%) to the whole of it (1 or 100%)"
                .to_owned(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_names_the_item_a_move_goes_before() {
        let items = ["a", "b", "c", "d"];
        let at =
            |place: Place<&'static str>, source: &'static str| place.successor(&items, &source);
        assert_eq!(at(Place::First, "c"), Some(Some("a")));
        assert_eq!(at(Place::First, "a"), Some(Some("b")));
        assert_eq!(at(Place::Last, "a"), Some(None));
        assert_eq!(at(Place::Before("b"), "d"), Some(Some("b")));
        assert_eq!(at(Place::After("b"), "d"), Some(Some("c")));
        // After the item just before it, or after the last, is where it is
        // or the end.
        assert_eq!(at(Place::After("b"), "c"), Some(Some("d")));
        assert_eq!(at(Place::After("d"), "a"), Some(None));
        assert_eq!(at(Place::After("c"), "d"), Some(None));
        // An anchor that isn't a sibling, or is the item itself, places
        // nothing.
        assert_eq!(at(Place::Before("z"), "a"), None);
        assert_eq!(at(Place::After("a"), "a"), None);
        assert_eq!(at(Place::Before("a"), "a"), None);
    }

    #[test]
    fn widths_read_as_decimals_percentages_or_fractions_within_the_strip() {
        assert_eq!(parse_width("0.5"), Ok(0.5));
        assert_eq!(parse_width(" 50% "), Ok(0.5));
        assert_eq!(parse_width("1/2"), Ok(0.5));
        assert_eq!(parse_width("1"), Ok(1.0));
        assert!(parse_width("1/3").is_ok());
        assert!(parse_width("33%").is_ok());
        assert!(parse_width("0.33").is_ok());
        for refused in [
            "0", "0.1", "1/4", "25%", "0.3", "1.5", "200%", "1/0", "half", "", "NaN", "inf",
        ] {
            assert!(parse_width(refused).is_err(), "{refused}");
        }
    }
}
