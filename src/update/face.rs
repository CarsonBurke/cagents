//! What a person sees of an update, and the few words it takes.
//!
//! The background service gives one answer, [`Status`], from which windows,
//! commands and the phone all take the same words. Nothing in it asks for a
//! decision: a version is offered once it can start at once, and one that
//! doesn't work is left again without anybody's help.
//!
//! Every field is optional and unknown ones are ignored, since a window of one
//! version reads what the service of another says.

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    /// Another one whenever anything in it is another, including what this
    /// version doesn't know. For [`Question::known`].
    pub revision: String,
    pub here: Here,
    /// The version this computer can go on to at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offer: Option<Offer>,
    /// The linked computers, without this one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub computers: Vec<Computer>,
}

/// Asks for [`Status`], as each window does for as long as it is open.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Question {
    /// [`Status::revision`] of what the asker already shows. The answer waits
    /// until there is something else to say, so that nobody has to ask over
    /// and over.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub known: Option<String>,
    /// The version whose news the person has seen: that it runs, or that it
    /// didn't work. It isn't news any more, in any window.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub told: Option<String>,
    /// How long it may wait, at most [`Question::HOLD`].
    pub hold_seconds: u64,
}

impl Question {
    /// Asking again after this also finds out that the service is gone.
    pub const HOLD: Duration = Duration::from_secs(120);

    pub fn hold(&self) -> Duration {
        Duration::from_secs(self.hold_seconds).min(Self::HOLD)
    }
}

/// Shown on About when the service has never completed an update check
/// successfully and cannot reach the release server right now.
pub const OFFLINE_SINCE_START: &str =
    "Offline — couldn't check for updates. Checks automatically once you're back online.";

/// This computer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Here {
    /// The version of the service that answers.
    pub running: String,
    /// Whether this computer is checking for a newer version right now.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checking: bool,
    /// Whether this computer is offline and has never completed a check yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub offline: bool,
    /// The version being fetched or tried out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preparing: Option<String>,
    /// The version it goes to, from the press until that has proven itself. The
    /// one that the person goes back to has already, and so only until it runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updating: Option<String>,
    /// The version it came from, until somebody was told that it was updated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    /// The version the person can go back to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub back: Option<String>,
    /// The version that didn't work here, until there is another one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub went_back: Option<WentBack>,
    /// The newest later version skipped permanently here, kept for About even
    /// after `went_back` has been dismissed, until a newer version is offered
    /// or installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<WentBack>,
    /// Why this computer can't get a new version, in one sentence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trouble: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Offer {
    pub version: String,
    /// Whether only those who chose to get nightlies are offered it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub nightly: bool,
    /// The address of its release notes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WentBack {
    pub version: String,
    /// One sentence.
    pub reason: String,
}

/// How far a linked computer is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Computer {
    pub name: String,
    /// One of the words below, or a later version's.
    pub state: String,
    /// What a person should know about it, complete by itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub says: Option<String>,
}

impl Computer {
    pub const UPDATED: &str = "updated";
    /// It doesn't answer, and is asked again.
    pub const ASLEEP: &str = "asleep";
    /// The person keeps it on a version of its own.
    pub const APART: &str = "apart";

    fn line(&self) -> Option<String> {
        let name = &self.name;
        match (&self.says, self.state.as_str()) {
            (_, Self::UPDATED | Self::APART) => None,
            (Some(says), _) => Some(format!("{name}: {says}")),
            (None, Self::ASLEEP) => Some(format!("{name} updates when it's back")),
            (None, _) => None,
        }
    }

    /// One calm line for Settings -> About naming this linked computer and
    /// where its update stands, or `None` when nothing meaningful is known yet.
    pub fn about_line(&self) -> Option<String> {
        let name = &self.name;
        match self.state.as_str() {
            Self::UPDATED => Some(format!("{name} — up to date")),
            Self::APART => Some(format!("{name} — managed separately")),
            state => {
                if let Some(says) = self
                    .says
                    .as_deref()
                    .map(str::trim)
                    .filter(|says| !says.is_empty())
                {
                    return Some(format!("{name} — {says}"));
                }
                match state {
                    "updating" => Some(format!("{name} — updating…")),
                    "preparing" => Some(format!("{name} — getting update ready")),
                    "ready" => Some(format!("{name} — ready to update")),
                    Self::ASLEEP => Some(format!("{name} — updates when it's back")),
                    _ => None,
                }
            }
        }
    }
}

