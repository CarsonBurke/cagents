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

    /// The id to show `request` under, and the id of the prompt it takes the
    /// place of, when the provider asks something else under the same id.
    pub(super) fn bind(&mut self, request: &Request) -> (String, Option<String>) {
        let token = request.token();
        let mut replaced = None;
        if let Some(index) = self.open.iter().position(|open| open.raw == request.id) {
            if self.open[index].token == token {
                return (self.open[index].shown.clone(), None);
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
                self.open.push(waiting);
                return (shown, replaced);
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
        });
        (shown, replaced)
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
) -> BTreeMap<String, String> {
    let mut read = std::mem::take(readings);
    requests
        .iter_mut()
        .map(|request| {
            let shown = shown_id(provider, request, 0);
            let raw = std::mem::replace(&mut request.id, shown.clone());
            if let Some(reading) = read.remove(&raw) {
                readings.insert(shown.clone(), reading);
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
        let (shown, replaced) = of(7, 100).bind(&request);
        assert_eq!(replaced, None);
        // Another daemon attaches to the same process and reads it again.
        let mut again = of(7, 100);
        assert_eq!(again.bind(&request), (shown.clone(), None));
        assert_eq!(again.bind(&request), (shown.clone(), None));
        assert_eq!(again.raw(&shown), Some("0"));
        assert_eq!(again.raw("0"), None);
        assert_eq!(again.raw_request(&asks(&shown, "ls")), Some(request));
    }

    #[test]
    fn another_process_prompt_or_time_makes_another_id() {
        let request = asks("0", "ls");
        let (shown, _) = of(7, 100).bind(&request);
        let mut ids = of(7, 100);
        assert_ne!(of(8, 100).bind(&request).0, shown);
        assert_ne!(of(7, 101).bind(&request).0, shown);
        assert_ne!(RequestIds::new().bind(&request).0, shown);
        assert_ne!(ids.bind(&asks("\"0\"", "ls")).0, shown);
        assert_eq!(ids.bind(&request).0, shown);
        // The same again after it was settled is another prompt each time.
        assert_eq!(ids.resolve("0"), Some(shown.clone()));
        assert_eq!(ids.resolve("0"), None);
        let (second, _) = ids.bind(&request);
        assert_eq!(ids.resolve("0"), Some(second.clone()));
        let (third, _) = ids.bind(&request);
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
        let (listing, _) = ids.bind(&asks("0", "ls"));
        let (removal, replaced) = ids.bind(&asks("0", "rm -r build"));
        assert_ne!(removal, listing);
        assert_eq!(replaced.as_deref(), Some(listing.as_str()));
        assert_eq!(ids.raw(&listing), None);
        // Nor does the first id come back with what it named.
        let (listing_again, replaced) = ids.bind(&asks("0", "ls"));
        assert_ne!(listing_again, listing);
        assert_eq!(replaced, Some(removal));
    }

    #[test]
    fn a_prompt_still_open_after_a_reset_keeps_its_id() {
        let mut ids = of(7, 100);
        let (listing, _) = ids.bind(&asks("0", "ls"));
        let (removal, _) = ids.bind(&asks("1", "rm -r build"));
        for _ in 0..2 {
            ids.reset();
            assert_eq!(ids.raw(&listing), None);
            assert_eq!(ids.bind(&asks("0", "ls")), (listing.clone(), None));
            assert_eq!(ids.bind(&asks("1", "rm -r build")), (removal.clone(), None));
            ids.end_reset();
        }
        assert_eq!(ids.raw(&listing), Some("0"));
        assert_eq!(ids.raw(&removal), Some("1"));
    }

    #[test]
    fn a_prompt_that_changes_settles_or_comes_later_after_a_reset_has_another_id() {
        let mut ids = of(7, 100);
        let (listing, _) = ids.bind(&asks("0", "ls"));
        ids.reset();
        let (removal, replaced) = ids.bind(&asks("0", "rm -r build"));
        assert_ne!(removal, listing);
        assert_eq!(replaced, None);
        assert_eq!(ids.raw(&listing), None);

        ids.reset();
        assert_eq!(ids.resolve("0"), None);
        let (settled, _) = ids.bind(&asks("0", "rm -r build"));
        assert_ne!(settled, removal);

        ids.reset();
        ids.end_reset();
        let (later, _) = ids.bind(&asks("0", "rm -r build"));
        assert!(later != settled && later != removal);
        assert_eq!(ids.raw(&settled), None);
    }

    #[test]
    fn no_id_outlasts_the_process_that_asked() {
        let request = asks("0", "ls");
        for reset in [false, true] {
            let mut ids = of(7, 100);
            let (before, _) = ids.bind(&request);
            if reset {
                ids.reset();
            }
            ids.follow(&Process { pid: 8, start: 200 });
            assert_eq!(ids.raw(&before), None);
            assert_ne!(ids.bind(&request).0, before);
            assert_eq!(ids.raw(&before), None);
        }
    }

    #[test]
    fn an_id_can_be_typed_in_a_shell_as_it_is() {
        let (shown, _) = of(7, 100).bind(&asks("\"$(id)\"", "ls"));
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
        let (one, _) = of(7, 100).bind(&with("one"));
        let mut ids = of(7, 100);
        assert_eq!(ids.bind(&with("two")).0, one);
        let (changed, replaced) = ids.bind(&with("one"));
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
            )
        };
        let (mut requests, mut readings) = published();
        let raw = bind_published("helper:7:100", &mut requests, &mut readings);
        assert_eq!(raw[&requests[0].id], "0");
        assert_eq!(raw[&requests[1].id], "1");
        assert_eq!(readings.len(), 1);
        assert!(readings.contains_key(&requests[1].id));
        let (mut again, mut readings) = published();
        assert_eq!(
            bind_published("helper:7:100", &mut again, &mut readings),
            raw
        );
        assert_eq!(again, requests);
        let (mut restarted, mut readings) = published();
        bind_published("helper:8:100", &mut restarted, &mut readings);
        assert!(!raw.contains_key(&restarted[0].id));
    }
}
