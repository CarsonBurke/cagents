//! What a provider's permission modes are called and what they allow, as
//! every client says it: the desktop's pickers and the phone's.

use crate::agent::Provider;
use crate::agent_execution::permission::{allows_no_more, codex_launch};

/// The mode that has the agent explore and plan before it changes anything.
pub const PLAN: &str = "plan";

/// The permission modes a new conversation of `provider` can start in, in
/// the order its picker lists them, before the conversation lists its own:
/// what the desktop's draft offers and what the phone may start an agent in.
/// Policy on the machine may still forbid some
/// ([`super::managed_permission::forbids_mode`]).
pub fn draft_modes(provider: Provider) -> Vec<String> {
    match provider {
        Provider::Claude => vec![
            "manual".into(),
            "acceptEdits".into(),
            "auto".into(),
            PLAN.into(),
            "dontAsk".into(),
            "bypassPermissions".into(),
        ],
        Provider::Codex => vec!["readOnly".into(), "workspaceWrite".into(), "yolo".into()],
        // An ACP agent's own modes, by what they mean, until its
        // session lists the ones it offers.
        Provider::Antigravity | Provider::Muse => provider
            .acp()
            .into_iter()
            .flat_map(|acp| acp.mode_meanings())
            .map(str::to_owned)
            // Antigravity takes bypass as a switch of its launch.
            .chain(
                (provider == Provider::Antigravity).then(|| super::ANTIGRAVITY_BYPASS.to_owned()),
            )
            .collect(),
        Provider::Omp => Vec::new(),
    }
}

/// What a new agent's launch spec ([`crate::agent_execution::Spec`]) names
/// the draft mode `mode` of `provider`, which [`draft_modes`] lists: the
/// mode the desktop's draft launches. Codex's draft names its approval and
/// sandbox pairs, which its launch spells separately; every other provider's
/// draft mode is already its launch's.
pub fn spec_mode(provider: Provider, mode: &str) -> &str {
    match (provider, mode) {
        (Provider::Codex, "readOnly") => "on-request/read-only",
        (Provider::Codex, "workspaceWrite") => "on-request/workspace-write",
        (Provider::Codex, "yolo") => "never/danger-full-access",
        _ => mode,
    }
}

/// The permissions an agent started with nobody there can be given, as a
/// launch spec names them: the draft's, and the ones a chat has no use for.
/// Codex's sandboxes without questions let such a run go on inside them, and
/// Oh My Pi's modes are given as its launch takes them.
pub fn unattended_modes(provider: Provider) -> Vec<String> {
    let mut modes: Vec<String> = draft_modes(provider)
        .iter()
        .map(|mode| spec_mode(provider, mode).to_owned())
        .collect();
    match provider {
        Provider::Codex => {
            modes.insert(1, "never/read-only".into());
            modes.insert(3, "never/workspace-write".into());
        }
        Provider::Omp => modes.extend(
            provider
                .permission_modes()
                .iter()
                .map(|mode| (*mode).to_owned()),
        ),
        // It goes on without what its settings don't allow.
        Provider::Muse if !modes.iter().any(|mode| mode == "dontAsk") => {
            modes.push("dontAsk".into());
        }
        _ => {}
    }
    modes.retain(|mode| provider.check_permission_mode(mode).is_ok());
    modes
}

/// What `mode` of `provider` means, for one its terminal calls by a name of
/// its own, such as Muse's `never`.
pub fn meaning(provider: Provider, mode: &str) -> &str {
    if provider == Provider::Claude && mode == "default" {
        return "manual";
    }
    provider
        .acp()
        .into_iter()
        .flat_map(|acp| acp.modes)
        .find(|(name, _)| *name == mode)
        .map_or(mode, |(_, meaning)| meaning)
}

/// Whether both names mean the same permission mode of `provider`.
pub fn same_mode(provider: Provider, one: &str, other: &str) -> bool {
    let means = |mode| meaning(provider, spec_mode(provider, mode));
    means(one) == means(other)
}