/// The one button. It isn't there when there is nothing to press.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Button {
    Update { version: String },
    Updating { version: String },
    GoingBack { version: String },
}

impl Button {
    pub fn label(&self) -> String {
        match self {
            Self::Update { version } => format!("Update to {version}"),
            Self::Updating { version } => format!("Updating to {version}"),
            Self::GoingBack { version } => format!("Going back to {version}"),
        }
    }

    pub fn version(&self) -> &str {
        let (Self::Update { version } | Self::Updating { version } | Self::GoingBack { version }) =
            self;
        version
    }
}

/// Whether `version` came out before `other`.
pub fn precedes(version: &str, other: &str) -> bool {
    let read = |version: &str| semver::Version::parse(version).ok();
    read(version)
        .zip(read(other))
        .is_some_and(|(version, other)| version.cmp_precedence(&other).is_lt())
}

impl Status {
    pub fn button(&self) -> Option<Button> {
        if let Some(version) = self.here.updating.clone() {
            return Some(if precedes(&version, &self.here.running) {
                Button::GoingBack { version }
            } else {
                Button::Updating { version }
            });
        }
        self.offer.as_ref().map(|offer| Button::Update {
            version: offer.version.clone(),
        })
    }

    /// Whether anything is known of updates. A service that wasn't installed
    /// knows nothing, and one that has nothing to do says "Up to date" only
    /// where somebody looks for it.
    pub fn speaks(&self) -> bool {
        let Here {
            running: _,
            checking,
            offline,
            preparing,
            updating,
            updated,
            back,
            went_back,
            skipped,
            trouble,
        } = &self.here;
        self.offer.is_some()
            || *checking
            || *offline
            || went_back.is_some()
            || skipped.is_some()
            || [preparing, updating, updated, back, trouble]
                .iter()
                .any(|it| it.is_some())
    }

    /// How many participating computers are on the new version out of the
    /// total participating (this computer plus every linked computer that is
    /// not managed separately). `None` when only this computer participates.
    pub fn computer_counts(&self) -> Option<(usize, usize)> {
        let mut done = 1;
        let mut total = 1;
        for computer in &self.computers {
            match computer.state.as_str() {
                Computer::APART => {}
                Computer::UPDATED => {
                    done += 1;
                    total += 1;
                }
                _ => total += 1,
            }
        }
        (total > 1).then_some((done, total))
    }

    /// Said once `here.running` has replaced another version.
    pub fn updated(&self) -> String {
        let Here {
            running, updated, ..
        } = &self.here;
        if updated.as_ref().is_some_and(|it| precedes(running, it)) {
            return format!("{running} is back");
        }
        if let Some(all) = self.all_run() {
            return all;
        }
        match self.computer_counts() {
            Some((done, total)) => format!("Updated to {running} ({done} of {total} computers)"),
            None => format!("Updated to {running}"),
        }
    }

    /// How it ended to go to `version`, once it has: `Ok` if that runs here,
    /// and otherwise a sentence.
    pub fn arrived(&self, version: &str) -> Option<Result<(), String>> {
        let here = &self.here;
        if here
            .went_back
            .as_ref()
            .is_some_and(|it| it.version == version)
        {
            return self.went_back().map(Err);
        }
        (here.running == version && here.updating.is_none()).then_some(Ok(()))
    }

    /// Said once the linked computers have followed, if there are any.
    pub fn all_run(&self) -> Option<String> {
        let (done, total) = self.computer_counts()?;
        if done < total {
            return None;
        }
        let version = &self.here.running;
        Some(match total {
            2 => format!("Both computers run {version}"),
            count => format!("All {count} computers run {version}"),
        })
    }

    /// `version` isn't news any more. Whether that changed anything.
    pub fn seen(&mut self, version: &str) -> bool {
        let here = &mut self.here;
        let updated = here.running == version && here.updated.take().is_some();
        let went_back = here.went_back.take_if(|it| it.version == version).is_some();
        updated || went_back
    }

