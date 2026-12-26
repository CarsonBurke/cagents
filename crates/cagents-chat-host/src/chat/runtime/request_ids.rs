//! The ids a conversation's prompts are shown under.
//!
//! A provider counts its requests afresh in every process, and may ask
//! something else under an id it already used. An id made here names one
//! prompt as it was asked by one provider process, so an answer that carries
//! it reaches that prompt or none. A prompt still open when a new daemon
//! attaches keeps its id.

use crate::{
    chat::{Request, RequestReading},
    daemon::holder_registry::Process,
};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write as _,
};

pub(super) struct RequestIds {
    /// Names the provider process that asks.
    provider: String,
    open: Vec<Open>,
    /// What was open when the conversation was reset, until something other
    /// than a prompt follows.
    set_aside: Vec<Open>,
    /// How many times each prompt was asked, by the first id it had. A daemon
    /// that attaches to a running provider counts afresh. No two prompts share
    /// an id for that: only a Codex server is found running, and it numbers its
    /// requests upwards for as long as it runs.
    asked: HashMap<String, u64>,
}

/// A prompt the provider still waits on.
struct Open {
    shown: String,
    raw: String,
    /// [`Request::token`], which any change to the prompt changes.
    token: String,
    /// Unix milliseconds when this prompt was first observed, when known.
    asked_at_ms: Option<u64>,
}

impl RequestIds {
    /// For a provider whose process isn't known, or not yet: its ids are
    /// its own, but a later attachment to it makes others.
    pub(super) fn new() -> Self {
        Self {
            provider: uuid::Uuid::new_v4().to_string(),
            open: Vec::new(),
            set_aside: Vec::new(),
            asked: HashMap::new(),
        }
    }

    /// `process` asks from here on. Its ids are derived from it, so a prompt
    /// still open when another daemon attaches keeps its id.
    pub(super) fn follow(&mut self, process: &Process) {
        self.open.clear();
        self.set_aside.clear();
        self.provider = match crate::model::current_boot_id() {
            Ok(boot) => format!("{boot}:{}:{}", process.pid, process.start),
            Err(_) => uuid::Uuid::new_v4().to_string(),
        };
    }

    /// The id to show `request` under, the id of the prompt it takes the
    /// place of when the provider asks something else under the same id, and
    /// when this prompt was first observed (`now_ms` for a new or replaced
    /// prompt, or the preserved timestamp when re-emitted or restored after a
    /// reset).
    pub(super) fn bind(
        &mut self,
        request: &Request,
        now_ms: Option<u64>,
    ) -> (String, Option<String>, Option<u64>) {
        let token = request.token();
        let mut replaced = None;
        if let Some(index) = self.open.iter().position(|open| open.raw == request.id) {
            if self.open[index].token == token {
                return (
                    self.open[index].shown.clone(),
                    None,
                    self.open[index].asked_at_ms,
                );
            }
            replaced = Some(self.open.remove(index).shown);
        }
        if let Some(index) = self
            .set_aside
            .iter()
            .position(|open| open.raw == request.id)
        {
            let waiting = self.set_aside.remove(index);
            if waiting.token == token {
                let shown = waiting.shown.clone();
                let asked_at_ms = waiting.asked_at_ms;
                self.open.push(waiting);
                return (shown, replaced, asked_at_ms);
            }
        }
        let first = shown_id(&self.provider, request, 0);
        let times = self.asked.entry(first.clone()).or_default();
        let shown = match *times {
            0 => first,
            times => shown_id(&self.provider, request, times),
        };
        *times += 1;
        self.open.push(Open {
            shown: shown.clone(),
            raw: request.id.clone(),
            token,
            asked_at_ms: now_ms,
        });
        (shown, replaced, now_ms)
    }

    /// The provider stopped waiting on its request `raw`; the id it was
    /// shown under, if it was open.
    pub(super) fn resolve(&mut self, raw: &str) -> Option<String> {
        self.set_aside.retain(|open| open.raw != raw);
        let index = self.open.iter().position(|open| open.raw == raw)?;
        Some(self.open.remove(index).shown)
    }

    /// The conversation is shown afresh, with no prompt open. A provider that
    /// still waits on some says so at once, and those keep their ids.
    pub(super) fn reset(&mut self) {
        self.set_aside = std::mem::take(&mut self.open);
    }

    /// The provider has said which prompts it still waits on after a reset;
    /// the rest are gone.
    pub(super) fn end_reset(&mut self) {
        self.set_aside.clear();
    }