/// The mode a process launched in the launch spec's `mode` of `provider` runs
/// in, as it reports and takes it: Claude Code's read-only mode is its
/// `dontAsk`, launched with what confines it.
pub fn process_mode(provider: Provider, mode: &str) -> &str {
    match (provider, mode) {
        (Provider::Claude, crate::agent::claude::READ_ONLY) => "dontAsk",
        _ => mode,
    }
}

/// Whether an agent of `provider` in `mode` never stops to have an action
/// approved: it runs them all, or goes on without those it may not run.
pub fn never_asks(provider: Provider, mode: &str) -> bool {
    let mode = meaning(provider, mode);
    skips_approvals(mode)
        || mode == "dontAsk"
        || (provider == Provider::Codex && (mode == "never" || mode.starts_with("never/")))
        || (provider == Provider::Claude && mode == crate::agent::claude::READ_ONLY)
}

/// Whether a new agent's launch spec can start `provider` in its draft mode
/// `mode`, translated by [`spec_mode`], as the phone's start does.
pub fn spec_takes(provider: Provider, mode: &str) -> bool {
    provider
        .check_permission_mode(spec_mode(provider, mode))
        .is_ok()
}

/// Whether a turn of `provider` keeps the permission mode it began in, so that
/// one chosen meanwhile counts from the next.
pub fn changes_between_turns(provider: Provider) -> bool {
    provider == Provider::Codex
}

/// Why `mode` can't be chosen during the turn `snapshot` shows. A provider that
/// [`changes_between_turns`] takes one for the next turn only where that allows
/// less, and none while it compacts.
pub fn turn_refusal(provider: Provider, mode: &str, snapshot: &super::Snapshot) -> Option<String> {
    if !changes_between_turns(provider) {
        return None;
    }
    let now = snapshot.permission_mode.as_deref();
    let Some(now) = now.filter(|_| !snapshot.compacting) else {
        return Some(between_turns(provider));
    };
    let label = label(provider, mode);
    if mode == now {
        // It can be chosen again in place of the one that was to follow.
        return snapshot
            .next_permission_mode
            .is_none()
            .then(|| format!("This turn already has {label}."));
    }
    allows_no_more(provider, mode, now).then(|| {
        format!(
            "{label} allows more than this turn does. Choose it once the turn ends, or stop the turn first."
        )
    })
}

/// What the modes that `snapshot`'s turn doesn't take have in common, where
/// there are any among those offered.
pub fn turn_limits(provider: Provider, snapshot: &super::Snapshot) -> Option<String> {
    let now = snapshot.permission_mode.as_deref();
    let mut refused = snapshot
        .capabilities
        .permission_modes
        .iter()
        .filter(|mode| Some(mode.as_str()) != now)
        .filter_map(|mode| turn_refusal(provider, mode, snapshot));
    let refused = refused.next()?;
    Some(if now.is_none() || snapshot.compacting {
        refused
    } else {
        "Permissions that allow more can be chosen once this turn ends.".into()
    })
}

fn between_turns(provider: Provider) -> String {
    format!(
        "{} takes a permission change between turns. Choose it once this turn ends, or stop the turn first.",
        provider.label()
    )
}

/// What a list of modes says of the one a turn keeps while another follows.
pub const UNTIL_TURN_ENDS: &str = "In force until this turn ends";

/// Says that the turn under way goes on in `now`.
pub fn this_turn_keeps(provider: Provider, now: Option<&str>) -> String {
    let now = now.map_or_else(
        || own(provider).into(),
        |now| std::borrow::Cow::Borrowed(label(provider, now)),
    );
    format!("This turn keeps {now}.")
}

/// Says that `next` counts only once the turn that runs in `now` is over.
pub fn from_the_next_turn(provider: Provider, now: Option<&str>, next: &str) -> String {
    format!(
        "{} {} starts with the next one.",
        this_turn_keeps(provider, now),
        label(provider, next)
    )
}