    /// Said once a version didn't work here.
    pub fn went_back(&self) -> Option<String> {
        let WentBack { version, reason } = self.here.went_back.as_ref()?;
        let running = &self.here.running;
        let reason = reason.trim().trim_end_matches(['.', ' ']);
        Some(if reason.is_empty() {
            format!(
                "Your chats and terminals are still running on cagents {running}. cagents {version} didn't start cleanly; cagents will wait for the next version."
            )
        } else {
            format!(
                "Your chats and terminals are still running on cagents {running}. cagents {version} didn't work here: {reason}."
            )
        })
    }

    /// The linked computers there is something to say about, a line each.
    pub fn exceptions(&self) -> Vec<String> {
        self.computers.iter().filter_map(Computer::line).collect()
    }

    /// Every linked computer with a known update state, for Settings -> About.
    pub fn linked_computers(&self) -> Vec<String> {
        self.computers
            .iter()
            .filter_map(Computer::about_line)
            .collect()
    }

    /// The skipped newer version to surface on About, if any.
    fn skipped_version(&self) -> Option<&WentBack> {
        let here = &self.here;
        here.skipped.as_ref().or_else(|| {
            here.went_back
                .as_ref()
                .filter(|wb| precedes(&here.running, &wb.version))
        })
    }
    /// Where updates stand, for the page about this version.
    pub fn stands(&self) -> String {
        let here = &self.here;
        if let Some(button) = self.button() {
            match button {
                Button::Update { version }
                    if self.offer.as_ref().is_some_and(|offer| offer.nightly) =>
                {
                    format!("Nightly {version} is ready")
                }
                Button::Update { version } => format!("{version} is ready"),
                going @ (Button::Updating { .. } | Button::GoingBack { .. }) => going.label(),
            }
        } else if let Some(trouble) = &here.trouble {
            trouble.clone()
        } else if let Some(version) = &here.preparing {
            format!("Getting {version} ready")
        } else if here.checking {
            "Checking for updates…".to_owned()
        } else if here.offline {
            OFFLINE_SINCE_START.to_owned()
        } else if let Some(skipped) = self.skipped_version() {
            let reason = skipped.reason.trim().trim_end_matches('.');
            if reason.is_empty() {
                format!("Skipped {}. Waiting for a newer version.", skipped.version)
            } else {
                format!(
                    "Skipped {} — {reason}. Waiting for a newer version.",
                    skipped.version
                )
            }
        } else {
            "Up to date".to_owned()
        }
    }

