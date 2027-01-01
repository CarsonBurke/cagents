use super::*;
use crate::account::routing::Hold;

/// Whether `provider` speaks line-delimited JSON, so that its process can run
/// in a helper that outlives the daemon.
pub fn supports_retained_json_lines(provider: Provider) -> bool {
    matches!(provider, Provider::Claude | Provider::Omp) || provider.is_acp()
}

/// Whether `provider` names its conversations with UUIDs.
pub fn requires_uuid_session_id(provider: Provider) -> bool {
    matches!(
        provider,
        Provider::Claude | Provider::Omp | Provider::Antigravity
    )
}

/// Whether `id` can name a conversation of `provider` that ran in a helper.
pub fn valid_retained_session_id(provider: Provider, id: &str) -> bool {
    if requires_uuid_session_id(provider) {
        uuid::Uuid::parse_str(id).is_ok()
    } else {
        valid_acp_session_id(id)
    }
}

impl Session {
    /// This conversation under a new identity, for the caller to bind to
    /// another account. It resumes the saved conversation, and carries over
    /// nothing that belongs to the process it leaves.
    pub fn account_successor(&self) -> Self {
        let mut successor = self.clone();
        successor.native_continuity = NativeContinuity::ReconnectOnly;
        // While the old identity still names the listener it allocated.
        successor.reset_owned_codex_listener();
        successor.id = crate::model::TerminalId::new();
        successor.proof = None;
        successor.terminal = None;
        successor
    }
}

/// Another process in `live` than `session` that runs the same conversation.
/// It can be where the conversation went by itself, which only the daemon that
/// moved it can say.
pub fn runs_elsewhere<'a>(session: &Session, live: &'a [Session]) -> Option<&'a Session> {
    let conversation = session.launch.session_id.as_deref()?;
    live.iter().find(|other| {
        other.id != session.id
            && other.launch.provider == session.launch.provider
            && other.launch.session_id.as_deref() == Some(conversation)
    })
}

/// Account recovery changes only account selection. It never changes the
/// provider, conversation, executable, working directory, or launch options.
/// Runtime identities and daemon-allocated listener paths may be refreshed,
/// a launch that recorded no account choice may start to record one, and one
/// that was free to move may be kept on an account someone chose for it.
pub fn is_account_recovery(source: &Session, replacement: &Session) -> bool {
    if source.id == replacement.id
        || source.launch.session_id.is_none()
        || source.launch.session_id != replacement.launch.session_id
        || source.launch.provider != replacement.launch.provider
        || replacement.terminal.is_some()
    {
        return false;
    }
    let names = crate::account::credential_overrides(source.launch.provider);
    if replacement
        .launch
        .recipe
        .environment
        .keys()
        .any(|name| names.contains(&name.as_str()))
    {
        return false;
    }
    let mut original = source.clone();
    let mut candidate = replacement.clone();
    original.reset_owned_codex_listener();
    candidate.reset_owned_codex_listener();
    // One that named no server asked for the account's shared daemon, and its
    // replacement may have been given a server of its own.
    original.launch.recipe.arguments = original.codex_arguments_naming_remote();
    candidate.launch.recipe.arguments = candidate.codex_arguments_naming_remote();
    let original = &mut original.launch.recipe;
    let candidate = &mut candidate.launch.recipe;
    let marker = crate::account::routing::AUTOMATIC_MARKER;
    let chosen = Hold::recorded(candidate) == Some(Hold::Pinned);
    if chosen || !original.environment.contains_key(marker) {
        // Either someone chose the other account for it, or it was launched
        // before the choice was kept. Then its account alone told how firmly
        // it held to that account, which the other account cannot.
        original.environment.remove(marker);
        candidate.environment.remove(marker);
    }
    if source.launch.provider == Provider::Antigravity {
        use crate::agent::antigravity::{bind_home, selected_home};

        let (Ok(old_home), Ok(new_home)) = (
            selected_home(&original.arguments),
            selected_home(&candidate.arguments),
        ) else {
            return false;
        };
        if old_home == new_home
            || bind_home(&mut original.arguments, None).is_err()
            || bind_home(&mut candidate.arguments, None).is_err()
        {
            return false;
        }
    } else if let Some(home) = crate::account::home_variable(source.launch.provider) {
        if original.environment.get(home) == candidate.environment.get(home) {
            return false;
        }
        for recipe in [&mut *original, &mut *candidate] {
            recipe.environment.remove(home);
            // The system Claude login binds its home by leaving it unset.
            recipe.unset_environment.remove(home);
        }
    } else {
        return false;
    }
    for recipe in [&mut *original, &mut *candidate] {
        recipe
            .environment
            .retain(|name, _| !names.contains(&name.as_str()));
        recipe
            .unset_environment
            .retain(|name| !names.contains(&name.as_str()));
    }
    original == candidate
}