/// The name of `provider`'s permission mode `mode`, which cagents knows by
/// what it means. Muse's modes correspond only roughly to Claude's: they
/// work by Muse's permission rules, so they keep Muse's own names, shortened.
pub fn label(provider: Provider, mode: &str) -> &str {
    if provider == Provider::Codex
        && let Some((label, _)) = codex_pair(mode)
    {
        return label;
    }
    match (provider, mode) {
        (Provider::Claude, crate::agent::claude::READ_ONLY) => "Read only, never ask",
        (Provider::Muse, "manual") => "Ask before unmatched",
        (Provider::Muse, "auto") => "Ask on request",
        (Provider::Muse, "dontAsk") => "Deny unmatched",
        (Provider::Muse, "bypassPermissions") => "Allow all",
        // Antigravity's own name for its bypass, `always-proceed`.
        (Provider::Antigravity, "bypassPermissions") => "Always proceed",
        _ => generic_label(mode),
    }
}

/// What a launch spec's permission `mode` of `provider` is called: besides
/// what [`label`] knows, a Codex approval policy named alone, which leaves
/// the sandbox to Codex's settings, and Oh My Pi's own modes.
pub fn spec_label(provider: Provider, mode: &str) -> &str {
    match (provider, mode) {
        (Provider::Codex, "never") => "Never ask",
        (Provider::Codex, "on-request") => "Ask when the agent requests it",
        (Provider::Codex, "on-failure") => "Ask on failure",
        (Provider::Codex, "untrusted") => "Ask before unknown commands",
        (Provider::Omp, "always-ask") => "Always ask",
        (Provider::Omp, "write") => "Allow writes",
        _ => label(provider, meaning(provider, mode)),
    }
}

/// What a launch spec's permission `mode` of `provider`, as [`spec_label`]
/// names it, lets the agent do.
pub fn spec_description(provider: Provider, mode: &str) -> &str {
    match (provider, mode) {
        (Provider::Codex, "never" | "on-request" | "on-failure" | "untrusted") => {
            "What Codex's own sandbox setting allows"
        }
        (Provider::Omp, "always-ask") => "Review every tool request",
        (Provider::Omp, "write") => "Allow file changes; review other tool requests",
        _ => description(provider, meaning(provider, mode)),
    }
}

/// What stands for a mode `provider` runs in that cagents can't tell.
pub fn own(provider: Provider) -> String {
    format!("{}’s own permissions", provider.label())
}

fn generic_label(mode: &str) -> &str {
    match mode {
        "default" | "manual" => "Ask before edits",
        "readOnly" => "Read only",
        "workspaceWrite" => "Workspace write",
        "acceptEdits" => "Auto-accept edits",
        "auto" => "Auto",
        "plan" => "Plan",
        "dontAsk" => "Allowed actions only",
        "bypassPermissions" | "yolo" => "YOLO",
        _ => mode,
    }
}

/// Whether an agent in `mode` runs every action without asking.
pub fn skips_approvals(mode: &str) -> bool {
    matches!(
        mode,
        "bypassPermissions" | "yolo" | "never/danger-full-access"
    )
}

/// What permission mode `mode` of `provider` lets the agent do, in a line.
pub fn description(provider: Provider, mode: &str) -> &str {
    if provider == Provider::Codex
        && let Some((_, description)) = codex_pair(mode)
    {
        return description;
    }
    match (provider, mode) {
        (Provider::Claude, crate::agent::claude::READ_ONLY) => {
            "Read files; refuse anything else without asking"
        }
        // The name people may know it by from Claude Code. The phone shows
        // this line too, so it stays short.
        (Provider::Claude, "dontAsk") => {
            "Block actions that are not already allowed. Claude Code calls it Don't ask"
        }
        // Antigravity's own descriptions of its modes.
        (Provider::Antigravity, "default") => "Ask before edits and commands",
        (Provider::Antigravity, "acceptEdits") => {
            "Approve file edits in the chat's folder without asking"
        }
        (Provider::Antigravity, "auto") => {
            "Approve edits and safe commands; ask before irreversible actions"
        }
        (Provider::Antigravity, "plan") => "Plan carefully before carrying out a task",
        // An organisation's account can still require its own approvals.
        (Provider::Antigravity, "bypassPermissions") => {
            "Run every action without asking, unless your organization requires it"
        }
        // Muse's.
        (Provider::Muse, "manual") => "Ask for approval when no permission rule covers the action",
        (Provider::Muse, "auto") => "Ask for approval only when the action requires it",
        (Provider::Muse, "bypassPermissions") => "Run every action without asking for approval",
        (Provider::Muse, "dontAsk") => "Refuse any action no permission rule covers",
        _ => generic_description(mode),
    }
}

