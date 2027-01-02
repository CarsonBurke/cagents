//! What a provider's permission modes are called and what they allow, as
//! every client says it: the desktop's pickers and the phone's.

use crate::agent::Provider;
use crate::agent_execution::permission::codex_launch;

/// Which work still has a grant beyond the permissions selected for new work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum GrantHolder {
    Turn,
    Subagents,
    Both,
}

/// An earlier grant can outlast a change of mode or the parent turn.
/// This is only for display. It never authorizes an action.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GrantedAccess {
    pub holder: GrantHolder,
    /// The parent's mode while a turn is due, without anyone's extra grants.
    pub turn_mode: Option<String>,
    /// A read-only turn can already have its workspace file changes approved.
    pub workspace_edits: bool,
}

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
        provider if provider.is_acp() => provider
            .acp()
            .into_iter()
            .flat_map(|acp| acp.mode_meanings())
            .map(str::to_owned)
            // Antigravity takes bypass as a switch of its launch.
            .chain(
                (provider == Provider::Antigravity).then(|| super::ANTIGRAVITY_BYPASS.to_owned()),
            )
            .collect(),
        _ => Vec::new(),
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
        (Provider::Claude, crate::agent::claude::READ_ONLY)
        | (Provider::Muse, crate::agent::muse::READ_ONLY) => "dontAsk",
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
        || (provider == Provider::Muse && mode == crate::agent::muse::READ_ONLY)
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

/// The permission mode a conversation of `provider` may hand on to what it
/// starts, in `now` with `next` to follow. A `next` that allows more counts
/// only for Codex, whose turn is answered by it from the moment it is chosen.
/// Any other agent is started again for it, and has `now` until then.
pub fn handed_on(provider: Provider, now: Option<String>, next: Option<String>) -> Option<String> {
    next.filter(|next| {
        changes_between_turns(provider)
            || now.as_deref().is_some_and(|now| {
                crate::agent_execution::permission::allows_no_more(provider, now, next)
            })
    })
    .or(now)
}

/// Puts Codex's `modes` in the order of what they allow, the least first: by
/// the sandbox, then by how rarely Codex asks. Other providers list their own
/// in the order they mean them to have.
pub fn in_order(provider: Provider, mut modes: Vec<String>) -> Vec<String> {
    if provider == Provider::Codex {
        let place = |known: &[&str], part: Option<&str>| {
            part.and_then(|part| known.iter().position(|known| *known == part))
                .unwrap_or(known.len())
        };
        // One that names no such pair keeps its place at the end.
        modes.sort_by_key(|mode| {
            let (approval, sandbox) = codex_launch(spec_mode(provider, mode));
            (
                place(
                    &["read-only", "workspace-write", "danger-full-access"],
                    sandbox,
                ),
                place(
                    &["untrusted", "on-request", "on-failure", "never"],
                    Some(approval),
                ),
            )
        });
    }
    modes
}

/// What a list of modes says of the one a turn keeps while another follows.
pub const UNTIL_TURN_ENDS: &str = "In force until this turn ends";