/// Whether a chat opened again may have `next` where it had `saved`. A Codex
/// that ended can come back as the release installed since.
fn continuity_may_become(saved: &NativeContinuity, next: &NativeContinuity) -> bool {
    saved == next
        || matches!(
            (saved, next),
            (NativeContinuity::ReconnectOnly, _)
                | (
                    NativeContinuity::Durable { .. },
                    NativeContinuity::Durable { .. }
                )
        )
}

/// The narrow descriptor change an authenticated daemon upgrade may commit.
/// This predicate is not provenance: callers must also have resolved the exact
/// source through ResolveUpgradeChat and attached its confirmed replacement.
pub fn is_upgrade_recovery(source: &Session, replacement: &Session) -> bool {
    if source.id != replacement.id
        || source.proof == replacement.proof
        || !replacement
            .proof
            .as_ref()
            .is_some_and(crate::model::HostSessionProof::is_complete)
    {
        return false;
    }
    if crate::upgrade::floor::load()
        .is_ok_and(|ledger| ledger.history_replacement(source, replacement))
    {
        return true;
    }
    let Some((old, new)) = source.proof.as_ref().zip(replacement.proof.as_ref()) else {
        return false;
    };
    let unnamed_retained =
        source.has_unnamed_retained_actor() && replacement.has_unnamed_retained_actor();
    if !old.is_complete()
        || !new.is_complete()
        || old == new
        || source.id != replacement.id
        || source.launch.provider != replacement.launch.provider
        || source.launch.session_id != replacement.launch.session_id
        || (source.native_continuity.is_retained_actor() && old.boot_id != new.boot_id)
        || !upgrade_recipe_matches(source, replacement)
        || source.owned_codex_listener != replacement.owned_codex_listener
        || !continuity_may_become(&source.native_continuity, &replacement.native_continuity)
        || !replacement.has_valid_native_continuity()
        || (!unnamed_retained
            && !source
                .launch
                .session_id
                .as_ref()
                .is_some_and(|id| !id.is_empty() && id.len() <= 1024))
        || (!unnamed_retained
            && !replacement
                .launch
                .session_id
                .as_ref()
                .is_some_and(|id| !id.is_empty() && id.len() <= 1024))
    {
        return false;
    }
    match (&source.terminal, &replacement.terminal) {
        (None, None) => true,
        (Some(old), Some(new)) if old.id == source.id && new.id == replacement.id => {
            let mut normalized = new.clone();
            normalized.continuity = old.continuity.clone();
            &normalized == old
        }
        _ => false,
    }
}

/// Whether `successor` is exactly the daemon's prepared resume of the stranded
/// card `source`, whose conversation ran in a helper: the same conversation, launch and account
/// under a new allocation with no ownership proof yet. This shape is
/// no authority by itself; only an authenticated `ChatPrepareResume` answer on
/// the same daemon stream may produce one.
pub fn is_retained_resume_successor(source: &Session, successor: &Session) -> bool {
    // Only a named source can be an upgrade's resume source; check that
    // before reading the ledger from disk.
    if source.launch.session_id.is_some()
        && crate::upgrade::floor::load().is_ok_and(|ledger| ledger.resume_source(source).is_some())
    {
        let mut expected = source.clone();
        expected.reset_owned_codex_listener();
        expected.id = successor.id;
        expected.proof = None;
        expected.terminal = None;
        return source.id != successor.id && expected == *successor;
    }
    let valid = |id: &String| valid_retained_session_id(source.launch.provider, id);
    // A pane whose actor never reported its conversation resumes the one the
    // daemon proved that actor confirmed, or, when it confirmed none, starts
    // one: either way nothing else of its launch changes.
    let launch = if source.has_unnamed_retained_actor()
        && successor.launch.session_id.as_ref().is_none_or(valid)
    {
        Launch {
            session_id: None,
            ..successor.launch.clone()
        }
    } else {
        successor.launch.clone()
    };
    source.native_continuity.is_supported_retained_actor()
        && source.has_valid_native_continuity()
        && (source.launch.session_id.as_ref().is_some_and(valid)
            || source.has_unnamed_retained_actor())
        && successor.id != source.id
        && launch == source.launch
        && successor.proof.is_none()
        && successor.terminal.is_none()
        && successor.owned_codex_listener.is_none()
        && successor.native_continuity == NativeContinuity::ReconnectOnly
}

