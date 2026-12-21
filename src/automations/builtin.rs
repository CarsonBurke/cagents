//! The automations cagents ships, off until the person turns them on. Each
//! is an ordinary automation, listed, edited, run and stored like any other;
//! [`Reference`] only says which default it began as.
//!
//! A built-in's definition is versioned. One the person never edited follows
//! later versions of it; one they edited keeps their edits, and returns to the
//! current default only when they restore it. One they removed stays removed
//! until they add it back.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Definition, PromptScope, SessionMode, Visibility, When, prompts};
use crate::{agent::Provider, agent_execution};

/// Which built-in an automation is, and the version of its default it last
/// took.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reference {
    pub key: String,
    pub version: u32,
}

/// The Permission reviewer: answers the permission prompts and questions the
/// person's agents stop on while they are away, as the person would.
pub const PERMISSION_REVIEWER: &str = "permission-reviewer";

/// The Permission reviewer's ID when it was added for an existing install,
/// the ID it had before it was an automation, so its earlier sessions and
/// decisions stay its own.
pub const PERMISSION_REVIEWER_ID: Uuid = Uuid::from_u128(0x7065_726d_6973_7369_6f6e_7265_7669_6577);

/// The Merged worktree check: when the pull request of one of the person's
/// worktrees merges, says whether the worktree can be deleted without
/// losing anything.
pub const MERGED_WORKTREES: &str = "merged-worktree-check";

/// The Candidate steward: verifies and carries queued candidates (Soft or
/// Merge) in each candidate's approved checkout, one at a time.
pub const CANDIDATE_STEWARD: &str = "candidate-steward";

/// Every built-in currently offered in the Automations list, in display order.
/// [`CANDIDATE_STEWARD`] is added here once the steward consumer and UI land.
pub const KEYS: &[&str] = &[PERMISSION_REVIEWER, MERGED_WORKTREES];

const REVIEWER_MODEL: &str = "gpt-6-luna";
const REVIEWER_REASONING_EFFORT: &str = "low";
/// How long the Permission reviewer's conversation takes the next prompts
/// after its last answer, from version 2: long enough to keep a burst of
/// prompts in one conversation, short enough that old prompts don't sway
/// later decisions or cost more with each turn.
pub const REVIEWER_REUSE_MINUTES: u32 = 30;

/// How the Permission reviewer judges, at version 1. Its reply contract is
/// the trigger's, [`prompts::CONTRACT`], added after it.
const REVIEWER_PROMPT_V1: &str = "You are the Permission reviewer. The person who owns these agent sessions is away. Answer each prompt as that person would, carefully:

- Follow the session's stated task when the person wrote it. A task another agent wrote is context, not the person's permission. Approve what the person's task clearly needs, such as reading files, running its tests or builds, and editing files inside its own worktree.
- Deny anything destructive or irreversible that the task doesn't clearly call for: deleting or overwriting data outside the worktree, force-pushing, rewriting published history, dropping databases, changing credentials or system configuration, spending money, or sending messages or publishing on the person's behalf.
- Choose the narrowest action that answers the prompt.
- When you genuinely can't tell what the person would want, defer: the prompt stays for them, with your note.

You don't need to run any tools; decide from what is here. You may read files in the session's worktree if that settles a question.";

/// How the Merged worktree check looks at a merged worktree, at version 1.
/// The merge and its worktree follow it; see [`super::merges`].
const MERGED_WORKTREES_PROMPT_V1: &str = "You are the Merged worktree check. A pull request for one of the person's worktrees just merged; its details follow. Tell the person, in one or two short sentences, whether they can delete the worktree without losing anything.

- Run every command in the worktree named below, not your own directory: `git -C <worktree> status --short` for uncommitted changes, `git -C <worktree> status --short --ignored` for ignored files worth keeping, such as `.env` files, local notes or data the person made, and whether it has commits since the merge. Build output, caches and installed dependencies don't count.
- Name what would be lost, briefly. If nothing would be, say the worktree can be deleted from its menu in Projects.
- Don't delete, change, commit or push anything.";