fn generic_description(mode: &str) -> &str {
    match mode {
        "manual" | "default" => "Review tool requests before allowing them",
        "acceptEdits" => "Allow file edits; review other tool requests",
        "auto" => "Claude checks each action and blocks risky ones",
        "plan" => "Explore and plan before making changes",
        "dontAsk" => "Block actions that are not already allowed",
        "bypassPermissions" | "yolo" => "Skip approval checks",
        "readOnly" => "Read files without changing them",
        "workspaceWrite" => "Allow changes inside the chat's folder",
        _ => "Provider permission policy",
    }
}

/// Whether `mode` is an approval policy and sandbox pair, as a Codex launch
/// spells it.
pub fn is_codex_pair(mode: &str) -> bool {
    codex_pair(mode).is_some()
}

/// Whether a Codex chat in `mode`, whenever it asks, can only read files
/// unless a change is approved.
pub fn codex_reads_only(mode: &str) -> bool {
    mode == "readOnly" || mode.ends_with("/read-only")
}

/// Whether a Codex chat that goes from `mode` to `editing` may change files in
/// its folder and nothing else is different: Codex asks when it did before.
pub fn codex_only_adds_edits(mode: &str, editing: &str) -> bool {
    let parts = |mode| codex_launch(spec_mode(Provider::Codex, mode));
    let (approval, sandbox) = parts(mode);
    sandbox == Some("read-only") && parts(editing) == (approval, Some("workspace-write"))
}