    /// Whether [`Self::stands`] reports trouble or a skipped version.
    /// Routine offline-since-start is calm rather than destructive.
    pub fn has_trouble(&self) -> bool {
        self.button().is_none()
            && (self.here.trouble.is_some()
                || (self.here.preparing.is_none()
                    && !self.here.checking
                    && !self.here.offline
                    && self.skipped_version().is_some()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn computer(name: &str, state: &str, says: Option<&str>) -> Computer {
        Computer {
            name: name.into(),
            state: state.into(),
            says: says.map(Into::into),
        }
    }

    fn running(version: &str) -> Status {
        Status {
            here: Here {
                running: version.into(),
                ..Here::default()
            },
            ..Status::default()
        }
    }

    #[test]
    fn the_button_is_there_only_when_it_works() {
        let mut status = running("0.2.20");
        status.here.preparing = Some("0.2.21".into());
        assert_eq!(status.button(), None);
        assert_eq!(status.stands(), "Getting 0.2.21 ready");

        status.here.preparing = None;
        status.offer = Some(Offer {
            version: "0.2.21".into(),
            ..Offer::default()
        });
        assert_eq!(status.button().unwrap().label(), "Update to 0.2.21");
        assert_eq!(status.stands(), "0.2.21 is ready");

        status.here.updating = Some("0.2.21".into());
        assert_eq!(status.button().unwrap().label(), "Updating to 0.2.21");
        assert_eq!(status.stands(), "Updating to 0.2.21");
    }

    #[test]
    fn a_person_goes_back_as_simply() {
        let mut status = running("0.2.21");
        status.here.updating = Some("0.2.20".into());
        assert_eq!(status.button().unwrap().label(), "Going back to 0.2.20");
        assert_eq!(status.stands(), "Going back to 0.2.20");
        assert_eq!(status.arrived("0.2.20"), None);

        let mut status = running("0.2.20");
        status.here.updated = Some("0.2.21".into());
        assert_eq!(status.updated(), "0.2.20 is back");
        assert_eq!(status.arrived("0.2.20"), Some(Ok(())));
    }

    #[test]
    fn a_version_has_arrived_once_it_has_proven_itself() {
        let mut status = running("0.2.21");
        status.here.updating = Some("0.2.21".into());
        assert_eq!(status.arrived("0.2.21"), None);
        status.here.updating = None;
        assert_eq!(status.arrived("0.2.21"), Some(Ok(())));

        let mut status = running("0.2.20");
        assert_eq!(status.arrived("0.2.21"), None);
        status.here.went_back = Some(WentBack {
            version: "0.2.21".into(),
            reason: String::new(),
        });
        assert_eq!(
            status.arrived("0.2.21"),
            Some(Err(
                "Your chats and terminals are still running on cagents 0.2.20. cagents 0.2.21 didn't start cleanly; cagents will wait for the next version.".into()
            ))
        );
        assert_eq!(status.arrived("0.2.22"), None);
    }

    #[test]
    fn a_service_with_nothing_to_say_leaves_the_window_alone() {
        let mut status = running("0.2.20");
        assert!(!status.speaks());
        status.here.updated = Some("0.2.19".into());
        assert!(status.speaks());
        assert!(!status.seen("0.2.19"));
        assert!(status.seen("0.2.20"));
        assert!(!status.speaks());
    }

    #[test]
    fn linked_computers_are_named_only_when_there_is_something_to_say() {
        let mut status = running("0.2.21");
        assert_eq!(status.updated(), "Updated to 0.2.21");

        status.computers = vec![
            computer("amd", Computer::UPDATED, None),
            computer("server", Computer::APART, Some("stays on 0.2.20")),
        ];
        assert_eq!(status.updated(), "Both computers run 0.2.21");
        assert!(status.exceptions().is_empty());

        status.computers.extend([
            computer("laptop", Computer::ASLEEP, None),
            computer("mac", "cant", Some("needs 3 GB more space on the disk")),
            computer("new", "a later word", None),
        ]);
        assert_eq!(status.updated(), "Updated to 0.2.21 (2 of 5 computers)");
        assert_eq!(
            status.exceptions(),
            [
                "laptop updates when it's back",
                "mac: needs 3 GB more space on the disk"
            ]
        );

        status.computers.truncate(1);
        status
            .computers
            .push(computer("laptop", Computer::UPDATED, None));
        assert_eq!(status.updated(), "All 3 computers run 0.2.21");
    }

    #[test]
    fn computer_counts_and_updated_reflect_partial_complete_single_and_apart() {
        let mut status = running("0.2.21");
        assert_eq!(status.computer_counts(), None);
        assert_eq!(status.updated(), "Updated to 0.2.21");

        // Only separately-managed computers: behaves like a single computer.
        status.computers = vec![computer("server", Computer::APART, None)];
        assert_eq!(status.computer_counts(), None);
        assert_eq!(status.updated(), "Updated to 0.2.21");

        // Three participating computers plus one apart: 1 of 3 -> 2 of 3 -> all 3.
        status.computers = vec![
            computer("workstation", "updating", None),
            computer("laptop", Computer::ASLEEP, None),
            computer("server", Computer::APART, None),
        ];
        assert_eq!(status.computer_counts(), Some((1, 3)));
        assert_eq!(status.updated(), "Updated to 0.2.21 (1 of 3 computers)");

        status.computers[0].state = Computer::UPDATED.into();
        assert_eq!(status.computer_counts(), Some((2, 3)));
        assert_eq!(status.updated(), "Updated to 0.2.21 (2 of 3 computers)");

        status.computers[1].state = Computer::UPDATED.into();
        assert_eq!(status.computer_counts(), Some((3, 3)));
        assert_eq!(status.updated(), "All 3 computers run 0.2.21");

        // Going back keeps its own phrasing regardless of linked computers.
        status.here.running = "0.2.20".into();
        status.here.updated = Some("0.2.21".into());
        assert_eq!(status.updated(), "0.2.20 is back");
    }

    #[test]
    fn linked_computers_lists_each_computer_for_about() {
        let mut status = running("0.2.21");
        assert!(status.linked_computers().is_empty());

        status.computers = vec![
            computer("amd", Computer::UPDATED, None),
            computer("workstation", "updating", None),
            computer("builder", "preparing", None),
            computer("studio", "ready", None),
            computer("laptop", Computer::ASLEEP, None),
            computer(
                "mini",
                Computer::ASLEEP,
                Some("cagents isn't running there. It updates once it is"),
            ),
            computer("server", Computer::APART, Some("stays on 0.2.20")),
            computer("mac", "cant", Some("needs 3 GB more space on the disk")),
            computer("idle", "unknown", None),
            computer("future", "a later word", None),
            computer("blank", "unknown", Some("   ")),
        ];
        assert_eq!(
            status.linked_computers(),
            [
                "amd — up to date",
                "workstation — updating…",
                "builder — getting update ready",
                "studio — ready to update",
                "laptop — updates when it's back",
                "mini — cagents isn't running there. It updates once it is",
                "server — managed separately",
                "mac — needs 3 GB more space on the disk",
            ]
        );
    }

    #[test]
    fn a_version_that_did_not_work_is_one_sentence() {
        let mut status = running("0.2.20");
        assert_eq!(status.went_back(), None);
        status.here.went_back = Some(WentBack {
            version: "0.2.21".into(),
            reason: "It ended while it opened a chat".into(),
        });
        assert_eq!(
            status.went_back().unwrap(),
            "Your chats and terminals are still running on cagents 0.2.20. cagents 0.2.21 didn't work here: It ended while it opened a chat."
        );
        // A trailing period in `reason` does not produce a duplicate period.
        status.here.went_back = Some(WentBack {
            version: "0.2.21".into(),
            reason: "It couldn't finish switching. Run `cagents update 0.2.21` to try again, or wait for a newer version.".into(),
        });
        assert_eq!(
            status.went_back().unwrap(),
            "Your chats and terminals are still running on cagents 0.2.20. cagents 0.2.21 didn't work here: It couldn't finish switching. Run `cagents update 0.2.21` to try again, or wait for a newer version."
        );
        // Trailing spaces before a period do not leave a stray space.
        status.here.went_back = Some(WentBack {
            version: "0.2.21".into(),
            reason: "It didn't start .".into(),
        });
        assert_eq!(
            status.went_back().unwrap(),
            "Your chats and terminals are still running on cagents 0.2.20. cagents 0.2.21 didn't work here: It didn't start."
        );
        // Whitespace- or punctuation-only reasons use the calm empty-reason copy.
        status.here.went_back = Some(WentBack {
            version: "0.2.21".into(),
            reason: " . ".into(),
        });
        assert_eq!(
            status.went_back().unwrap(),
            "Your chats and terminals are still running on cagents 0.2.20. cagents 0.2.21 didn't start cleanly; cagents will wait for the next version."
        );
    }

    #[test]
    fn an_answer_of_another_version_is_read_as_far_as_it_is_known() {
        let status: Status = serde_json::from_str(
            r#"{"here":{"running":"0.2.21","later":1},"computers":[{"name":"amd"}],"more":[]}"#,
        )
        .unwrap();
        assert_eq!(status.here.running, "0.2.21");
        assert_eq!(status.stands(), "Up to date");
        assert!(!status.has_trouble());
        assert!(status.exceptions().is_empty());
    }

    /// A window and a service of different versions say what they know.
    #[test]
    fn a_nightly_that_is_ready_is_called_one() {
        // As 0.2.21 says it, and as this version does of a release for everybody.
        let plain = r#"{"revision":"a","here":{"running":"0.2.21"},"offer":{"version":"0.2.22"}}"#;
        let mut status: Status = serde_json::from_str(plain).unwrap();
        assert_eq!(status.stands(), "0.2.22 is ready");
        assert_eq!(serde_json::to_string(&status).unwrap(), plain);
        status.offer.as_mut().unwrap().nightly = true;
        assert_eq!(status.stands(), "Nightly 0.2.22 is ready");
        assert_eq!(status.button().unwrap().label(), "Update to 0.2.22");
        let said = serde_json::to_string(&status).unwrap();
        assert_eq!(
            said,
            r#"{"revision":"a","here":{"running":"0.2.21"},"offer":{"version":"0.2.22","nightly":true}}"#
        );
        assert_eq!(serde_json::from_str::<Status>(&said).unwrap(), status);
        status.here.updating = Some("0.2.22".into());
        assert_eq!(status.stands(), "Updating to 0.2.22");
    }

    #[test]
    fn stands_reports_skipped_version_instead_of_up_to_date() {
        let mut status = running("0.2.20");
        status.here.went_back = Some(WentBack {
            version: "0.2.21".into(),
            reason: "It ended while opening a chat.".into(),
        });
        status.here.skipped = status.here.went_back.clone();
        assert_eq!(
            status.stands(),
            "Skipped 0.2.21 — It ended while opening a chat. Waiting for a newer version."
        );
        assert!(status.has_trouble());

        // Dismissing the one-shot went_back notice leaves About truthful via skipped.
        assert!(status.seen("0.2.21"));
        assert_eq!(status.here.went_back, None);
        assert!(status.speaks());
        assert_eq!(
            status.stands(),
            "Skipped 0.2.21 — It ended while opening a chat. Waiting for a newer version."
        );
        assert!(status.has_trouble());

        // Without a reason, the sentence still reads cleanly.
        status.here.skipped = Some(WentBack {
            version: "0.2.21".into(),
            reason: String::new(),
        });
        assert_eq!(
            status.stands(),
            "Skipped 0.2.21. Waiting for a newer version."
        );

        // Once a newer version is preparing or offered, it takes precedence.
        status.here.preparing = Some("0.2.22".into());
        assert_eq!(status.stands(), "Getting 0.2.22 ready");
        assert!(!status.has_trouble());

        status.here.preparing = None;
        status.offer = Some(Offer {
            version: "0.2.22".into(),
            ..Offer::default()
        });
        assert_eq!(status.stands(), "0.2.22 is ready");
        assert!(!status.has_trouble());
    }

    #[test]
    fn skipped_is_omitted_when_none_and_round_trips_when_present() {
        let plain = running("0.2.20");
        let encoded = serde_json::to_string(&plain).unwrap();
        assert!(!encoded.contains("skipped"), "{encoded}");
        assert!(!encoded.contains("checking"), "{encoded}");
        assert!(!encoded.contains("offline"), "{encoded}");

        let mut with_skipped = running("0.2.20");
        with_skipped.here.skipped = Some(WentBack {
            version: "0.2.21".into(),
            reason: "It didn't start".into(),
        });
        let encoded = serde_json::to_string(&with_skipped).unwrap();
        let decoded: Status = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, with_skipped);
    }

    #[test]
    fn checking_and_offline_are_truthful_and_non_destructive() {
        let mut status = running("0.2.20");
        status.here.checking = true;
        assert!(status.speaks());
        assert_eq!(status.stands(), "Checking for updates…");
        assert!(!status.has_trouble());

        let encoded = serde_json::to_string(&status).unwrap();
        let decoded: Status = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, status);

        status.here.checking = false;
        status.here.offline = true;
        assert!(status.speaks());
        assert_eq!(status.stands(), OFFLINE_SINCE_START);
        assert!(!status.has_trouble());

        let encoded = serde_json::to_string(&status).unwrap();
        let decoded: Status = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, status);
    }

    #[test]
    fn went_back_for_older_version_does_not_report_skipped_newer_version() {
        let mut status = running("0.2.21");
        status.here.went_back = Some(WentBack {
            version: "0.2.20".into(),
            reason: "It didn't start".into(),
        });
        assert_eq!(status.stands(), "Up to date");
        assert!(!status.has_trouble());

        // When both skipped and went_back exist, skipped takes precedence.
        status.here.skipped = Some(WentBack {
            version: "0.2.22".into(),
            reason: "It ended (signal: 11)".into(),
        });
        assert_eq!(
            status.stands(),
            "Skipped 0.2.22 — It ended (signal: 11). Waiting for a newer version."
        );
        assert!(status.has_trouble());
    }
}