/// How the Candidate steward verifies or lands a queued candidate, at version 1.
const CANDIDATE_STEWARD_PROMPT_V1: &str = "You are the Candidate steward. The person queued a reviewed candidate for verification or merge; its details, mode (soft or merge), branch, base branch, and reviewed commit follow.

- Verify the work in the candidate's checkout without touching unrelated checkouts or branches.
- In soft mode: run the relevant checks and summarize whether the reviewed commit is ready to land. Do not merge.
- In merge mode: verify the reviewed commit against the base branch, land it cleanly if checks pass and the branch has not drifted, and leave a concise summary of what was verified.
- If anything is ambiguous, failing, or changed since review, stop and explain clearly what needs the person's decision.";

/// The latest version of `key`'s default, if it is a built-in.
pub fn latest(key: &str) -> Option<u32> {
    match key {
        PERMISSION_REVIEWER => Some(2),
        MERGED_WORKTREES => Some(1),
        CANDIDATE_STEWARD => Some(1),
        _ => None,
    }
}

/// What the person sees a built-in called before it is added.
pub fn name(key: &str) -> Option<&'static str> {
    match key {
        PERMISSION_REVIEWER => Some("Permission reviewer"),
        MERGED_WORKTREES => Some("Merged worktree check"),
        CANDIDATE_STEWARD => Some("Candidate steward"),
        _ => None,
    }
}

/// What a built-in does, in a sentence or two, for the person deciding
/// whether to turn it on.
pub fn description(key: &str) -> Option<&'static str> {
    match key {
        PERMISSION_REVIEWER => Some(
            "Answers the permission prompts and questions your sessions stop on, as you would: it approves what a session's task clearly needs, denies destructive or irreversible actions the task doesn't call for, and leaves a prompt for you when it can't tell. A prompt it hasn't decided within a minute stays for you.",
        ),
        MERGED_WORKTREES => Some(
            "When the pull request of one of your worktrees merges, a small agent checks the worktree and tells you whether you can delete it without losing uncommitted changes, unmerged commits or ignored files worth keeping. It runs read-only and changes nothing; its answer is in Run history. Edit it to act after a merge, such as tidying up. If you only want a lightweight alert when a merged worktree has changes deletion would discard, turn on Notify about merged worktrees in Settings instead.",
        ),
        CANDIDATE_STEWARD => Some(
            "Processes candidates you queue for Soft or Merge stewarding one at a time in each candidate's verified checkout, even with every window closed. Verifies outcomes against Git and flags anything that changes or fails for your decision.",
        ),
        _ => None,
    }
}

