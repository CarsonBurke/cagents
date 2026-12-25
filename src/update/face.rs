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

/// This computer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Here {
    /// The version of the service that answers.
    pub running: String,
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
    /// Why this computer can't get a new version, in one sentence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trouble: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Offer {
    pub version: String,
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
            preparing,
            updating,
            updated,
            back,
            went_back,
            trouble,
        } = &self.here;
        self.offer.is_some()
            || went_back.is_some()
            || [preparing, updating, updated, back, trouble]
                .iter()
                .any(|it| it.is_some())
    }

    /// Said once `here.running` has replaced another version.
    pub fn updated(&self) -> String {
        let Here {
            running, updated, ..
        } = &self.here;
        if updated.as_ref().is_some_and(|it| precedes(running, it)) {
            return format!("{running} is back");
        }
        self.all_run()
            .unwrap_or_else(|| format!("Updated to {running}"))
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
        let version = &self.here.running;
        let mut count = 1;
        for computer in &self.computers {
            match computer.state.as_str() {
                Computer::UPDATED => count += 1,
                Computer::APART => {}
                _ => return None,
            }
        }
        match count {
            1 => None,
            2 => Some(format!("Both computers run {version}")),
            count => Some(format!("All {count} computers run {version}")),
        }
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
        let outcome = format!("cagents {version} didn't work here, so {running} is back.");
        Some(if reason.is_empty() {
            outcome
        } else {
            format!("{outcome} {reason}")
        })
    }

    /// The linked computers there is something to say about, a line each.
    pub fn exceptions(&self) -> Vec<String> {
        self.computers.iter().filter_map(Computer::line).collect()
    }

    /// Where updates stand, for the page about this version.
    pub fn stands(&self) -> String {
        let here = &self.here;
        if let Some(button) = self.button() {
            match button {
                Button::Update { version } => format!("{version} is ready"),
                going @ (Button::Updating { .. } | Button::GoingBack { .. }) => going.label(),
            }
        } else if let Some(trouble) = &here.trouble {
            trouble.clone()
        } else if let Some(version) = &here.preparing {
            format!("Getting {version} ready")
        } else {
            "Up to date".to_owned()
        }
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
            notes: None,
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
                "cagents 0.2.21 didn't work here, so 0.2.20 is back.".into()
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
        assert_eq!(status.updated(), "Updated to 0.2.21");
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
    fn a_version_that_did_not_work_is_one_sentence() {
        let mut status = running("0.2.20");
        assert_eq!(status.went_back(), None);
        status.here.went_back = Some(WentBack {
            version: "0.2.21".into(),
            reason: "It ended while it opened a chat".into(),
        });
        assert_eq!(
            status.went_back().unwrap(),
            "cagents 0.2.21 didn't work here, so 0.2.20 is back. It ended while it opened a chat"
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
        assert!(status.exceptions().is_empty());
    }
}
