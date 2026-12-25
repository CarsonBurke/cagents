//! Which phones the person allowed on this computer, and how much.
//!
//! `authorized_keys` decides which keys sshd lets in and what they run. It
//! doesn't say what the person agreed to: the daemon keeps that itself, by
//! the fingerprint of each phone's key, and changes it only for a connection
//! that acts for the person. A phone's bridge asks the daemon what its phone
//! may do ([`Request::Connect`]) and serves nothing when the answer is
//! nothing, whatever its line says. The daemon ends that connection, and so
//! the bridge, when the person allows the phone something else or removes it.
//!
//! The line names the phone (`--phone FINGERPRINT`), which sshd's forced
//! command keeps the phone itself from choosing. That identifies a phone; it
//! doesn't prove its key, and someone who can already write this user's files
//! can give a key more than any bridge. A phone that signs for its key proves
//! more: see [`crate::mobile::push`].

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::pairing::Phone;

/// Something a phone may do beyond following agents, messaging them and
/// answering their requests, which every phone the person allowed may.
///
/// The person allows abilities by name, and only those the question they
/// answered told them of: a new one needs that question to name it, and the
/// person to be asked again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ability {
    /// To start work: worktrees, channels and agents.
    StartWork,
    /// To send work out as the person: commit a branch's changes, push them
    /// and open its pull request.
    Publish,
    /// To merge pull requests as the person.
    Merge,
}

impl Ability {
    pub const ALL: &[Self] = &[Self::StartWork, Self::Publish, Self::Merge];

    /// What it is called in the daemon's record and requests, for good.
    pub fn name(self) -> &'static str {
        match self {
            Self::StartWork => "start_work",
            Self::Publish => "publish",
            Self::Merge => "merge",
        }
    }
}

/// What the person allowed a phone when they last answered for it: the
/// abilities, by name. One this cagents doesn't know, from a newer one, is
/// kept and allows nothing here.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Allowed(BTreeSet<String>);

impl Allowed {
    /// No ability: to follow agents, message them and answer their requests.
    pub fn follow() -> Self {
        Self::default()
    }

    /// All that pairing asks the person about.
    pub fn asked() -> Self {
        Ability::ALL.iter().copied().collect()
    }

    pub fn allows(&self, ability: Ability) -> bool {
        self.0.contains(ability.name())
    }

    /// Whether this allows all that `other` does.
    pub fn includes(&self, other: &Self) -> bool {
        self.0.is_superset(&other.0)
    }

    /// What this and `other` both allow.
    #[must_use]
    pub fn both(&self, other: &Self) -> Self {
        Self(self.0.intersection(&other.0).cloned().collect())
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }

    /// Whether these can be names of abilities, known here or not.
    pub fn is_well_formed(&self) -> bool {
        self.0.len() <= 32
            && self.names().all(|name| {
                (1..=64).contains(&name.len())
                    && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            })
    }
}

impl FromIterator<Ability> for Allowed {
    fn from_iter<I: IntoIterator<Item = Ability>>(abilities: I) -> Self {
        Self(
            abilities
                .into_iter()
                .map(|ability| ability.name().to_owned())
                .collect(),
        )
    }
}

/// How a bridge says which phone it serves, from its line's forced command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Claim {
    /// `--phone FINGERPRINT`, as pairing writes it.
    Phone(String),
    /// A line that names no phone, only the most it allows: one from before
    /// `--phone`, or written by hand.
    Unnamed(Allowed),
}

/// The person's own requests, and a bridge's on their phone's behalf. An
/// agent's connection is refused all of them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// The phones allowed.
    List,
    /// Allows the phone with this key fingerprint exactly `allowed`, whether
    /// or not it was allowed before.
    Allow { phone: String, allowed: Allowed },
    /// Allows the phone nothing any more.
    Remove { phone: String },
    /// What this connection's phone may do. The connection stays open for as
    /// long as that holds.
    Connect { claim: Claim },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Phones(Vec<AllowedPhone>),
    /// The record is as [`Request::Allow`] or [`Request::Remove`] asked.
    Recorded,
    Connected(Allowed),
}

/// A phone the person allowed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowedPhone {
    /// The SHA-256 fingerprint of its key, as `ssh-keygen -l` shows it.
    pub phone: String,
    pub allowed: Allowed,
}