/// Whether `started` is the daemon's started form of a prepared resume
/// successor of `source`: started under a complete ownership proof, on the
/// exact saved conversation, with only the continuity it learned on install.
pub fn is_retained_resume_commit(source: &Session, started: &Session) -> bool {
    let mut prepared = started.clone();
    prepared.proof = None;
    prepared.native_continuity = NativeContinuity::ReconnectOnly;
    is_retained_resume_successor(source, &prepared)
        && started
            .proof
            .as_ref()
            .is_some_and(crate::model::HostSessionProof::is_complete)
        && started.has_valid_native_continuity()
}

/// Whether `prepared` is an answer the daemon's resume preparation may give
/// for `source`: the source itself, when a live owner keeps it or a shared
/// Codex server may already serve it; the reconnect-only successor of an
/// ended retained actor; or a durable conversation under a new
/// allocation with nothing changed but how it reaches its provider.
/// Shape validation only: it grants no provider ownership, and the start
/// that follows still runs the daemon's normal admission.
pub fn is_prepared_resume(source: &Session, prepared: &Session) -> bool {
    if source == prepared || is_retained_resume_successor(source, prepared) {
        return true;
    }
    if !source.has_valid_native_continuity()
        || source.launch.session_id.is_none()
        || prepared.id == source.id
    {
        return false;
    }
    let mut expected = source.clone();
    expected.reset_owned_codex_listener();
    expected.id = prepared.id;
    expected.proof = None;
    expected.terminal = None;
    &expected == prepared
}

/// Whether `session` is a resume successor the daemon prepared but that never
/// started, of a provider whose processes outlive the daemon: it names its conversation, yet no host has proved it ran.
/// It must be prepared again rather than started in place, since preparing is
/// what refuses while an earlier process may still write that conversation,
/// and what keeps the lineage, and the agent, it was prepared to take over.
pub fn is_unstarted_resume_successor(session: &Session) -> bool {
    supports_retained_json_lines(session.launch.provider)
        && session.native_continuity == NativeContinuity::ReconnectOnly
        && session.proof.is_none()
        && session.terminal.is_none()
        && session.launch.session_id.is_some()
}

/// Whether `session` can go on for one whose provider ended before it named a
/// conversation, such as one that refused to start without a sign-in. A new
/// conversation looks the same; only its lineage tells them apart.
pub fn is_unnamed_successor(session: &Session) -> bool {
    supports_retained_json_lines(session.launch.provider)
        && session.native_continuity == NativeContinuity::ReconnectOnly
        && session.proof.is_none()
        && session.terminal.is_none()
        && session.launch.session_id.is_none()
}

/// The opaque conversation ID accepted by ACP's session/load.
pub fn valid_acp_session_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.contains(char::is_control)
}