    /// The provider's own id for the open prompt shown as `shown`.
    pub(super) fn raw(&self, shown: &str) -> Option<&str> {
        self.open
            .iter()
            .find(|open| open.shown == shown)
            .map(|open| open.raw.as_str())
    }

    /// The open prompt `shown`, under the provider's own id.
    pub(super) fn raw_request(&self, shown: &Request) -> Option<Request> {
        let raw = self.raw(&shown.id)?;
        Some(Request {
            id: raw.to_owned(),
            ..shown.clone()
        })
    }
}

/// Shows `requests`, published by a helper that shows its provider's own ids,
/// under ids made here, and gives the provider's id for each. The helper
/// publishes a prompt in its state and in its transcript, in either order, so
/// its id depends on the prompt and `provider` alone. That still names one
/// prompt: only Claude runs in such a helper, and it gives each of its requests
/// a random id.
pub(super) fn bind_published(
    provider: &str,
    requests: &mut [Request],
    readings: &mut BTreeMap<String, RequestReading>,
    asked_at: &mut BTreeMap<String, u64>,
) -> BTreeMap<String, String> {
    let mut read = std::mem::take(readings);
    let mut times = std::mem::take(asked_at);
    requests
        .iter_mut()
        .map(|request| {
            let shown = shown_id(provider, request, 0);
            let raw = std::mem::replace(&mut request.id, shown.clone());
            if let Some(reading) = read.remove(&raw) {
                readings.insert(shown.clone(), reading);
            }
            if let Some(at) = times.remove(&raw) {
                asked_at.insert(shown.clone(), at);
            }
            (shown, raw)
        })
        .collect()
}