/// What `phone`'s line and the daemon's record both allow it, and a line naming another phone allows none.
pub fn standing(phone: &Phone, recorded: Option<Allowed>) -> Option<Allowed> {
    match &phone.claim {
        Claim::Phone(named) if *named != phone.key.fingerprint() => None,
        Claim::Phone(_) => recorded,
        Claim::Unnamed(most) => recorded.map(|allowed| allowed.both(most)),
    }
}

/// What the bridge that makes `claim` may do, given the phones in
/// `authorized_keys` and what is recorded for a fingerprint; or what to tell
/// its phone.
///
/// A claim that names no phone can't be told apart from another line's that
/// allows the same, so it is served only when the person allowed every one of
/// them.
pub fn admit(
    claim: &Claim,
    phones: &[Phone],
    recorded: impl Fn(&str) -> Option<Allowed>,
) -> Result<Allowed, &'static str> {
    const REFUSED: &str = "This phone isn't allowed on this computer. Allow it from the phone \
         menu in cagents there, or run `cagents mobile allow`.";
    let mut lines = phones
        .iter()
        .filter(|phone| phone.claim == *claim)
        .peekable();
    match claim {
        // The line may be in a file only sshd is set up to read.
        Claim::Phone(named) => lines
            .all(|phone| phone.key.fingerprint() == *named)
            .then(|| recorded(named))
            .flatten()
            .ok_or(REFUSED),
        Claim::Unnamed(most) => {
            if lines.peek().is_none() {
                return Err(REFUSED);
            }
            lines
                .try_fold(most.clone(), |least, phone| {
                    let allowed = standing(phone, recorded(&phone.key.fingerprint()))?;
                    Some(least.both(&allowed))
                })
                .ok_or(
                    "A phone set up on this computer isn't allowed there yet. Allow or remove \
                     it from the phone menu in cagents there, or run `cagents mobile phones`.",
                )
        }
    }
}