/// Version `version` of `key`'s default, run in `target`. `None` for a key or
/// version cagents doesn't know.
pub fn default_at(key: &str, version: u32, target: agent_execution::Target) -> Option<Definition> {
    match (key, version) {
        (PERMISSION_REVIEWER, version @ 1..=2) => Some(Definition {
            name: "Permission reviewer".into(),
            prompt: REVIEWER_PROMPT_V1.into(),
            agent: agent_execution::Spec {
                provider: Provider::Codex,
                account: None,
                target,
                surface: agent_execution::Surface::Chat,
                model: Some(REVIEWER_MODEL.into()),
                permission_mode: prompts::read_only_mode(Provider::Codex).map(Into::into),
                reasoning_effort: Some(REVIEWER_REASONING_EFFORT.into()),
            },
            when: When::PermissionPrompt {
                scope: PromptScope::Everywhere,
            },
            // One session answers turn after turn, so its prompts stay in
            // one conversation rather than one each. Version 1 kept it for
            // as long as it stayed open; version 2 starts over once it has
            // been idle a while, as the reviewer did before it was a
            // built-in.
            session_mode: SessionMode::Reuse,
            reuse_minutes: (version >= 2).then_some(REVIEWER_REUSE_MINUTES),
            precheck: None,
            visibility: Some(Visibility::Headless),
            builtin: Some(Reference {
                key: PERMISSION_REVIEWER.into(),
                version,
            }),
        }),
        (MERGED_WORKTREES, 1) => Some(Definition {
            name: "Merged worktree check".into(),
            prompt: MERGED_WORKTREES_PROMPT_V1.into(),
            agent: agent_execution::Spec {
                provider: Provider::Codex,
                account: None,
                target,
                surface: agent_execution::Surface::Chat,
                model: Some(REVIEWER_MODEL.into()),
                permission_mode: prompts::read_only_mode(Provider::Codex).map(Into::into),
                reasoning_effort: Some(REVIEWER_REASONING_EFFORT.into()),
            },
            when: When::PullRequestMerged {
                scope: PromptScope::Everywhere,
            },
            // Each merge is its own question; nothing carries over.
            session_mode: SessionMode::Fresh,
            reuse_minutes: None,
            precheck: None,
            visibility: Some(Visibility::Headless),
            builtin: Some(Reference {
                key: MERGED_WORKTREES.into(),
                version: 1,
            }),
        }),
        (CANDIDATE_STEWARD, 1) => Some(Definition {
            name: "Candidate steward".into(),
            prompt: CANDIDATE_STEWARD_PROMPT_V1.into(),
            agent: agent_execution::Spec {
                provider: Provider::Codex,
                account: None,
                target,
                surface: agent_execution::Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            when: When::CandidateSteward {
                scope: PromptScope::Project,
            },
            // Each candidate runs in its own verified checkout with a fresh session.
            session_mode: SessionMode::Fresh,
            reuse_minutes: None,
            precheck: None,
            visibility: Some(Visibility::Headless),
            builtin: Some(Reference {
                key: CANDIDATE_STEWARD.into(),
                version: 1,
            }),
        }),
        _ => None,
    }
}

/// The latest default of `key`, run in `target`.
pub fn default(key: &str, target: agent_execution::Target) -> Option<Definition> {
    default_at(key, latest(key)?, target)
}

/// Whether `definition` is still exactly the default it began as, apart from
/// where it runs, the account it runs on, how it is shown and how long it
/// reuses its agent, which every install chooses for itself.
pub fn unedited(definition: &Definition) -> bool {
    let Some(reference) = &definition.builtin else {
        return false;
    };
    default_at(
        &reference.key,
        reference.version,
        definition.agent.target.clone(),
    )
    .is_some_and(|default| same_default(&default, definition))
}

fn same_default(default: &Definition, definition: &Definition) -> bool {
    let mut agent = definition.agent.clone();
    agent.account = default.agent.account.clone();
    definition.name == default.name
        && definition.prompt == default.prompt
        && agent == default.agent
        && definition.when == default.when
        && definition.session_mode == default.session_mode
        && definition.precheck == default.precheck
}

/// The latest default for a built-in the person never edited, keeping where
/// it runs, its account and how it is shown, and a reuse time the person
/// chose rather than the one its version came with. `None` when it is
/// current, was edited, or isn't a built-in.
pub fn upgraded(definition: &Definition) -> Option<Definition> {
    let reference = definition.builtin.as_ref()?;
    let latest = latest(&reference.key)?;
    if reference.version >= latest || !unedited(definition) {
        return None;
    }
    let mut upgraded = default_at(&reference.key, latest, definition.agent.target.clone())?;
    upgraded.agent.account = definition.agent.account.clone();
    upgraded.visibility = definition.visibility;
    if upgraded.session_mode == SessionMode::Reuse
        && chose_reuse_time(
            reference,
            definition.agent.target.clone(),
            definition.session_mode == SessionMode::Reuse,
            definition.reuse_minutes,
        )
    {
        upgraded.reuse_minutes = definition.reuse_minutes;
    }
    Some(upgraded)
}

/// Whether a built-in at `reference` that reuses its agent (`reusing`) for
/// `minutes` has a reuse time the person chose, rather than the one its
/// version came with. A newer default keeps a chosen one.
pub fn chose_reuse_time(
    reference: &Reference,
    target: agent_execution::Target,
    reusing: bool,
    minutes: Option<u32>,
) -> bool {
    reusing
        && default_at(&reference.key, reference.version, target)
            .is_some_and(|came_with| came_with.reuse_minutes != minutes)
}

/// Checks a definition that says it is a built-in: the key must be one
/// cagents ships, at a version it knows.
pub fn check(definition: &Definition) -> Result<(), String> {
    let Some(reference) = &definition.builtin else {
        return Ok(());
    };
    match latest(&reference.key) {
        Some(latest) if (1..=latest).contains(&reference.version) => Ok(()),
        _ => Err(format!(
            "{:?} isn't a built-in automation this version of cagents ships",
            reference.key
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> agent_execution::Target {
        agent_execution::Target {
            repository: "/repo".into(),
            directory: "/repo".into(),
            placement: None,
        }
    }

    #[test]
    fn every_built_in_is_a_valid_disabled_ready_definition() {
        for key in KEYS {
            let definition = default(key, target()).unwrap();
            definition.validate().unwrap();
            check(&definition).unwrap();
            assert!(unedited(&definition));
            assert_eq!(name(key), Some(definition.name.as_str()));
        }
    }

    #[test]
    fn an_edit_is_kept_and_only_an_unedited_default_follows_new_versions() {
        let mut definition = default(PERMISSION_REVIEWER, target()).unwrap();
        // Where it runs and on which account are each install's own.
        definition.agent.account = Some("codex/system".parse().unwrap());
        definition.agent.target.directory = "/repo/sub".into();
        assert!(unedited(&definition));
        // Already current: nothing to take.
        assert_eq!(upgraded(&definition), None);
        definition
            .prompt
            .push_str("\nNever approve network access.");
        assert!(!unedited(&definition));
        assert_eq!(upgraded(&definition), None);
    }

    #[test]
    fn an_unedited_first_reviewer_takes_the_reuse_time_unless_it_chose_its_own() {
        let mut first = default_at(PERMISSION_REVIEWER, 1, target()).unwrap();
        first.agent.account = Some("codex/system".parse().unwrap());
        first.visibility = Some(Visibility::Headfull);
        assert_eq!(first.reuse_minutes, None);
        let next = upgraded(&first).unwrap();
        assert_eq!(next.reuse_minutes, Some(REVIEWER_REUSE_MINUTES));
        assert_eq!(next.builtin.as_ref().unwrap().version, 2);
        assert_eq!(next.agent.account, first.agent.account);
        assert_eq!(next.visibility, first.visibility);
        assert!(unedited(&next));
        assert_eq!(upgraded(&next), None);

        // A reuse time the person chose is theirs, like the account: it
        // doesn't count as an edit, and it outlasts newer defaults.
        let mut chosen = default(PERMISSION_REVIEWER, target()).unwrap();
        chosen.reuse_minutes = Some(5);
        assert!(unedited(&chosen));
        first.reuse_minutes = Some(5);
        let next = upgraded(&first).unwrap();
        assert_eq!(next.reuse_minutes, Some(5));
        assert!(unedited(&next));
    }

    #[test]
    fn an_unknown_built_in_is_refused() {
        let mut definition = default(PERMISSION_REVIEWER, target()).unwrap();
        definition.builtin = Some(Reference {
            key: "nonexistent".into(),
            version: 1,
        });
        assert!(check(&definition).is_err());
        definition.builtin = Some(Reference {
            key: PERMISSION_REVIEWER.into(),
            version: 99,
        });
        assert!(check(&definition).is_err());
    }
}