/// Whether `id` was made here. Prompts were shown under their provider's own
/// ids before.
pub fn names_one_prompt(id: &str) -> bool {
    id.strip_prefix('r').is_some_and(|digest| {
        digest.len() == 32
            && digest
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// `times` counts the earlier times `provider` asked just this. 128 bits, as
/// an agent chooses much of what it asks and could look for two prompts that
/// share a shorter one.
fn shown_id(provider: &str, request: &Request, times: u64) -> String {
    // A secret's default is hidden from whoever is shown the id, so the id
    // must not let them check a guess at it.
    let token = if request
        .fields
        .iter()
        .any(|field| field.secret && !field.initial.is_empty())
    {
        let mut hidden = request.clone();
        for field in hidden.fields.iter_mut().filter(|field| field.secret) {
            field.initial.clear();
        }
        hidden.token()
    } else {
        request.token()
    };
    let mut hash = Sha256::new();
    for part in [provider, &token, &times.to_string()] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    let digest = hash.finalize();
    // A letter first, so it is never taken for a number or an option.
    let mut id = String::from("r");
    for byte in &digest[..16] {
        let _ = write!(id, "{byte:02x}");
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{Field, PlainAnswer, RequestKind};

    fn asks(id: &str, description: &str) -> Request {
        Request {
            kind: RequestKind::Approval,
            id: id.into(),
            title: "Command approval".into(),
            description: description.into(),
            fields: Vec::new(),
            actions: Vec::new(),
            subject: None,
        }
    }

    fn of(pid: i32, start: u64) -> RequestIds {
        let mut ids = RequestIds::new();
        ids.follow(&Process { pid, start });
        ids
    }

    #[test]
    fn a_prompt_keeps_its_id_while_the_same_process_waits_on_it() {
        let request = asks("0", "ls");
        let (shown, replaced, asked_at) = of(7, 100).bind(&request, Some(1_000));
        assert_eq!(replaced, None);
        assert_eq!(asked_at, Some(1_000));
        // Another daemon attaches to the same process and reads it again.
        let mut again = of(7, 100);
        assert_eq!(
            again.bind(&request, Some(2_000)),
            (shown.clone(), None, Some(2_000))
        );
        assert_eq!(
            again.bind(&request, Some(3_000)),
            (shown.clone(), None, Some(2_000))
        );
        assert_eq!(again.raw(&shown), Some("0"));
        assert_eq!(again.raw("0"), None);
        assert_eq!(again.raw_request(&asks(&shown, "ls")), Some(request));
    }

    #[test]
    fn another_process_prompt_or_time_makes_another_id() {
        let request = asks("0", "ls");
        let (shown, _, _) = of(7, 100).bind(&request, Some(1_000));
        let mut ids = of(7, 100);
        assert_ne!(of(8, 100).bind(&request, Some(1_000)).0, shown);
        assert_ne!(of(7, 101).bind(&request, Some(1_000)).0, shown);
        assert_ne!(RequestIds::new().bind(&request, Some(1_000)).0, shown);
        assert_ne!(ids.bind(&asks("\"0\"", "ls"), Some(1_000)).0, shown);
        assert_eq!(ids.bind(&request, Some(1_000)).0, shown);
        // The same again after it was settled is another prompt each time.
        assert_eq!(ids.resolve("0"), Some(shown.clone()));
        assert_eq!(ids.resolve("0"), None);
        let (second, _, _) = ids.bind(&request, Some(2_000));
        assert_eq!(ids.resolve("0"), Some(second.clone()));
        let (third, _, _) = ids.bind(&request, Some(3_000));
        assert!(shown != second && second != third && shown != third);
        assert!([&shown, &second, &third].map(|id| names_one_prompt(id)) == [true; 3]);
        assert!(!["0", "\"0\"", "r0", ""].into_iter().any(names_one_prompt));
        assert_eq!(ids.raw(&shown), None);
        assert_eq!(ids.raw(&second), None);
        assert_eq!(ids.raw(&third), Some("0"));
    }

    #[test]
    fn a_prompt_that_changes_replaces_the_one_that_was_read() {
        let mut ids = of(7, 100);
        let (listing, _, asked_listing) = ids.bind(&asks("0", "ls"), Some(1_000));
        assert_eq!(asked_listing, Some(1_000));
        let (removal, replaced, asked_removal) = ids.bind(&asks("0", "rm -r build"), Some(5_000));
        assert_ne!(removal, listing);
        assert_eq!(replaced.as_deref(), Some(listing.as_str()));
        assert_eq!(asked_removal, Some(5_000));
        assert_eq!(ids.raw(&listing), None);
        // Nor does the first id come back with what it named.
        let (listing_again, replaced, asked_again) = ids.bind(&asks("0", "ls"), Some(9_000));
        assert_ne!(listing_again, listing);
        assert_eq!(replaced, Some(removal));
        assert_eq!(asked_again, Some(9_000));
    }

    #[test]
    fn a_prompt_still_open_after_a_reset_keeps_its_id() {
        let mut ids = of(7, 100);
        let (listing, _, listing_at) = ids.bind(&asks("0", "ls"), Some(1_000));
        let (removal, _, removal_at) = ids.bind(&asks("1", "rm -r build"), Some(2_000));
        assert_eq!(listing_at, Some(1_000));
        assert_eq!(removal_at, Some(2_000));
        for later in [5_000, 9_000] {
            ids.reset();
            assert_eq!(ids.raw(&listing), None);
            assert_eq!(
                ids.bind(&asks("0", "ls"), Some(later)),
                (listing.clone(), None, Some(1_000))
            );
            assert_eq!(
                ids.bind(&asks("1", "rm -r build"), Some(later)),
                (removal.clone(), None, Some(2_000))
            );
            ids.end_reset();
        }
        assert_eq!(ids.raw(&listing), Some("0"));
        assert_eq!(ids.raw(&removal), Some("1"));
    }

    #[test]
    fn a_prompt_that_changes_settles_or_comes_later_after_a_reset_has_another_id() {
        let mut ids = of(7, 100);
        let (listing, _, _) = ids.bind(&asks("0", "ls"), Some(1_000));
        ids.reset();
        let (removal, replaced, asked_removal) = ids.bind(&asks("0", "rm -r build"), Some(4_000));
        assert_ne!(removal, listing);
        assert_eq!(replaced, None);
        assert_eq!(asked_removal, Some(4_000));
        assert_eq!(ids.raw(&listing), None);

        ids.reset();
        assert_eq!(ids.resolve("0"), None);
        let (settled, _, asked_settled) = ids.bind(&asks("0", "rm -r build"), Some(6_000));
        assert_ne!(settled, removal);
        assert_eq!(asked_settled, Some(6_000));

        ids.reset();
        ids.end_reset();
        let (later, _, asked_later) = ids.bind(&asks("0", "rm -r build"), Some(8_000));
        assert!(later != settled && later != removal);
        assert_eq!(asked_later, Some(8_000));
        assert_eq!(ids.raw(&settled), None);
    }

    #[test]
    fn no_id_outlasts_the_process_that_asked() {
        let request = asks("0", "ls");
        for reset in [false, true] {
            let mut ids = of(7, 100);
            let (before, _, _) = ids.bind(&request, Some(1_000));
            if reset {
                ids.reset();
            }
            ids.follow(&Process { pid: 8, start: 200 });
            assert_eq!(ids.raw(&before), None);
            assert_ne!(ids.bind(&request, Some(2_000)).0, before);
            assert_eq!(ids.raw(&before), None);
        }
    }

    #[test]
    fn an_id_can_be_typed_in_a_shell_as_it_is() {
        let (shown, _, _) = of(7, 100).bind(&asks("\"$(id)\"", "ls"), Some(1_000));
        assert_eq!(shown.len(), 33);
        assert!(shown.starts_with('r'));
        assert!(
            shown[1..]
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        );
    }

    #[test]
    fn an_id_says_nothing_of_a_secret_default_yet_changes_with_it() {
        let with = |initial: &str| Request {
            fields: vec![Field {
                id: "token".into(),
                label: "Token".into(),
                description: String::new(),
                choices: Vec::new(),
                multiple: false,
                secret: true,
                choices_only: false,
                initial: initial.into(),
            }],
            ..asks("0", "Sign in")
        };
        let (one, _, _) = of(7, 100).bind(&with("one"), Some(1_000));
        let mut ids = of(7, 100);
        assert_eq!(ids.bind(&with("two"), Some(1_000)).0, one);
        let (changed, replaced, _) = ids.bind(&with("one"), Some(2_000));
        assert_ne!(changed, one);
        assert_eq!(replaced, Some(one));
    }

    #[test]
    fn what_a_helper_published_reads_the_same_wherever_it_was_published() {
        let published = || {
            (
                vec![asks("0", "ls"), asks("1", "ls")],
                BTreeMap::from([(
                    "1".to_owned(),
                    RequestReading {
                        line: None,
                        answers: BTreeMap::from([("allow".to_owned(), PlainAnswer::Allow)]),
                    },
                )]),
                BTreeMap::from([("0".to_owned(), 1_000), ("1".to_owned(), 2_000)]),
            )
        };
        let (mut requests, mut readings, mut asked_at) = published();
        let raw = bind_published("helper:7:100", &mut requests, &mut readings, &mut asked_at);
        assert_eq!(raw[&requests[0].id], "0");
        assert_eq!(raw[&requests[1].id], "1");
        assert_eq!(readings.len(), 1);
        assert!(readings.contains_key(&requests[1].id));
        assert_eq!(asked_at.get(&requests[0].id), Some(&1_000));
        assert_eq!(asked_at.get(&requests[1].id), Some(&2_000));
        let (mut again, mut readings, mut asked_at) = published();
        assert_eq!(
            bind_published("helper:7:100", &mut again, &mut readings, &mut asked_at),
            raw
        );
        assert_eq!(again, requests);
        let (mut restarted, mut readings, mut asked_at) = published();
        bind_published("helper:8:100", &mut restarted, &mut readings, &mut asked_at);
        assert!(!raw.contains_key(&restarted[0].id));
        assert_eq!(asked_at.get(&restarted[0].id), Some(&1_000));
    }

    #[test]
    fn asked_at_is_stamped_once_preserved_across_reemit_and_reset_and_refreshed_on_replace() {
        let mut ids = of(7, 100);
        let (shown, replaced, first) = ids.bind(&asks("0", "cargo test"), Some(10_000));
        assert_eq!(replaced, None);
        assert_eq!(first, Some(10_000));

        // Duplicate re-emit keeps original id and timestamp.
        let (again, replaced, kept) = ids.bind(&asks("0", "cargo test"), Some(25_000));
        assert_eq!(again, shown);
        assert_eq!(replaced, None);
        assert_eq!(kept, Some(10_000));

        // Reset + re-emit preserves original id and timestamp.
        ids.reset();
        let (restored, replaced, kept_after_reset) =
            ids.bind(&asks("0", "cargo test"), Some(40_000));
        ids.end_reset();
        assert_eq!(restored, shown);
        assert_eq!(replaced, None);
        assert_eq!(kept_after_reset, Some(10_000));

        // Different content under same raw id gets a new id and refreshed timestamp.
        let (next, replaced, refreshed) = ids.bind(&asks("0", "cargo clippy"), Some(55_000));
        assert_ne!(next, shown);
        assert_eq!(replaced, Some(shown));
        assert_eq!(refreshed, Some(55_000));
    }
}
