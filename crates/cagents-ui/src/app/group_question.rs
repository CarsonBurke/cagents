//! What a question about several rows at once says of each: that it goes, or
//! why it stays while the others go. Every question that deletes a selection
//! lists its rows this way, and deletes no row it listed as staying.
use super::*;
use crate::ui_controls::{culled_column, keep_in_place, labeled_controls};

/// What confirming does with a row.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Fate {
    Checking,
    Goes,
    /// Why it stays.
    Stays(String),
}

impl Fate {
    /// Whether confirming takes the row, or may once it is checked.
    pub(super) fn may_go(&self) -> bool {
        !matches!(self, Self::Stays(_))
    }
}

/// What a question says when a row it listed went or stayed otherwise by the
/// time it was confirmed: nothing was done, and the list is up to date.
pub(super) const CHANGED: &str =
    "The list changed as you confirmed, so nothing was done. Check it and confirm again.";

/// A line of the question's list.
pub(super) enum Line {
    /// A row that goes, or may, by position among the members.
    Goes(usize),
    /// What those that stay are listed under.
    Staying,
    Stays(usize, String),
}

impl Line {
    /// The same wherever the line is sorted to, so the list can hold it still.
    fn key(&self) -> u64 {
        match self {
            Self::Staying => u64::MAX,
            Self::Goes(member) | Self::Stays(member, _) => *member as u64,
        }
    }
}

/// The question's list. The order the rows were listed in holds until every
/// review is in, so none moves while it is read. Then those that take
/// something with them come first, and those that stay last.
pub(super) fn lines(fates: Vec<Fate>, checking: bool, loses: impl Fn(usize) -> bool) -> Vec<Line> {
    let mut lines: Vec<_> = fates
        .into_iter()
        .enumerate()
        .map(|(at, fate)| match fate {
            Fate::Stays(why) => Line::Stays(at, why),
            Fate::Checking | Fate::Goes => Line::Goes(at),
        })
        .collect();
    if checking {
        return lines;
    }
    lines.sort_by_cached_key(|line| match line {
        Line::Goes(member) => u8::from(!loses(*member)),
        Line::Staying | Line::Stays(..) => 2,
    });
    let going = lines.partition_point(|line| matches!(line, Line::Goes(_)));
    if going > 0 && going < lines.len() {
        lines.insert(going, Line::Staying);
    }
    lines
}

/// The list itself, with `member` drawing a row by its position, and why it
/// stays if it does. There can be hundreds, so only those in view are built.
pub(super) fn list<'a>(
    lines: Vec<Line>,
    staying: &'static str,
    height: f32,
    member: impl Fn(usize, Option<&str>) -> Element<'a, Message> + 'a,
) -> Element<'a, Message> {
    let keys = lines.iter().map(Line::key).collect();
    let list = culled_column(keys, move |line| match &lines[line] {
        Line::Staying => widget::container(design::body(staying).font(cosmic::font::semibold()))
            .padding(iced::Padding::ZERO.top(space::S))
            .into(),
        Line::Goes(at) => member(*at, None),
        Line::Stays(at, why) => member(*at, Some(why)),
    })
    .spacing(space::S);
    keep_in_place(dialog_ui::scrolled_region(list, height))
}

/// Beneath the list, which can hide them, how many others stay, and the
/// control that asks `again` about them. Where none goes, the title says it.
pub(super) fn staying_note<'a>(
    stays: usize,
    goes: usize,
    done: &str,
    again: Option<Element<'a, Message>>,
) -> Option<Element<'a, Message>> {
    if stays == 0 || goes == 0 {
        return again;
    }
    let said = super::notice_body(if stays == 1 {
        format!("1 other won't be {done}.")
    } else {
        format!("{stays} others won't be {done}.")
    });
    Some(labeled_controls(said, again).label_gap(space::S).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No row moves while reviews come in. Then those that lose something are
    /// read first.
    #[test]
    fn the_list_is_sorted_once_every_review_is_in() {
        let fates = |last| vec![Fate::Stays("It has work.".to_owned()), Fate::Goes, last];
        let order = |fates, checking| {
            lines(fates, checking, |member| member == 2)
                .into_iter()
                .map(|line| match line {
                    Line::Staying => "staying".to_owned(),
                    Line::Goes(member) | Line::Stays(member, _) => member.to_string(),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(order(fates(Fate::Checking), true), ["0", "1", "2"]);
        assert_eq!(order(fates(Fate::Goes), false), ["2", "1", "staying", "0"]);
        // The question's title says it of all of them.
        for fate in [Fate::Goes, Fate::Stays("It has work.".to_owned())] {
            assert_eq!(order(vec![fate], false), ["0"]);
        }
    }

    /// Or a heading at the top of the view would jump as a worktree passes it.
    #[test]
    fn a_heading_keeps_its_key_when_a_worktree_leaves_its_part() {
        let keys = |second| {
            let fates = vec![Fate::Goes, second, Fate::Stays("It has work.".to_owned())];
            let lines = lines(fates, false, |_| false);
            lines.iter().map(Line::key).collect::<Vec<_>>()
        };
        let staying = Line::Staying.key();
        let waits = Fate::Stays("It has unsaved edits.".to_owned());
        assert_eq!(keys(waits), [0, staying, 1, 2]);
        assert_eq!(keys(Fate::Goes), [0, 1, staying, 2]);
    }
}