/// An identity-only projection: `replacement` is `source` with nothing changed
/// but the conversation ID and native continuity its provider confirmed.
/// Callers must authenticate the exact source lineage before updating an
/// agent or pane.
pub fn is_confirmed_identity_update(source: &Session, replacement: &Session) -> bool {
    let Some(id) = replacement.launch.session_id.as_deref() else {
        return false;
    };
    let learns = match source.launch.provider {
        // Either can leave its conversation for another one while it runs.
        Provider::Claude | Provider::Omp => {
            uuid::Uuid::parse_str(id).is_ok()
                && source.native_continuity.is_supported_retained_actor()
        }
        // Only a thread on its own listener belongs to this hosted chat.
        Provider::Codex => {
            uuid::Uuid::parse_str(id).is_ok()
                && source.launch.session_id.is_none()
                && source.owns_codex_listener()
                && source.native_continuity == NativeContinuity::ReconnectOnly
        }
        // An ACP connection serves one conversation for its entire lifetime.
        provider if provider.is_acp() => {
            valid_acp_session_id(id)
                && source.launch.session_id.is_none()
                && source.owned_codex_listener.is_none()
                && (source.native_continuity == NativeContinuity::ReconnectOnly
                    || source.native_continuity.is_supported_retained_actor())
        }
        _ => false,
    };
    if !learns
        || !source.has_valid_native_continuity()
        || !replacement.has_valid_native_continuity()
        || !source
            .proof
            .as_ref()
            .is_some_and(|proof| proof.is_complete())
    {
        return false;
    }
    let mut projected = source.clone();
    projected.launch.session_id = replacement.launch.session_id.clone();
    if source.launch.provider == Provider::Codex
        && matches!(
            replacement.native_continuity,
            NativeContinuity::Durable { .. }
        )
    {
        projected.native_continuity = replacement.native_continuity.clone();
    }
    projected == *replacement
}

/// First identity for a daemon-owned Codex thread or an ACP conversation.
/// Their adapters keep the same conversation throughout each actor's lifetime,
/// so a stale copy without an ID can safely learn it from the saved copy.
pub fn is_first_stable_identity_update(source: &Session, replacement: &Session) -> bool {
    (source.launch.provider == Provider::Codex || source.launch.provider.is_acp())
        && is_confirmed_identity_update(source, replacement)
}

/// A formerly hosted pane may never have observed its first provider identity.
/// This narrow transition is usable only after authenticated upgrade resolution,
/// exact attachment and snapshot confirmation, followed by a writer receipt.
/// It does not authorize an ordinary snapshot to change saved ownership.
pub fn is_upgrade_identity_learning(source: &Session, replacement: &Session) -> bool {
    if source.launch.session_id.is_some()
        || (replacement.native_continuity.is_retained_actor()
            && !source.has_unnamed_retained_actor())
        || source.launch.recipe != replacement.launch.recipe
        || !source.has_valid_native_continuity()
        || source.owned_codex_listener.is_some() && !source.owns_codex_listener()
        || source
            .proof
            .as_ref()
            .zip(replacement.proof.as_ref())
            .is_none_or(|(old, new)| old.boot_id != new.boot_id)
        || source.terminal.as_ref().is_some_and(|terminal| {
            terminal.continuity.live_proof().as_ref() != source.proof.as_ref()
        })
        || replacement.terminal.as_ref().is_some_and(|terminal| {
            terminal.continuity.live_proof().as_ref() != replacement.proof.as_ref()
        })
    {
        return false;
    }
    let Some(identity) = replacement
        .launch
        .session_id
        .as_ref()
        .filter(|id| !id.is_empty() && id.len() <= 1024)
    else {
        return false;
    };
    let mut confirmed = source.clone();
    confirmed.launch.session_id = Some(identity.clone());
    is_upgrade_recovery(&confirmed, replacement)
}

/// A retained Codex holder may have issued the same confirmed thread with an
/// explicit resume prefix after its original fresh-thread descriptor. Only
/// that prefix can change; the endpoint and all execution settings stay exact.
pub(super) fn upgrade_recipe_matches(source: &Session, replacement: &Session) -> bool {
    if source.launch.recipe == replacement.launch.recipe {
        return true;
    }
    if source.launch.provider != Provider::Codex
        || source.launch.session_id != replacement.launch.session_id
        || !matches!(source.native_continuity, NativeContinuity::Durable { .. })
        || !source.owns_codex_listener()
        || !replacement.owns_codex_listener()
        || source
            .launch
            .recipe
            .arguments
            .iter()
            .any(|argument| argument == "resume")
    {
        return false;
    }
    let mut normalized = replacement.launch.recipe.clone();
    let Some(conversation) = replacement.launch.session_id.as_ref() else {
        return false;
    };
    let arguments = &normalized.arguments;
    if arguments.first().map(String::as_str) != Some("resume")
        || arguments.get(1) != Some(conversation)
    {
        return false;
    }
    normalized.arguments.drain(..2);
    normalized == source.launch.recipe
}

