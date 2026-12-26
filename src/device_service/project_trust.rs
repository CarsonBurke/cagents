//! Which projects chats trust, for a window on another computer. The answers
//! are in the settings of the computer whose daemon starts the chats, so the
//! window asks that daemon for them, and to change them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answers {
    /// Whether a project without an answer is trusted.
    pub automatic: bool,
    /// The device's projects and every other folder answered for, by the path
    /// cagents records each under.
    pub projects: BTreeMap<String, InForce>,
}

/// What new chats in a project go by. The device works it out: the answers
/// alone don't say it, and the folders are the device's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InForce {
    /// `None` where the person hasn't answered and trusting isn't automatic.
    pub trusted: Option<bool>,
    /// The other folder this one is off with, by its path.
    pub off_with: Option<String>,
}

/// What a window asks of a device about its answers. Each names the value it
/// leaves behind, so one sent from an outdated page can't turn another over.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Read,
    SetAutomatic(bool),
    SetProject { project: String, trusted: bool },
}

/// All answers as they are now, whatever was asked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Answers(Answers),
    /// What the settings file says of them can't be used, so chats trust no
    /// project and nothing was changed.
    Unusable,
}

/// What windows ask that predate a project without an answer. Theirs has no
/// word for one and shows it as off, as they did for their own computer's.
pub mod v1 {
    use super::{BTreeMap, Deserialize, Serialize};

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct Request(pub super::Request);

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Answers {
        pub automatic: bool,
        pub projects: BTreeMap<String, InForce>,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct InForce {
        pub trusted: bool,
        pub off_with: Option<String>,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum Reply {
        Answers(Answers),
        Unusable,
    }

    impl From<super::Reply> for Reply {
        fn from(reply: super::Reply) -> Self {
            let super::Reply::Answers(answers) = reply else {
                return Self::Unusable;
            };
            Self::Answers(Answers {
                automatic: answers.automatic,
                projects: answers
                    .projects
                    .into_iter()
                    .map(|(project, answer)| {
                        let answer = InForce {
                            trusted: answer.trusted == Some(true),
                            off_with: answer.off_with,
                        };
                        (project, answer)
                    })
                    .collect(),
            })
        }
    }
}

/// Asks the device this window was opened for, on a connection of its own that
/// `cancel` closes.
#[cfg(feature = "ui")]
pub fn ask_device(
    request: Request,
    cancel: &crate::process::CancellationToken,
) -> Result<Reply, super::Unanswered> {
    super::request_named(
        request,
        std::time::Duration::from_secs(15),
        cancel,
        "can’t show or change its trusted projects here",
    )
}