/// Whether `text` is a fingerprint as [`super::pairing::PublicKey::fingerprint`]
/// writes it.
pub fn is_fingerprint(text: &str) -> bool {
    use base64::Engine as _;
    text.strip_prefix("SHA256:").is_some_and(|digest| {
        base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(digest)
            .is_ok_and(|digest| digest.len() == 32)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mobile::pairing::{PublicKey, phones};

    const CAGENTS: &str = "/opt/cagents daemon bridge --mobile";

    fn key(seed: u8) -> PublicKey {
        PublicKey::ed25519(&[seed; 32])
    }

    fn line(command: &str, key: &PublicKey) -> String {
        format!("command=\"{command}\",restrict {} Phone\n", key.openssh())
    }

    fn named(key: &PublicKey) -> String {
        format!("{CAGENTS} --phone {}", key.fingerprint())
    }

    /// The most a line with `--start-work` allows.
    fn starts_only() -> Allowed {
        [Ability::StartWork].into_iter().collect()
    }

    /// A record of these phones.
    fn record(allowed: &[(&PublicKey, Allowed)]) -> impl Fn(&str) -> Option<Allowed> + use<> {
        let allowed: Vec<_> = allowed
            .iter()
            .map(|(key, allowed)| (key.fingerprint(), allowed.clone()))
            .collect();
        move |phone| {
            allowed
                .iter()
                .find(|(recorded, _)| recorded == phone)
                .map(|(_, allowed)| allowed.clone())
        }
    }

    #[test]
    fn a_line_the_person_never_allowed_is_refused_however_it_is_written() {
        let (mine, other) = (key(1), key(2));
        let recorded = record(&[(&mine, Allowed::asked())]);
        for (contents, claim) in [
            (line(CAGENTS, &other), Claim::Unnamed(Allowed::follow())),
            (
                line(&format!("{CAGENTS} --start-work"), &other),
                Claim::Unnamed(starts_only()),
            ),
            (
                line(&named(&other), &other),
                Claim::Phone(other.fingerprint()),
            ),
            // Naming a phone that is allowed.
            (
                line(&named(&mine), &other),
                Claim::Phone(mine.fingerprint()),
            ),
            // And beside that phone's own line.
            (
                line(&named(&mine), &mine) + &line(&named(&mine), &other),
                Claim::Phone(mine.fingerprint()),
            ),
        ] {
            assert!(
                admit(&claim, &phones(&contents), &recorded).is_err(),
                "{contents}"
            );
        }
    }

    #[test]
    fn a_line_changed_to_allow_more_allows_what_the_person_did() {
        let phone = key(1);
        let recorded = record(&[(&phone, Allowed::follow())]);
        let widened = phones(&line(&format!("{CAGENTS} --start-work"), &phone));
        assert_eq!(
            admit(&Claim::Unnamed(starts_only()), &widened, &recorded),
            Ok(Allowed::follow())
        );
        // Nor does the record allow a line more than it says.
        let recorded = record(&[(&phone, Allowed::asked())]);
        assert_eq!(
            admit(
                &Claim::Unnamed(Allowed::follow()),
                &phones(&line(CAGENTS, &phone)),
                &recorded
            ),
            Ok(Allowed::follow())
        );
    }

    #[test]
    fn unnamed_lines_are_served_only_when_every_one_alike_is_allowed() {
        let (mine, other) = (key(1), key(2));
        let recorded = record(&[(&mine, Allowed::asked())]);
        let start_work = format!("{CAGENTS} --start-work");
        let both = phones(&(line(&start_work, &mine) + &line(&start_work, &other)));
        assert!(admit(&Claim::Unnamed(starts_only()), &both, &recorded).is_err());
        // One that differs is told apart, and one that names its phone is too.
        for elsewhere in [line(CAGENTS, &other), line(&named(&other), &other)] {
            let phones = phones(&(line(&start_work, &mine) + &elsewhere));
            assert_eq!(
                admit(&Claim::Unnamed(starts_only()), &phones, &recorded),
                Ok(starts_only())
            );
        }
        // A bridge whose line isn't there at all can't be told from any.
        assert!(admit(&Claim::Unnamed(Allowed::follow()), &[], &recorded).is_err());
    }

    #[test]
    fn a_named_phone_is_served_from_a_file_only_sshd_reads() {
        let phone = key(1);
        let recorded = record(&[(&phone, Allowed::asked())]);
        assert_eq!(
            admit(&Claim::Phone(phone.fingerprint()), &[], &recorded),
            Ok(Allowed::asked())
        );
    }

    /// One allowed when the question named only starting agents.
    #[test]
    fn a_phone_allowed_to_start_work_may_not_publish_until_the_person_is_asked() {
        let phone = key(1);
        let recorded = record(&[(&phone, starts_only())]);
        let allowed = admit(
            &Claim::Phone(phone.fingerprint()),
            &phones(&line(&named(&phone), &phone)),
            &recorded,
        )
        .unwrap();
        assert!(allowed.allows(Ability::StartWork) && !allowed.allows(Ability::Publish));
        assert!(!allowed.allows(Ability::Merge));
        assert!(!allowed.includes(&Allowed::asked()));
    }

    #[test]
    fn an_ability_this_cagents_does_not_know_is_kept_and_allows_nothing() {
        let newer: Allowed =
            serde_json::from_str(r#"["fly","merge","publish","start_work"]"#).unwrap();
        assert!(newer.is_well_formed() && newer.includes(&Allowed::asked()));
        for ability in Ability::ALL {
            assert_eq!(newer.allows(*ability), Allowed::asked().allows(*ability));
        }
        assert_eq!(
            serde_json::to_string(&newer).unwrap(),
            r#"["fly","merge","publish","start_work"]"#
        );
        // What it isn't said to allow, it doesn't.
        let other: Allowed = serde_json::from_str(r#"["fly"]"#).unwrap();
        assert!(!other.allows(Ability::StartWork) && !other.includes(&Allowed::asked()));
        assert_eq!(newer.both(&Allowed::asked()), Allowed::asked());
        for names in [r#"[""]"#, r#"["Start work"]"#] {
            let named: Allowed = serde_json::from_str(names).unwrap();
            assert!(!named.is_well_formed(), "{names}");
        }
    }

    #[test]
    fn fingerprints_are_told_from_names() {
        assert!(is_fingerprint(&key(1).fingerprint()));
        for text in ["", "Phone", "SHA256:", "SHA256:short", "MD5:00"] {
            assert!(!is_fingerprint(text), "{text}");
        }
    }
}
