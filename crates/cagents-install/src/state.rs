//! What an installation remembers beyond its links: `state.json`.
//!
//! Every part is optional and read on its own. A part this version does not
//! know, or knows in another shape, it leaves as it is. Inside a part it keeps
//! only what it knows, so a later version that has more to remember gives it
//! a part of its own. A damaged file is an empty one: all of it can be found
//! out again.

use crate::{At, Install, Lock, Result, Tree, layout::read_bounded, network::later};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use std::{
    io::ErrorKind,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const STATE: &str = "state.json";
const LIMIT: u64 = 1 << 20;
/// Only the newest matter: older versions are not offered again anyway.
const MAX_FAILED: usize = 16;
/// Another computer repeats a press for days at most.
const MAX_PRESSES: usize = 16;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    /// The version being fetched or waiting to be tried out.
    pub staged: Option<Staged>,
    /// The version somebody wants this computer to run, also before the feed
    /// offers it. It stays until that version is selected, or refused for good.
    pub wanted: Option<Wanted>,
    /// The presses that were counted already.
    pub presses: Vec<String>,
    /// What was pressed for on this computer, for the linked ones. It stays,
    /// so that one which was off can still follow. An agent's press for a later
    /// version doesn't replace a person's, as it may not reach every computer.
    pub targets: Vec<Target>,
    /// Versions that did not work here, or that somebody went back from.
    pub failed: Vec<Failed>,
    /// Versions their publisher took back.
    pub withdrawn: Vec<Withdrawn>,
    /// The nightly offered to those who want them, as last seen. 0.2.20 and
    /// 0.2.21 read it under this name too.
    pub candidate: Option<String>,
    /// The last nightly not to be offered any more, nor any before it but
    /// [`State::candidate`]. Older versions don't know it.
    pub withheld: Option<String>,
    /// The turn and the number of the newest signed status seen, so that an
    /// old one cannot be passed off as new.
    pub status_turn: u64,
    pub status_number: u64,
    /// The last look at the feed.
    pub checked: Option<Checked>,
    /// What another version keeps here.
    pub(crate) other: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Staged {
    /// Its folder's name.
    pub tree: String,
    pub version: String,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub tried: bool,
    /// Somebody asked for this very version, so it stays also if it is not
    /// offered to everybody, or not any more.
    #[serde(default)]
    pub asked: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wanted {
    pub version: String,
    /// Who asked, such as another computer's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// The one press of a button this comes from, which may arrive here
    /// several times.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub press: Option<String>,
    /// Somebody named this very version here, so it is fetched also if it isn't
    /// offered to everybody.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub named: bool,
    /// How many times this computer has already tried to switch to this version
    /// for the current press, so an unexpected failure loop stops until a
    /// person presses again.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tries: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// The version that every linked computer is to have.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub version: String,
    /// The press that asked for it. Without one the others only get ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub press: Option<String>,
    /// Whether an agent pressed, which counts only for computers that agents
    /// here may use.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent: bool,
    /// When that was, in seconds since 1970.
    #[serde(default)]
    pub at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failed {
    /// Its folder's name.
    pub tree: String,
    pub version: String,
    /// One sentence a person can read.
    pub reason: String,
    /// Seconds since 1970.
    pub at: u64,
    /// When it may be offered again without anybody asking for it, in seconds
    /// since 1970; never without this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<u64>,
}

/// Only what concerns this computer: one that was taken back for others is
/// not here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Withdrawn {
    pub version: String,
    pub reason: String,
    /// Whether whoever runs it should go back, not just stay where they are.
    #[serde(default)]
    pub go_back: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checked {
    /// Seconds since 1970.
    pub at: u64,
    /// The newest version offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Why there is no answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Failed {
    /// Whether this failure still refuses the version at `now`. One with a
    /// retry time in the past has expired; one from the future was written
    /// while the clock was wrong and says nothing about how long it has been.
    pub(crate) fn is_active(&self, now: u64) -> bool {
        self.retry
            .is_none_or(|retry| (self.at..retry).contains(&now))
    }
}

impl State {
    /// Whether `tree` did not work here, or somebody went back from it. When
    /// it may be offered again makes no difference.
    pub(crate) fn has_failed(&self, tree: &str) -> bool {
        self.failed.iter().any(|failed| failed.tree == tree)
    }

    /// Whether `tree` was tried here and did not work, or its version was
    /// taken back, so that it is not offered.
    pub fn refuses(&self, tree: &str, version: &str) -> bool {
        let now = now().as_secs();
        self.failed
            .iter()
            .any(|failed| failed.tree == tree && failed.is_active(now))
            || self.withdrawn.iter().any(|it| it.version == version)
    }

    /// Whether `version` is newer than what everybody is offered, as far as the
    /// last look knows.
    pub fn is_nightly(&self, version: &str) -> bool {
        let latest = self.checked.as_ref();
        let latest = latest.and_then(|checked| checked.version.as_deref());
        latest.is_some_and(|latest| later(version, latest))
    }

    /// Somebody asks for a version, even if it did not work here before.
    /// Returns false, and changes nothing, for a press that was counted
    /// already: whatever came of it stands.
    pub fn want(&mut self, wanted: Wanted) -> bool {
        if let Some(press) = &wanted.press
            && !self.count(press.clone())
        {
            return false;
        }
        self.failed
            .retain(|failed| failed.version != wanted.version);
        self.wanted = Some(wanted);
        true
    }

    /// Remembers that `press` was heard. Returns false if it was before.
    pub(crate) fn count(&mut self, press: String) -> bool {
        let new = !self.presses.contains(&press);
        if new {
            self.presses.push(press);
        }
        new
    }

    /// `tree` is selected, also if it did not work here on another day.
    pub(crate) fn worked(&mut self, tree: &Tree) {
        // It may be a later one than somebody asked for.
        self.wanted
            .take_if(|wanted| !later(&wanted.version, tree.version()));
        self.failed.retain(|failed| failed.tree != tree.name());
    }

    /// `version` is refused: nobody waits for it any more.
    fn settled(&mut self, version: &str) {
        self.wanted.take_if(|wanted| wanted.version == version);
    }

    fn read(bytes: &[u8]) -> Self {
        let mut fields: Map<String, Value> = serde_json::from_slice(bytes).unwrap_or_default();
        Self {
            staged: take(&mut fields, "staged"),
            wanted: take(&mut fields, "wanted"),
            presses: take(&mut fields, "presses").unwrap_or_default(),
            targets: take_each(&mut fields, "targets"),
            failed: take_each(&mut fields, "failed"),
            withdrawn: take_each(&mut fields, "withdrawn"),
            candidate: take(&mut fields, "candidate"),
            withheld: take(&mut fields, "withheld"),
            status_turn: take(&mut fields, "status_turn").unwrap_or_default(),
            status_number: take(&mut fields, "status_number").unwrap_or_default(),
            checked: take(&mut fields, "checked"),
            other: fields,
        }
    }

    fn write(&self) -> Vec<u8> {
        let mut fields = self.other.clone();
        let mut put = |name: &str, value: Value| {
            let empty = value.is_null() || value.as_array().is_some_and(Vec::is_empty);
            if !empty && value != 0 {
                fields.insert(name.to_owned(), value);
            }
        };
        put("staged", json(&self.staged));
        put("wanted", json(&self.wanted));
        let old = self.presses.len().saturating_sub(MAX_PRESSES);
        put("presses", json(&self.presses[old..]));
        put("targets", json(&self.targets));
        let old = self.failed.len().saturating_sub(MAX_FAILED);
        put("failed", json(&self.failed[old..]));
        put("withdrawn", json(&self.withdrawn));
        put("candidate", json(&self.candidate));
        put("withheld", json(&self.withheld));
        put("status_turn", json(&self.status_turn));
        put("status_number", json(&self.status_number));
        put("checked", json(&self.checked));
        let mut bytes = serde_json::to_vec_pretty(&fields).expect("JSON values are JSON");
        bytes.push(b'\n');
        bytes
    }
}

fn json<T: Serialize + ?Sized>(value: &T) -> Value {
    serde_json::to_value(value).expect("plain fields are JSON")
}

/// Takes a field out, unless it has another shape than this version's.
fn take<T: DeserializeOwned>(fields: &mut Map<String, Value>, name: &str) -> Option<T> {
    let value = T::deserialize(fields.get(name)?).ok()?;
    fields.remove(name);
    Some(value)
}

/// One unreadable entry does not hide the others.
fn take_each<T: DeserializeOwned>(fields: &mut Map<String, Value>, name: &str) -> Vec<T> {
    take::<Vec<Value>>(fields, name)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| serde_json::from_value(entry).ok())
        .collect()
}

/// The time since 1970.
pub(crate) fn now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

impl Install {
    /// What is remembered; nothing if the file is missing or damaged.
    pub fn state(&self) -> State {
        self.read_state().unwrap_or_else(|error| {
            tracing::warn!(%error, "unreadable install state");
            State::default()
        })
    }

    /// The same, but an error when the file cannot be read just now.
    pub(crate) fn read_state(&self) -> Result<State> {
        let path = self.prefix().join(STATE);
        match read_bounded(&path, LIMIT) {
            Ok(bytes) => Ok(State::read(&bytes)),
            Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) => {
                Ok(State::default())
            }
            Err(error) => Err(error).at(&path),
        }
    }

    /// Remembers that `tree` is not to be offered, for a while or until
    /// somebody asks for it. Whoever wants it already gets it after the while.
    pub fn refuse(
        &self,
        lock: &Lock,
        tree: &Tree,
        reason: &str,
        pause: Option<Duration>,
    ) -> Result<()> {
        self.refuse_named(lock, tree.name(), tree.version(), reason, pause)
    }

    /// The same for one that is not here, or not completely: `tree` is the
    /// name its folder would have.
    pub fn refuse_named(
        &self,
        lock: &Lock,
        tree: &str,
        version: &str,
        reason: &str,
        pause: Option<Duration>,
    ) -> Result<()> {
        self.check(lock)?;
        let unset = self.unset_next(tree);
        let at = now().as_secs();
        self.update_state(lock, |state| {
            if pause.is_none() {
                state.settled(version);
            }
            state.failed.retain(|failed| failed.tree != tree);
            state.failed.push(Failed {
                tree: tree.to_owned(),
                version: version.to_owned(),
                reason: reason.to_owned(),
                at,
                retry: pause.map(|pause| at.saturating_add(pause.as_secs())),
            });
        })?;
        unset
    }

    /// Records one automatic switch attempt for `tree` against the current
    /// `wanted` entry (when `tree` reaches `wanted.version`), up to `limit`
    /// attempts.
    ///
    /// Returns `Ok(true)` if the attempt may proceed (having persisted the
    /// incremented count), or `Ok(false)` if `limit` attempts were already made
    /// for this press. When `refuse_reason` is `Some(reason)`, reaching `limit`
    /// also marks `tree` permanently failed with `reason`, unsets `next`, and
    /// clears `state.wanted` so nothing retries until a person presses again.
    pub fn count_try(
        &self,
        lock: &Lock,
        tree: &Tree,
        limit: u32,
        refuse_reason: Option<&str>,
    ) -> Result<bool> {
        self.check(lock)?;
        let before = self.read_state()?;
        let Some(wanted) = before.wanted.as_ref() else {
            return Ok(true);
        };
        if later(&wanted.version, tree.version()) {
            return Ok(true);
        }
        if wanted.tries >= limit {
            if let Some(reason) = refuse_reason {
                self.refuse(lock, tree, reason, None)?;
                self.update_state(lock, |state| {
                    state
                        .wanted
                        .take_if(|wanted| !later(&wanted.version, tree.version()));
                })?;
            }
            return Ok(false);
        }
        self.update_state(lock, |state| {
            if let Some(wanted) = state.wanted.as_mut()
                && !later(&wanted.version, tree.version())
            {
                wanted.tries = wanted.tries.saturating_add(1);
            }
        })?;
        Ok(true)
    }

    /// Undoes one counted automatic switch attempt when the replacement was put
    /// off (for example because an installer held the launch fence) before any
    /// hand-off happened.
    pub fn uncount_try(&self, lock: &Lock, tree: &Tree) -> Result<()> {
        self.check(lock)?;
        self.update_state(lock, |state| {
            if let Some(wanted) = state.wanted.as_mut()
                && !later(&wanted.version, tree.version())
            {
                wanted.tries = wanted.tries.saturating_sub(1);
            }
        })?;
        Ok(())
    }

    /// Changes what is remembered, in one step.
    ///
    /// # Errors
    ///
    /// Also when it cannot be read just now, which is no reason to forget it.
    pub fn update_state(&self, lock: &Lock, change: impl FnOnce(&mut State)) -> Result<State> {
        self.check(lock)?;
        let before = self.read_state()?;
        let mut state = before.clone();
        change(&mut state);
        if state != before {
            self.replace(STATE, &state.write(), 0o600)?;
        }
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::tests::Fixture;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn a_later_version_that_works_is_what_was_asked_for_too() {
        let (fixture, trees) = Fixture::new(&["0.2.22"]);
        let lock = fixture.lock();
        let still_wants = |version: &str| {
            let state = fixture.install.update_state(&lock, |state| {
                state.wanted = Some(Wanted {
                    version: version.into(),
                    ..Wanted::default()
                });
                state.worked(&trees[0]);
            });
            state.unwrap().wanted.is_some()
        };
        assert!(!still_wants("0.2.21"));
        assert!(!still_wants("0.2.22"));
        assert!(still_wants("0.2.23"));
    }

    /// From what 0.2.21 wrote down too.
    #[test]
    fn a_version_newer_than_the_one_for_everybody_is_a_nightly() {
        let read = |text: &str| State::read(text.as_bytes());
        let state = read(
            r#"{"candidate":"0.2.23","checked":{"at":5,"version":"0.2.22","error":"offline"}}"#,
        );
        assert!(state.is_nightly("0.2.23"));
        assert!(!state.is_nightly("0.2.22") && !state.is_nightly("0.2.21"));
        // Nobody knows yet what everybody is offered.
        for text in [r#"{"candidate":"0.2.23"}"#, r#"{"checked":{"at":5}}"#, "{"] {
            assert!(!read(text).is_nightly("0.2.23"), "{text}");
        }
    }

    #[test]
    fn the_parts_another_version_wrote_are_kept() {
        let (fixture, _) = Fixture::new(&["0.2.20"]);
        let path = fixture.install.prefix().join(STATE);
        fs::write(
            &path,
            r#"{"later":{"a":1},"wanted":{"version":"0.2.21","urgent":true},
                "failed":[{"nonsense":1},{"tree":"t","version":"0.2.19","reason":"r","at":5}],
                "checked":"not a record"}"#,
        )
        .unwrap();
        let state = fixture.install.state();
        assert_eq!(state.wanted.as_ref().unwrap().version, "0.2.21");
        assert_eq!(state.failed.len(), 1);
        assert_eq!(state.checked, None);
        assert!(state.refuses("t", "0.2.19"));
        assert!(!state.refuses("other build", "0.2.19"));
        fixture
            .install
            .update_state(&fixture.lock(), |state| state.wanted = None)
            .unwrap();
        let written: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(written["later"]["a"], 1);
        assert_eq!(written["checked"], "not a record");
        assert!(written.get("wanted").is_none());
        assert_eq!(fixture.install.state().failed.len(), 1);
        // Until this version has something to say about it itself.
        let checked = Checked {
            at: 5,
            version: None,
            error: None,
        };
        fixture
            .install
            .update_state(&fixture.lock(), |state| {
                state.checked = Some(checked.clone());
            })
            .unwrap();
        assert_eq!(fixture.install.state().checked, Some(checked));
    }

    #[test]
    fn everything_is_remembered() {
        let (fixture, _) = Fixture::new(&["0.2.20"]);
        let all = State {
            staged: Some(Staged {
                tree: "0.2.22-0123456789ab".into(),
                version: "0.2.22".into(),
                verified: true,
                tried: true,
                asked: true,
            }),
            wanted: Some(Wanted {
                version: "0.2.22".into(),
                by: Some("a laptop".into()),
                press: Some("a".into()),
                named: true,
                tries: 2,
            }),
            presses: vec!["a".into()],
            targets: vec![Target {
                version: "0.2.22".into(),
                press: Some("a".into()),
                agent: true,
                at: 5,
            }],
            failed: vec![Failed {
                tree: "0.2.21-0123456789ab".into(),
                version: "0.2.21".into(),
                reason: "it did not open".into(),
                at: 5,
                retry: Some(6),
            }],
            withdrawn: vec![Withdrawn {
                version: "0.2.19".into(),
                reason: "it is slow".into(),
                go_back: true,
            }],
            candidate: Some("0.2.23".into()),
            withheld: Some("0.2.22".into()),
            status_turn: 2,
            status_number: 7,
            checked: Some(Checked {
                at: 8,
                version: Some("0.2.22".into()),
                error: Some("offline".into()),
            }),
            other: Map::new(),
        };
        fixture
            .install
            .update_state(&fixture.lock(), |state| *state = all.clone())
            .unwrap();
        assert_eq!(fixture.install.state(), all);
    }

    /// 0.2.22 and older keep `withheld` without knowing it, and go on reading
    /// `candidate`.
    #[test]
    fn a_withheld_nightly_lies_beside_what_older_versions_read() {
        let (fixture, _) = Fixture::new(&["0.2.20"]);
        let path = fixture.install.prefix().join(STATE);
        fs::write(
            &path,
            "{\n  \"candidate\": \"0.2.22\",\n  \"status_number\": 3\n}\n",
        )
        .unwrap();
        let state = fixture.install.state();
        assert_eq!(state.candidate.as_deref(), Some("0.2.22"));
        assert_eq!(state.withheld, None);
        let withhold = |withheld: Option<&str>| {
            let withheld = withheld.map(Into::into);
            let change = |state: &mut State| state.withheld = withheld;
            let lock = fixture.lock();
            fixture.install.update_state(&lock, change).unwrap();
            // The order of the keys depends on the features of the build.
            serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap()
        };
        assert_eq!(
            withhold(Some("0.2.21")),
            serde_json::json!({"candidate": "0.2.22", "status_number": 3, "withheld": "0.2.21"})
        );
        assert_eq!(fixture.install.state().withheld.as_deref(), Some("0.2.21"));
        assert_eq!(
            withhold(None),
            serde_json::json!({"candidate": "0.2.22", "status_number": 3})
        );
    }

    #[test]
    fn a_file_that_cannot_be_read_just_now_is_not_forgotten() {
        let (fixture, _) = Fixture::new(&["0.2.20"]);
        let path = fixture.install.prefix().join(STATE);
        let text = r#"{"status_number":7}"#;
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&path).is_ok() {
            // Root reads everything.
            return;
        }
        let change = |state: &mut State| state.withdrawn.clear();
        assert!(
            fixture
                .install
                .update_state(&fixture.lock(), change)
                .is_err()
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn a_damaged_file_is_an_empty_one() {
        let (fixture, _) = Fixture::new(&["0.2.20"]);
        for damage in [&b"{"[..], b"", b"[]", b"\xff\x00"] {
            fs::write(fixture.install.prefix().join(STATE), damage).unwrap();
            assert_eq!(fixture.install.state(), State::default());
            let withdrawn = Withdrawn {
                version: "0.2.21".into(),
                reason: "it lost messages".into(),
                go_back: true,
            };
            let state = fixture
                .install
                .update_state(&fixture.lock(), |state| {
                    state.withdrawn = vec![withdrawn.clone()];
                    state.status_number = 7;
                })
                .unwrap();
            assert!(state.refuses("any", "0.2.21"));
            assert_eq!(fixture.install.state(), state);
        }
    }

    #[test]
    fn a_version_that_failed_is_offered_again_after_its_pause() {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21"]);
        let (install, lock) = (&fixture.install, fixture.lock());
        let refused = |pause| {
            install.set_next(&lock, Some(&trees[1])).unwrap();
            install
                .refuse(&lock, &trees[1], "it did not open", pause)
                .unwrap();
            assert!(install.next().unwrap().is_none());
            assert_eq!(install.state().failed.len(), 1);
            install.state().refuses(trees[1].name(), "0.2.21")
        };
        assert!(refused(Some(Duration::from_secs(24 * 60 * 60))));
        assert!(!refused(Some(Duration::ZERO)));
        assert!(refused(Some(Duration::MAX)));
        // Written while the clock was a year ahead.
        let ahead = install.update_state(&lock, |state| state.failed[0].at += 365 * 24 * 60 * 60);
        assert!(!ahead.unwrap().refuses(trees[1].name(), "0.2.21"));
        assert!(refused(None));
        // Unless somebody asks for it.
        let want = |press: Option<&str>| {
            let mut counted = false;
            let state = install.update_state(&lock, |state| {
                counted = state.want(Wanted {
                    version: "0.2.21".into(),
                    press: press.map(Into::into),
                    ..Wanted::default()
                });
            });
            let refused = state.unwrap().refuses(trees[1].name(), "0.2.21");
            (counted, refused)
        };
        assert_eq!(want(None), (true, false));
        assert!(refused(Some(Duration::from_secs(60 * 60))));
        assert!(install.state().wanted.is_some());
        assert!(refused(None));
        assert_eq!(install.state().wanted, None);
        // A press counts once, however often it arrives.
        assert_eq!(want(Some("a")), (true, false));
        assert!(refused(None));
        assert_eq!(want(Some("a")), (false, true));
        assert_eq!(install.state().wanted, None);
        assert_eq!(want(Some("b")), (true, false));
        install.keep(&lock, &trees[1]).unwrap();
        assert_eq!(install.state().wanted, None);
        assert_eq!(install.state().presses, ["a", "b"]);
    }

    #[test]
    fn a_version_that_is_not_here_can_be_refused() {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21"]);
        let (install, lock) = (&fixture.install, fixture.lock());
        install.set_next(&lock, Some(&trees[1])).unwrap();
        let tree = "0.2.22-0123456789ab";
        for _ in 0..2 {
            install
                .refuse_named(&lock, tree, "0.2.22", "it needs more space", None)
                .unwrap();
        }
        assert!(install.state().refuses(tree, "0.2.22"));
        assert_eq!(install.state().failed.len(), 1);
        // The one that waits is another one.
        assert!(install.next().unwrap().is_some());
    }

    #[test]
    fn only_the_newest_failures_are_kept() {
        let (fixture, _) = Fixture::new(&["0.2.20"]);
        fixture
            .install
            .update_state(&fixture.lock(), |state| {
                state.presses = (0..40).map(|number| number.to_string()).collect();
                state.failed = (0..40)
                    .map(|number| Failed {
                        tree: number.to_string(),
                        version: "1".into(),
                        reason: String::new(),
                        at: number,
                        retry: None,
                    })
                    .collect();
            })
            .unwrap();
        let failed = fixture.install.state().failed;
        assert_eq!(failed.len(), MAX_FAILED);
        assert_eq!(failed.last().unwrap().at, 39);
        let presses = fixture.install.state().presses;
        assert_eq!(presses.len(), MAX_PRESSES);
        assert_eq!(presses.last().unwrap(), "39");
    }

    #[test]
    fn count_try_stops_automatic_retries_and_resets_on_new_press() {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21"]);
        let (install, lock) = (&fixture.install, fixture.lock());
        install.set_next(&lock, Some(&trees[1])).unwrap();
        install
            .update_state(&lock, |state| {
                state.want(Wanted {
                    version: "0.2.21".into(),
                    press: Some("p1".into()),
                    ..Wanted::default()
                });
            })
            .unwrap();

        let reason = "It didn't finish taking over after 3 tries";
        assert!(
            install
                .count_try(&lock, &trees[1], 3, Some(reason))
                .unwrap()
        );
        assert_eq!(install.state().wanted.as_ref().unwrap().tries, 1);
        // Uncounting a put-off attempt restores tries back to 0 (and saturates at 0).
        install.uncount_try(&lock, &trees[1]).unwrap();
        assert_eq!(install.state().wanted.as_ref().unwrap().tries, 0);
        install.uncount_try(&lock, &trees[1]).unwrap();
        assert_eq!(install.state().wanted.as_ref().unwrap().tries, 0);
        assert!(
            install
                .count_try(&lock, &trees[1], 3, Some(reason))
                .unwrap()
        );
        assert_eq!(install.state().wanted.as_ref().unwrap().tries, 1);
        assert!(
            install
                .count_try(&lock, &trees[1], 3, Some(reason))
                .unwrap()
        );
        assert_eq!(install.state().wanted.as_ref().unwrap().tries, 2);
        assert!(
            install
                .count_try(&lock, &trees[1], 3, Some(reason))
                .unwrap()
        );
        assert_eq!(install.state().wanted.as_ref().unwrap().tries, 3);

        // Fourth attempt hits the limit: permanent refusal, next unset, wanted cleared.
        assert!(
            !install
                .count_try(&lock, &trees[1], 3, Some(reason))
                .unwrap()
        );
        let state = install.state();
        assert_eq!(state.wanted, None);
        assert!(install.next().unwrap().is_none());
        assert_eq!(state.failed.len(), 1);
        assert_eq!(state.failed[0].version, "0.2.21");
        assert_eq!(state.failed[0].reason, reason);
        assert_eq!(state.failed[0].retry, None);

        // A new press resets tries and clears the refusal.
        install
            .update_state(&lock, |state| {
                state.want(Wanted {
                    version: "0.2.21".into(),
                    press: Some("p2".into()),
                    ..Wanted::default()
                });
            })
            .unwrap();
        assert_eq!(install.state().wanted.as_ref().unwrap().tries, 0);
        assert!(install.state().failed.is_empty());
        assert!(
            install
                .count_try(&lock, &trees[1], 3, Some(reason))
                .unwrap()
        );
        assert_eq!(install.state().wanted.as_ref().unwrap().tries, 1);
        // Uncounting a put-off attempt restores tries back to 0 (and saturates at 0).
        install.uncount_try(&lock, &trees[1]).unwrap();
        assert_eq!(install.state().wanted.as_ref().unwrap().tries, 0);
        install.uncount_try(&lock, &trees[1]).unwrap();
        assert_eq!(install.state().wanted.as_ref().unwrap().tries, 0);
        assert!(
            install
                .count_try(&lock, &trees[1], 3, Some(reason))
                .unwrap()
        );
        assert_eq!(install.state().wanted.as_ref().unwrap().tries, 1);

        // A newer staged tree (0.2.22) that reaches wanted (0.2.21) is also capped
        // and clears wanted when exhausted.
        let (fixture2, trees2) = Fixture::new(&["0.2.20", "0.2.22"]);
        let (install2, lock2) = (&fixture2.install, fixture2.lock());
        install2.set_next(&lock2, Some(&trees2[1])).unwrap();
        install2
            .update_state(&lock2, |state| {
                state.want(Wanted {
                    version: "0.2.21".into(),
                    press: Some("p3".into()),
                    ..Wanted::default()
                });
            })
            .unwrap();
        for _ in 0..2 {
            assert!(
                install2
                    .count_try(&lock2, &trees2[1], 2, Some(reason))
                    .unwrap()
            );
        }
        assert!(
            !install2
                .count_try(&lock2, &trees2[1], 2, Some(reason))
                .unwrap()
        );
        let state2 = install2.state();
        assert_eq!(state2.wanted, None);
        assert!(install2.next().unwrap().is_none());
        assert_eq!(state2.failed[0].version, "0.2.22");
        assert_eq!(state2.failed[0].retry, None);
    }
}