/// The name and description of a Codex approval and sandbox pair, such as
/// `never/workspace-write`, which a thread or an agent's launch can run in
/// beside the draft's named modes: the sandbox, then when Codex asks.
/// `untrusted` asks before any command it doesn't know to be safe,
/// `on-request` when the agent asks to leave the sandbox, `on-failure` when
/// a sandboxed command fails, and `never` asks at all.
fn codex_pair(mode: &str) -> Option<(&'static str, &'static str)> {
    Some(match mode {
        "untrusted/read-only" => (
            "Read only, ask before unknown commands",
            "Read files; ask before any command not known to be safe",
        ),
        "on-request/read-only" => ("Read only", "Read files without changing them"),
        "on-failure/read-only" => (
            "Read only, ask on failure",
            "Read files; ask to retry a failed command outside the sandbox",
        ),
        "never/read-only" => (
            "Read only, never ask",
            "Read files; refuse anything else without asking",
        ),
        "untrusted/workspace-write" => (
            "Workspace write, ask before unknown commands",
            "Allow changes inside the chat's folder; ask before any command not known to be safe",
        ),
        "on-request/workspace-write" => {
            ("Workspace write", "Allow changes inside the chat's folder")
        }
        "on-failure/workspace-write" => (
            "Workspace write, ask on failure",
            "Allow changes inside the chat's folder; ask to retry a failed command outside it",
        ),
        "never/workspace-write" => (
            "Workspace write, never ask",
            "Allow changes inside the chat's folder; refuse anything outside it without asking",
        ),
        "untrusted/danger-full-access" => (
            "Full access, ask before unknown commands",
            "No sandbox; ask before any command not known to be safe",
        ),
        "on-request/danger-full-access" => (
            "Full access",
            "No sandbox; ask only when the agent requests approval",
        ),
        "on-failure/danger-full-access" => (
            "Full access, ask on failure",
            "No sandbox; ask after a command fails",
        ),
        "never/danger-full-access" => ("YOLO", "Skip approval checks"),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mode a draft offers is one a new agent's launch spec takes, so the
    /// phone and the daemon start an agent in what the desktop's picker
    /// named, Antigravity's bypass switch included (#7753).
    #[test]
    fn every_draft_mode_names_a_mode_a_launch_spec_takes() {
        for provider in Provider::ALL {
            for mode in draft_modes(provider) {
                let spec = spec_mode(provider, &mode);
                assert!(spec_takes(provider, &mode), "{provider:?} {mode}");
                assert_eq!(
                    provider.check_permission_mode(spec),
                    Ok(()),
                    "{provider:?} {mode} as {spec}"
                );
            }
        }
    }

    /// Muse's modes mean what Claude's of the same names do only roughly: they
    /// keep Muse's own words rather than Claude's (#3380).
    #[test]
    fn muse_modes_keep_their_own_names() {
        for (mode, muse, claude) in [
            ("manual", "Ask before unmatched", "Ask before edits"),
            ("auto", "Ask on request", "Auto"),
            ("dontAsk", "Deny unmatched", "Allowed actions only"),
            ("bypassPermissions", "Allow all", "YOLO"),
        ] {
            assert_eq!(label(Provider::Muse, mode), muse);
            assert_eq!(label(Provider::Claude, mode), claude);
        }
        assert_eq!(
            label(Provider::Antigravity, "acceptEdits"),
            "Auto-accept edits"
        );
    }

    /// Claude Code calls one of its modes by another name than cagents does,
    /// so its line says which. No other provider's mode is Claude Code's.
    #[test]
    fn only_claude_s_line_names_claude_code_s_own_word_for_a_mode() {
        for provider in Provider::ALL {
            let line = description(provider, "dontAsk");
            assert_eq!(
                line.contains("Claude Code calls it Don't ask"),
                provider == Provider::Claude,
                "{provider:?}: {line}"
            );
        }
        assert_eq!(label(Provider::Claude, "dontAsk"), "Allowed actions only");
    }

    #[test]
    fn only_what_codex_asks_about_as_before_merely_adds_edits() {
        for mode in ["readOnly", "on-request/read-only"] {
            assert!(codex_only_adds_edits(mode, "workspaceWrite"), "{mode}");
        }
        for mode in [
            "untrusted/read-only",
            "on-failure/read-only",
            "never/read-only",
            "a-policy-to-come/read-only",
            "on-request",
            "read-only",
            "workspaceWrite",
            "yolo",
        ] {
            assert!(!codex_only_adds_edits(mode, "workspaceWrite"), "{mode}");
        }
        assert!(!codex_only_adds_edits("readOnly", "yolo"));
    }

    /// Every approval and sandbox pair a Codex thread or launch runs in has
    /// a name of its own, and one the named modes share reads the same.
    #[test]
    fn every_codex_pair_reads_as_a_mode() {
        for approval in ["untrusted", "on-request", "on-failure", "never"] {
            for sandbox in ["read-only", "workspace-write", "danger-full-access"] {
                let pair = format!("{approval}/{sandbox}");
                assert_ne!(label(Provider::Codex, &pair), pair);
                assert_ne!(
                    description(Provider::Codex, &pair),
                    "Provider permission policy"
                );
            }
        }
        for mode in draft_modes(Provider::Codex) {
            assert_eq!(
                label(Provider::Codex, spec_mode(Provider::Codex, &mode)),
                label(Provider::Codex, &mode)
            );
            assert_eq!(
                description(Provider::Codex, spec_mode(Provider::Codex, &mode)),
                description(Provider::Codex, &mode)
            );
        }
    }

    /// Claude Code's read-only mode reads as Codex's does, and never asks.
    #[test]
    fn claude_read_only_is_named_as_codex_read_only_never_asking() {
        let claude = crate::agent::claude::READ_ONLY;
        assert_eq!(
            label(Provider::Claude, claude),
            label(Provider::Codex, "never/read-only")
        );
        assert_eq!(
            spec_description(Provider::Claude, claude),
            description(Provider::Codex, "never/read-only")
        );
        assert!(never_asks(Provider::Claude, claude));
        assert!(!never_asks(Provider::Codex, claude));
        assert_eq!(process_mode(Provider::Claude, claude), "dontAsk");
        assert_eq!(process_mode(Provider::Codex, claude), claude);
        for mode in ["dontAsk", "plan", "never/read-only"] {
            assert_eq!(process_mode(Provider::Claude, mode), mode);
        }
    }
}