/// The exact endpoint a daemon allocated for one native Codex conversation.
/// The allocator remains unchanged when the current host proof rotates.
/// This is durable provenance, not authority for an arbitrary client to claim
/// a socket: the daemon also checks its retained/checkpointed state or its exact
/// allocation namespace before acting on client-supplied evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedCodexListener {
    pub socket: std::path::PathBuf,
    pub allocator: crate::model::HostSessionProof,
}

impl OwnedCodexListener {
    pub fn matches(&self, id: crate::model::TerminalId, recipe: &LaunchRecipe) -> bool {
        use std::path::Component;
        self.allocator.is_complete()
            && self.socket.is_absolute()
            && self
                .socket
                .components()
                .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
            && self
                .socket
                .file_name()
                .is_some_and(|name| name == "control.sock")
            && self
                .socket
                .parent()
                .and_then(std::path::Path::file_name)
                .is_some_and(|name| name == format!("cagents-codex-{id}").as_str())
            && codex_remote_argument(&recipe.arguments)
                .is_some_and(|(_, remote)| remote == format!("unix://{}", self.socket.display()))
    }
}

/// Index and value of the first remote argument, in either CLI spelling.
pub(super) fn codex_remote_argument(arguments: &[String]) -> Option<(usize, &str)> {
    arguments.iter().enumerate().find_map(|(index, argument)| {
        if argument == "--remote" {
            arguments
                .get(index + 1)
                .map(|value| (index, value.as_str()))
        } else {
            argument
                .strip_prefix("--remote=")
                .map(|value| (index, value))
        }
    })
}

pub(super) fn set_codex_remote(arguments: &mut [String], index: usize, address: String) {
    if arguments[index] == "--remote" {
        arguments[index + 1] = address;
    } else {
        arguments[index] = format!("--remote={address}");
    }
}

/// The local endpoint recorded by a Codex launch recipe. This is execution
/// evidence only; ownership and replacement admission are checked separately.
pub fn recorded_codex_socket(recipe: &LaunchRecipe) -> Option<std::path::PathBuf> {
    let (_, address) = codex_remote_argument(&recipe.arguments)?;
    let path = address
        .strip_prefix("unix://")
        .filter(|path| !path.is_empty())?;
    let path = std::path::PathBuf::from(path);
    Some(if path.is_absolute() {
        path
    } else {
        recipe.working_directory.join(path)
    })
}

#[cfg(test)]
mod continuity_api_tests {
    use super::*;

    #[test]
    fn native_continuity_retained_actor_helpers_classify_variants_and_protocol() {
        assert!(!NativeContinuity::ReconnectOnly.is_retained_actor());
        assert!(!NativeContinuity::ReconnectOnly.is_supported_retained_actor());
        assert_eq!(
            NativeContinuity::ReconnectOnly.retained_actor_protocol(),
            None
        );

        let durable = NativeContinuity::Durable {
            provider_version: "1.0".into(),
        };
        assert!(!durable.is_retained_actor());
        assert!(!durable.is_supported_retained_actor());
        assert!(durable.retains_provider());

        let supported = NativeContinuity::RetainedClaudeActor {
            protocol: NativeContinuity::RETAINED_ACTOR_PROTOCOL,
        };
        assert!(supported.is_retained_actor());
        assert!(supported.is_supported_retained_actor());
        assert!(supported.retains_provider());
        assert_eq!(
            supported.retained_actor_protocol(),
            Some(NativeContinuity::RETAINED_ACTOR_PROTOCOL)
        );

        let older = NativeContinuity::RetainedClaudeActor { protocol: 1 };
        assert!(older.is_retained_actor());
        assert!(!older.is_supported_retained_actor());
        assert!(older.retains_provider());
        assert_eq!(older.retained_actor_protocol(), Some(1));
    }