/// Says that the turn under way goes on in `now` after `next` was chosen, where
/// the person would notice. A turn that asks is answered as YOLO would have it
/// from the moment that is chosen, so it goes on as if it had that.
///
/// Codex's read-only turn that asks has its file changes in the folder allowed
/// from the moment workspace write is chosen, but not its commands. Where no
/// mode stands for what runs, it or a subagent can have been given access that it
/// keeps.
pub fn turn_keeps(
    provider: Provider,
    now: Option<&str>,
    next: &str,
    access: Option<&GrantedAccess>,
) -> Option<String> {
    let turn_mode = now.or_else(|| access.and_then(|grant| grant.turn_mode.as_deref()));
    if !changes_between_turns(provider) {
        // The agent is started again for it, once nothing runs, and goes on
        // asking or not as before until then.
        return turn_mode.map(|mode| {
            format!(
                "{} stays until the work under way ends.",
                label(provider, mode)
            )
        });
    }
    let asks = !turn_mode.is_some_and(|mode| never_asks(provider, mode));
    if asks && skips_approvals(next) {
        return None;
    }
    if !asks && skips_approvals(next) {
        // Skipping approvals already covers any earlier subagent grant, while
        // the running `never/*` turn never asks so it keeps its own mode.
        return turn_mode.map(|mode| format!("This turn keeps {}.", label(provider, mode)));
    }
    let writes = provider == Provider::Codex
        && matches!(
            codex_launch(spec_mode(provider, next)),
            (
                "on-request" | "on-failure" | "never",
                Some("workspace-write")
            )
        );
    if let Some(grant) = access {
        const CHILD: &str = "A subagent keeps its earlier access until it finishes.";
        let edits = asks && writes && grant.workspace_edits;
        let subagent_turn_asks = edits
            && grant.holder == GrantHolder::Subagents
            && grant.turn_mode.as_deref().is_some_and(|mode| mode != next);
        let mut kept = match grant.holder {
            GrantHolder::Turn => "This turn keeps the access it was given until it ends.".into(),
            GrantHolder::Both => {
                "This turn and a subagent each keep their earlier access until they finish.".into()
            }
            GrantHolder::Subagents => match grant.turn_mode.as_deref() {
                Some(mode) if mode != next && !edits => {
                    format!("This turn keeps {}. {CHILD}", label(provider, mode))
                }
                _ => CHILD.into(),
            },
        };
        if edits {
            kept.push_str(" Files in this chat’s folder can change now.");
            if subagent_turn_asks {
                kept.push_str(" Commands still ask until this turn ends.");
            }
        }
        return Some(kept);
    }
    let Some(now) = now else {
        return Some("Work already given access keeps it until it ends.".into());
    };
    Some(if asks && writes && codex_reads_only(now) {
        "Files can change now. Commands still ask until this turn ends.".into()
    } else {
        format!("This turn keeps {}.", label(provider, now))
    })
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
        (Provider::Claude, crate::agent::claude::READ_ONLY)
        | (Provider::Muse, crate::agent::muse::READ_ONLY) => "Read only, never ask",
        (Provider::Muse, "manual") => "Ask before unmatched",
        (Provider::Muse, "auto") => "Ask on request",
        (Provider::Muse, "dontAsk") => "Deny unmatched",
        (Provider::Muse, "bypassPermissions") => "Allow all",
        (Provider::OpenCode, "default") => "Build",
        (Provider::OpenCode, "plan") => "Plan",
        (Provider::Vibe, "default") => "Ask",
        (Provider::Vibe, "acceptEdits") => "Accept edits",
        (Provider::Vibe, "auto") => "Smart approve",
        (Provider::Vibe, "bypassPermissions") => "Auto-approve",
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
        (Provider::Muse, crate::agent::muse::READ_ONLY) => {
            "Read files; refuse writes and shell commands without asking"
        }
        (Provider::Muse, "manual") => "Ask for approval when no permission rule covers the action",
        (Provider::Muse, "auto") => "Ask for approval only when the action requires it",
        (Provider::Muse, "bypassPermissions") => "Run every action without asking for approval",
        (Provider::Muse, "dontAsk") => "Refuse any action no permission rule covers",
        // OpenCode's modes.
        (Provider::OpenCode, "default") => {
            "Edit files and run commands; ask where your OpenCode permissions say to"
        }
        (Provider::OpenCode, "plan") => {
            "Explore and plan without the editing tools; commands can still run"
        }
        // Mistral Vibe's approval policies.
        (Provider::Vibe, "default") => "Ask for approval before edits and commands",
        (Provider::Vibe, "acceptEdits") => "Approve file edits without asking; ask before commands",
        (Provider::Vibe, "auto") => "Approve safe actions automatically; ask before risky ones",
        (Provider::Vibe, "bypassPermissions") => "Run every action without asking for approval",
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
            "Read only, ask first",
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
            "Workspace write, ask first",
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
            "Full access, ask first",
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

    /// The composer's button shows the name, so it says what sets a mode apart
    /// and leaves the rest to the description beneath it in the menu.
    #[test]
    fn every_codex_pair_has_a_short_name_of_its_own() {
        let mut names = std::collections::BTreeSet::new();
        for approval in ["untrusted", "on-request", "on-failure", "never"] {
            for sandbox in ["read-only", "workspace-write", "danger-full-access"] {
                let pair = format!("{approval}/{sandbox}");
                let name = label(Provider::Codex, &pair).to_owned();
                assert!(name.chars().count() <= 31, "{name}");
                assert!(names.insert(name), "{pair}");
            }
        }
    }

    #[test]
    fn codex_modes_go_from_the_one_that_allows_least() {
        let ordered = |modes: &[&str]| {
            in_order(
                Provider::Codex,
                modes.iter().map(|mode| (*mode).to_owned()).collect(),
            )
        };
        assert_eq!(
            ordered(&["readOnly", "workspaceWrite", "yolo", "untrusted/read-only"]),
            ["untrusted/read-only", "readOnly", "workspaceWrite", "yolo"]
        );
        assert_eq!(
            ordered(&[
                "yolo",
                "on-request/danger-full-access",
                "never/workspace-write",
                "workspaceWrite",
                "never/read-only",
                "readOnly",
            ]),
            [
                "readOnly",
                "never/read-only",
                "workspaceWrite",
                "never/workspace-write",
                "on-request/danger-full-access",
                "yolo",
            ]
        );
        let claude = draft_modes(Provider::Claude);
        assert_eq!(in_order(Provider::Claude, claude.clone()), claude);
    }

    /// Only a turn that never asks, or a mode that would still ask, leaves
    /// something to say.
    #[test]
    fn a_turn_that_asks_goes_on_as_yolo_once_that_is_chosen() {
        let keeps = |now, next| turn_keeps(Provider::Codex, now, next, None);
        assert_eq!(keeps(Some("untrusted/read-only"), "yolo"), None);
        assert_eq!(keeps(None, "yolo"), None);
        assert_eq!(
            keeps(Some("never/read-only"), "yolo").as_deref(),
            Some("This turn keeps Read only, never ask.")
        );
        assert_eq!(
            keeps(Some("readOnly"), "workspaceWrite").as_deref(),
            Some("Files can change now. Commands still ask until this turn ends.")
        );
        assert_eq!(
            keeps(Some("readOnly"), "never/workspace-write").as_deref(),
            Some("Files can change now. Commands still ask until this turn ends.")
        );
        assert_eq!(
            keeps(Some("readOnly"), "untrusted/workspace-write").as_deref(),
            Some("This turn keeps Read only.")
        );
        assert_eq!(
            keeps(Some("never/read-only"), "workspaceWrite").as_deref(),
            Some("This turn keeps Read only, never ask.")
        );
        assert_eq!(
            keeps(None, "readOnly").as_deref(),
            Some("Work already given access keeps it until it ends.")
        );
        assert_eq!(
            keeps(Some("yolo"), "readOnly").as_deref(),
            Some("This turn keeps YOLO.")
        );
    }

    /// Only Codex answers a turn by a wider mode from the moment it is chosen.
    #[test]
    fn an_agent_started_again_for_a_mode_keeps_the_one_it_has_until_then() {
        let keeps = |now, next| turn_keeps(Provider::Antigravity, now, next, None);
        assert_eq!(
            keeps(Some("default"), "bypassPermissions").as_deref(),
            Some("Ask before edits stays until the work under way ends.")
        );
        assert_eq!(
            keeps(Some("bypassPermissions"), "default").as_deref(),
            Some("Always proceed stays until the work under way ends.")
        );
        assert_eq!(keeps(None, "default"), None);

        // So what it starts meanwhile gets no more than that either.
        let hands_on = |provider, now: Option<&str>, next: &str| {
            handed_on(provider, now.map(str::to_owned), Some(next.to_owned()))
        };
        for (now, next, mode) in [
            ("default", "bypassPermissions", "default"),
            ("bypassPermissions", "default", "default"),
            ("acceptEdits", "plan", "plan"),
        ] {
            assert_eq!(
                hands_on(Provider::Antigravity, Some(now), next).as_deref(),
                Some(mode)
            );
        }
        assert_eq!(hands_on(Provider::Antigravity, None, "default"), None);
        assert_eq!(
            hands_on(Provider::Codex, Some("readOnly"), "yolo").as_deref(),
            Some("yolo")
        );
        assert_eq!(
            handed_on(Provider::Antigravity, Some("auto".into()), None).as_deref(),
            Some("auto")
        );
    }

    #[test]
    fn workspace_edits_are_explained_only_with_a_current_grant_and_matching_selection() {
        let keeps = |mode, edits| {
            turn_keeps(
                Provider::Codex,
                None,
                mode,
                Some(&GrantedAccess {
                    holder: GrantHolder::Subagents,
                    turn_mode: Some("readOnly".into()),
                    workspace_edits: edits,
                }),
            )
        };
        let reason = "A subagent keeps its earlier access until it finishes.";
        assert_eq!(keeps("readOnly", true).as_deref(), Some(reason));
        for (mode, edits) in [
            ("untrusted/workspace-write", true),
            ("workspaceWrite", false),
        ] {
            assert_eq!(
                keeps(mode, edits),
                Some(format!("This turn keeps Read only. {reason}"))
            );
        }
        assert_eq!(
            keeps("workspaceWrite", true),
            Some(format!(
                "{reason} Files in this chat’s folder can change now. Commands still ask until this turn ends."
            ))
        );
        assert_eq!(keeps("yolo", true), None);

        let never_turn = |mode, edits| {
            turn_keeps(
                Provider::Codex,
                None,
                mode,
                Some(&GrantedAccess {
                    holder: GrantHolder::Subagents,
                    turn_mode: Some("never/read-only".into()),
                    workspace_edits: edits,
                }),
            )
        };
        assert_eq!(
            never_turn("yolo", false).as_deref(),
            Some("This turn keeps Read only, never ask.")
        );
        assert_eq!(
            never_turn("never/workspace-write", true),
            Some(format!("This turn keeps Read only, never ask. {reason}"))
        );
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
        assert_eq!(
            label(Provider::Muse, crate::agent::muse::READ_ONLY),
            "Read only, never ask"
        );
        assert!(never_asks(Provider::Muse, crate::agent::muse::READ_ONLY));
        assert_eq!(
            process_mode(Provider::Muse, crate::agent::muse::READ_ONLY),
            "dontAsk"
        );
        for mode in ["dontAsk", "plan", "never/read-only"] {
            assert_eq!(process_mode(Provider::Claude, mode), mode);
        }
    }
}
