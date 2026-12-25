//! A resumable scan: one page per call, alternating repository discovery and
//! request history. A long timeline can never starve PRs beyond the first page.
use super::{Current, Entry, HistoryPage, Page, Viewer};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum History {
    #[default]
    Unknown,
    First,
    ReRequested,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::review_requests::{RequestedEvent, Reviewer};

    fn viewer(id: &str) -> Viewer {
        Viewer {
            id: id.into(),
            login: id.into(),
        }
    }
    fn request(id: &str) -> Current {
        Current {
            id: id.into(),
            as_code_owner: false,
            requested_reviewer: Some(Reviewer {
                kind: "Team".into(),
                id: Some("team".into()),
            }),
        }
    }
    fn entry(number: u64, current: Option<Current>) -> Entry {
        Entry {
            number,
            title: format!("PR {number}"),
            url: format!("https://github.com/o/r/pull/{number}")
                .parse()
                .unwrap(),
            author: None,
            is_draft: false,
            viewer_latest_review_request: current,
        }
    }
    fn event(id: &str, reviewer: Option<Reviewer>) -> RequestedEvent {
        RequestedEvent {
            id: id.into(),
            created_at: "2026-09-26T01:00:00Z".into(),
            requested_reviewer: reviewer,
        }
    }
    fn page(scan: &mut Scan, work: &Work, entries: Vec<Entry>, next: Option<&str>) {
        scan.page(
            work,
            Page {
                viewer: viewer("reader"),
                entries,
                next_cursor: next.map(str::to_owned),
            },
        )
        .unwrap();
    }

    #[test]
    fn long_history_does_not_starve_requests_after_first_fifty() {
        let mut scan = Scan::default();
        let work = scan.next_work();
        page(
            &mut scan,
            &work,
            (1..=50)
                .map(|number| entry(number, (number == 1).then(|| request("first"))))
                .collect(),
            Some("page2"),
        );
        let history = scan.next_work();
        assert!(matches!(history, Work::History { number: 1, .. }));
        scan.history(
            &history,
            HistoryPage {
                viewer: viewer("reader"),
                current: Some(request("first")),
                events: Vec::new(),
                previous_cursor: Some("older".into()),
            },
        )
        .unwrap();
        let work = scan.next_work();
        assert_eq!(
            work,
            Work::Page {
                cursor: Some("page2".into())
            }
        );
        page(
            &mut scan,
            &work,
            vec![entry(51, Some(request("late")))],
            None,
        );
        assert!(scan.requested.contains_key(&51));
        assert_eq!(scan.requested[&1].history, History::Unknown);
    }

    #[test]
    fn rerequest_requires_two_distinct_events_for_exact_current_reviewer() {
        let mut scan = Scan::default();
        let current = request("active");
        let work = scan.next_work();
        page(
            &mut scan,
            &work,
            vec![entry(1, Some(current.clone()))],
            None,
        );
        let work = scan.next_work();
        scan.history(
            &work,
            HistoryPage {
                viewer: viewer("reader"),
                current: Some(current.clone()),
                events: vec![
                    event("current", current.requested_reviewer.clone()),
                    event(
                        "someone-else",
                        Some(Reviewer {
                            kind: "User".into(),
                            id: Some("team".into()),
                        }),
                    ),
                ],
                previous_cursor: Some("earlier".into()),
            },
        )
        .unwrap();
        assert_eq!(scan.requested[&1].history, History::Unknown);
        let work = scan.next_work();
        page(
            &mut scan,
            &work,
            vec![entry(1, Some(current.clone()))],
            None,
        );
        let work = scan.next_work();
        scan.history(
            &work,
            HistoryPage {
                viewer: viewer("reader"),
                current: Some(current.clone()),
                events: vec![
                    event("current", current.requested_reviewer.clone()),
                    event("older", current.requested_reviewer.clone()),
                ],
                previous_cursor: None,
            },
        )
        .unwrap();
        assert_eq!(scan.requested[&1].history, History::ReRequested);
    }

    #[test]
    fn changed_request_and_viewer_discard_old_history_authority() {
        let mut scan = Scan::default();
        let work = scan.next_work();
        page(
            &mut scan,
            &work,
            vec![entry(1, Some(request("old")))],
            Some("next"),
        );
        let work = scan.next_work();
        scan.history(
            &work,
            HistoryPage {
                viewer: viewer("reader"),
                current: Some(request("new")),
                events: vec![
                    event("one", request("old").requested_reviewer),
                    event("two", request("old").requested_reviewer),
                ],
                previous_cursor: None,
            },
        )
        .unwrap();
        assert_eq!(scan.requested[&1].current.id, "new");
        assert_eq!(scan.requested[&1].history, History::Unknown);
        let work = scan.next_work();
        scan.page(
            &work,
            Page {
                viewer: viewer("other"),
                entries: vec![entry(99, Some(request("foreign-page")))],
                next_cursor: None,
            },
        )
        .unwrap();
        assert!(scan.requested.is_empty());
        assert_eq!(scan.next_work(), Work::Page { cursor: None });
    }

    #[test]
    fn settles_only_after_a_census_and_its_histories_for_the_current_viewer() {
        let mut scan = Scan::default();
        assert!(!scan.settled());
        let work = scan.next_work();
        page(&mut scan, &work, vec![entry(1, None)], Some("page2"));
        assert!(!scan.settled());
        let work = scan.next_work();
        page(
            &mut scan,
            &work,
            vec![entry(2, Some(request("active")))],
            None,
        );
        assert!(!scan.settled(), "the new request's history is unread");
        let history = scan.next_work();
        scan.history(
            &history,
            HistoryPage {
                viewer: viewer("reader"),
                current: Some(request("active")),
                events: Vec::new(),
                previous_cursor: None,
            },
        )
        .unwrap();
        assert!(scan.settled());
        let work = scan.next_work();
        page(&mut scan, &work, Vec::new(), Some("page2"));
        let work = scan.next_work();
        scan.page(
            &work,
            Page {
                viewer: viewer("other"),
                entries: Vec::new(),
                next_cursor: None,
            },
        )
        .unwrap();
        assert!(!scan.settled(), "a new viewer starts without a census");
    }

    #[test]
    fn timeline_failure_preserves_request_and_completed_scan_retires_missing_requests() {
        let mut scan = Scan::default();
        let work = scan.next_work();
        page(
            &mut scan,
            &work,
            vec![entry(1, Some(request("active")))],
            None,
        );
        let history = scan.next_work();
        scan.failed_history(&history, 0);
        assert_eq!(scan.requested[&1].current.id, "active");
        let work = scan.next_work();
        page(&mut scan, &work, Vec::new(), None);
        assert!(scan.requested.is_empty());
    }

    #[test]
    fn repeated_history_cursor_retries_and_can_later_classify() {
        let mut scan = Scan::default();
        let current = request("active");
        let discovery = scan.next_work();
        page(
            &mut scan,
            &discovery,
            vec![entry(1, Some(current.clone()))],
            None,
        );
        let first = scan.next_work();
        scan.history(
            &first,
            HistoryPage {
                viewer: viewer("reader"),
                current: Some(current.clone()),
                events: vec![event("one", current.requested_reviewer.clone())],
                previous_cursor: Some("repeated".into()),
            },
        )
        .unwrap();
        let repeated = Work::History {
            number: 1,
            request: current.clone(),
            before: Some("repeated".into()),
        };
        assert!(
            scan.history(
                &repeated,
                HistoryPage {
                    viewer: viewer("reader"),
                    current: Some(current.clone()),
                    events: Vec::new(),
                    previous_cursor: Some("repeated".into()),
                }
            )
            .is_err()
        );
        scan.failed_history(&repeated, 0);
        assert_eq!(scan.requested[&1].history, History::Unknown);
        let discovery = scan.next_work();
        page(
            &mut scan,
            &discovery,
            vec![entry(1, Some(current.clone()))],
            None,
        );
        let retry = scan.next_due_work(super::super::shared::backoff(1), true);
        assert_eq!(
            retry,
            Work::History {
                number: 1,
                request: current.clone(),
                before: None
            }
        );
        scan.history(
            &retry,
            HistoryPage {
                viewer: viewer("reader"),
                current: Some(current.clone()),
                events: vec![
                    event("one", current.requested_reviewer.clone()),
                    event("two", current.requested_reviewer),
                ],
                previous_cursor: None,
            },
        )
        .unwrap();
        assert_eq!(scan.requested[&1].history, History::ReRequested);
    }

    #[test]
    fn repeated_cursor_restarts_discovery_without_losing_current_requests() {
        let mut scan = Scan::default();
        let first = scan.next_work();
        page(
            &mut scan,
            &first,
            vec![entry(1, Some(request("active")))],
            Some("repeated"),
        );
        let history = scan.next_work();
        scan.failed_history(&history, 0);
        let next = scan.next_work();
        assert!(
            scan.page(
                &next,
                Page {
                    viewer: viewer("reader"),
                    entries: Vec::new(),
                    next_cursor: Some("repeated".into()),
                }
            )
            .is_err()
        );
        assert!(scan.requested.contains_key(&1));
        assert_eq!(scan.next_work(), Work::Page { cursor: None });
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Requested {
    pub entry: Entry,
    pub current: Current,
    pub history: History,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    Page {
        cursor: Option<String>,
    },
    History {
        number: u64,
        request: Current,
        before: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingHistory {
    number: u64,
    request: Current,
    before: Option<String>,
    matching: BTreeSet<String>,
    cursors: BTreeSet<String>,
    #[serde(default)]
    failures: u32,
    #[serde(default)]
    due: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Scan {
    pub viewer: Option<Viewer>,
    pub requested: BTreeMap<u64, Requested>,
    cursor: Option<String>,
    cursors: BTreeSet<String>,
    seen: BTreeSet<u64>,
    histories: VecDeque<PendingHistory>,
    history_next: bool,
    /// Whether this viewer's census has ever reached the last page.
    censused: bool,
}

impl Scan {
    #[cfg(test)]
    fn next_work(&mut self) -> Work {
        self.next_due_work(0, true)
    }

    pub(super) fn next_due_work(&mut self, now: u64, discover: bool) -> Work {
        if (self.history_next || !discover)
            && let Some(index) = self.histories.iter().position(|history| history.due <= now)
        {
            self.history_next = false;
            let history = self.histories.remove(index).expect("selected history");
            let work = Work::History {
                number: history.number,
                request: history.request.clone(),
                before: history.before.clone(),
            };
            self.histories.push_front(history);
            return work;
        }
        self.history_next = true;
        Work::Page {
            cursor: self.cursor.clone(),
        }
    }

    fn observe_viewer(&mut self, viewer: Viewer) -> bool {
        let changed = self.viewer.as_ref().is_some_and(|old| old.id != viewer.id);
        if changed {
            *self = Self::default();
        }
        self.viewer = Some(viewer);
        changed
    }

    fn observe(&mut self, entry: Entry) {
        let number = entry.number;
        let Some(current) = entry.viewer_latest_review_request.clone() else {
            self.requested.remove(&number);
            self.histories.retain(|history| history.number != number);
            return;
        };
        if let Some(previous) = self.requested.get_mut(&number)
            && previous.current == current
        {
            previous.entry = entry;
            return;
        }
        self.histories.retain(|history| history.number != number);
        // Unknown union members still confer current request authority, but
        // cannot be matched to historical identities we cannot represent.
        if current
            .requested_reviewer
            .as_ref()
            .and_then(|reviewer| reviewer.id.as_ref())
            .is_some()
        {
            self.histories.push_back(PendingHistory {
                number,
                request: current.clone(),
                before: None,
                matching: BTreeSet::new(),
                cursors: BTreeSet::new(),
                failures: 0,
                due: 0,
            });
        }
        self.requested.insert(
            number,
            Requested {
                entry,
                current,
                history: History::Unknown,
            },
        );
    }

    pub fn page(&mut self, work: &Work, page: Page) -> Result<(), String> {
        let Work::Page { cursor } = work else {
            return Err("Wrong review scan response".into());
        };
        if self.observe_viewer(page.viewer) && cursor.is_some() {
            // The new account must begin at the first repository page; the
            // old account's continuation is not discovery authority for it.
            return Ok(());
        }
        if cursor != &self.cursor {
            return Err("Review scan cursor changed".into());
        }
        if let Some(next) = &page.next_cursor
            && (Some(next) == cursor.as_ref() || !self.cursors.insert(next.clone()))
        {
            // Restart discovery after malformed pagination, preserving the
            // last observed requests until a complete new census replaces it.
            self.cursor = None;
            self.cursors.clear();
            self.seen.clear();
            return Err("GitHub repeated a review scan cursor".into());
        }
        for entry in page.entries {
            self.seen.insert(entry.number);
            self.observe(entry);
        }
        self.cursor = page.next_cursor;
        if self.cursor.is_none() {
            self.requested
                .retain(|number, _| self.seen.contains(number));
            self.histories
                .retain(|history| self.seen.contains(&history.number));
            self.seen.clear();
            self.cursors.clear();
            self.censused = true;
        }
        Ok(())
    }

    pub fn history(&mut self, work: &Work, page: HistoryPage) -> Result<(), String> {
        let Work::History {
            number,
            request,
            before,
        } = work
        else {
            return Err("Wrong review history response".into());
        };
        if self.observe_viewer(page.viewer) {
            return Ok(());
        }
        let Some(pending) = self.histories.front() else {
            return Ok(());
        };
        if pending.number != *number || pending.request != *request || pending.before != *before {
            return Ok(());
        }
        if page.current.as_ref() != Some(request) {
            self.histories.pop_front();
            if let Some(previous) = self.requested.get(number) {
                let mut entry = previous.entry.clone();
                entry.viewer_latest_review_request = page.current;
                self.observe(entry);
            }
            return Ok(());
        }
        let mut pending = self.histories.pop_front().unwrap();
        for event in page.events {
            if event.requested_reviewer == request.requested_reviewer {
                pending.matching.insert(event.id);
                if pending.matching.len() == 2 {
                    break;
                }
            }
        }
        let classification = if pending.matching.len() >= 2 {
            Some(History::ReRequested)
        } else if page.previous_cursor.is_none() {
            Some(if pending.matching.len() == 1 {
                History::First
            } else {
                History::Unknown
            })
        } else {
            None
        };
        if let Some(classification) = classification {
            if let Some(current) = self.requested.get_mut(number) {
                current.history = classification;
            }
        } else {
            let cursor = page.previous_cursor.unwrap();
            if !pending.cursors.insert(cursor.clone()) {
                // This response consumed the queue entry. Retain it for a
                // fresh traversal after the monitor's backoff; otherwise an
                // unchanged current request could remain Unknown forever.
                pending.before = None;
                pending.cursors.clear();
                pending.matching.clear();
                self.histories.push_back(pending);
                return Err("GitHub repeated a review history cursor".into());
            }
            pending.before = Some(cursor);
            pending.failures = 0;
            pending.due = 0;
            // Round-robin historical requests as well as repository pages.
            self.histories.push_back(pending);
        }
        Ok(())
    }

    /// Whether this pass has read every page and classified every request it
    /// found. Until then it has work worth doing as soon as the budget allows.
    /// A scan reset for a new viewer has read nothing, so it is not settled.
    pub fn settled(&self) -> bool {
        self.discovery_complete() && self.histories.is_empty()
    }

    pub(super) fn discovery_complete(&self) -> bool {
        self.censused && self.cursor.is_none()
    }

    pub(super) fn history_due(&self) -> Option<u64> {
        self.histories.iter().map(|history| history.due).min()
    }

    /// An unavailable timeline never revokes the authoritative current request.
    /// Retry it after other pending requests and discovery get a turn.
    pub(super) fn failed_history(&mut self, work: &Work, completed: u64) {
        if let Work::History {
            number, request, ..
        } = work
            && let Some(index) = self
                .histories
                .iter()
                .position(|pending| pending.number == *number && pending.request == *request)
        {
            let mut history = self.histories.remove(index).expect("failed history");
            history.failures = history.failures.saturating_add(1);
            history.due = completed.saturating_add(super::shared::backoff(history.failures));
            self.histories.push_back(history);
        }
    }
}