    #[test]
    fn session_validates_provider_agnostic_retained_actor_continuity() {
        use crate::agent::Provider;
        use crate::model::{
            BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe, TerminalId,
        };
        use std::collections::BTreeMap;

        let complete_proof = Some(HostSessionProof {
            boot_id: BootId::new("boot"),
            host_session_id: HostSessionId::new("session"),
            host_incarnation: HostIncarnation::new("incarnation"),
        });

        let make =
            |provider: Provider, session_id: Option<&str>, continuity: NativeContinuity| Session {
                id: TerminalId::new(),
                launch: crate::chat::Launch {
                    provider,
                    recipe: LaunchRecipe {
                        program: provider.executable().into(),
                        arguments: Vec::new(),
                        working_directory: "/tmp".into(),
                        environment: BTreeMap::new(),
                        unset_environment: Default::default(),
                    },
                    session_id: session_id.map(str::to_owned),
                    draft_model: None,
                },
                proof: complete_proof.clone(),
                terminal: None,
                owned_codex_listener: None,
                native_continuity: continuity,
            };

        for provider in [
            Provider::Claude,
            Provider::Omp,
            Provider::Antigravity,
            Provider::Muse,
        ] {
            let continuity = NativeContinuity::RetainedClaudeActor {
                protocol: NativeContinuity::RETAINED_ACTOR_PROTOCOL,
            };
            let unnamed = make(provider, None, continuity.clone());
            assert!(
                unnamed.has_valid_native_continuity(),
                "unnamed {provider:?} retained actor should be valid"
            );
            assert!(
                unnamed.has_unnamed_retained_actor(),
                "unnamed {provider:?} retained actor should be recognized"
            );

            let valid_id = if provider == Provider::Muse {
                "muse-session-1"
            } else {
                "550e8400-e29b-41d4-a716-446655440000"
            };
            let named = make(provider, Some(valid_id), continuity.clone());
            assert!(named.has_valid_native_continuity());
            assert!(!named.has_unnamed_retained_actor());

            let encoded = serde_json::to_string(&continuity).unwrap();
            let decoded: NativeContinuity = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, continuity);
        }

        // Non-UUID session IDs are rejected for UUID-based providers under retained-actor continuity.
        let bad_omp = make(
            Provider::Omp,
            Some("not-a-uuid"),
            NativeContinuity::RetainedClaudeActor {
                protocol: NativeContinuity::RETAINED_ACTOR_PROTOCOL,
            },
        );
        assert!(!bad_omp.has_valid_native_continuity());

        for provider in [
            Provider::Claude,
            Provider::Omp,
            Provider::Antigravity,
            Provider::Muse,
        ] {
            let (first, second) = if provider == Provider::Muse {
                ("muse-session-1", "muse-session-2")
            } else {
                (
                    "550e8400-e29b-41d4-a716-446655440000",
                    "9b2f3a52-4a0e-4c43-9a52-2f1d6f1f0a11",
                )
            };
            let retained = NativeContinuity::RetainedClaudeActor {
                protocol: NativeContinuity::RETAINED_ACTOR_PROTOCOL,
            };
            let unnamed = make(provider, None, retained.clone());
            let naming = |id: &str| {
                let mut named = unnamed.clone();
                named.launch.session_id = Some(id.into());
                named
            };
            // The first name a helper confirms is learned for every provider.
            assert!(is_confirmed_identity_update(&unnamed, &naming(first)));
            // A name replaces another one only where the provider can leave its
            // conversation while it runs, and there a missing name isn't
            // necessarily the first one.
            let speaks_acp = provider.speaks_acp();
            assert_eq!(
                is_confirmed_identity_update(&naming(first), &naming(second)),
                !speaks_acp,
                "{provider:?}"
            );
            assert_eq!(
                is_first_stable_identity_update(&unnamed, &naming(first)),
                speaks_acp,
                "{provider:?}"
            );

            // The daemon resumes an ended helper's conversation, and nothing
            // else, under a new allocation that must be prepared again if it
            // never starts.
            for source in [&unnamed, &naming(first)] {
                let mut successor = naming(first);
                successor.id = TerminalId::new();
                successor.proof = None;
                successor.native_continuity = NativeContinuity::ReconnectOnly;
                assert!(is_retained_resume_successor(source, &successor));
                assert!(is_unstarted_resume_successor(&successor));
                successor.launch.recipe.arguments.push("--other".into());
                assert!(!is_retained_resume_successor(source, &successor));
            }
        }

        // Codex cannot use retained-actor continuity.
        let bad_codex = make(
            Provider::Codex,
            None,
            NativeContinuity::RetainedClaudeActor {
                protocol: NativeContinuity::RETAINED_ACTOR_PROTOCOL,
            },
        );
        assert!(!bad_codex.has_valid_native_continuity());
        assert!(!bad_codex.has_unnamed_retained_actor());
    }
}
