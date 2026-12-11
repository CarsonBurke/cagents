//! What a provider's permission modes are called and what they allow, as
//! every client says it: the desktop's pickers and the phone's.

use crate::agent::Provider;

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

/// Whether `provider` takes a change of permission mode only between turns:
/// Codex applies one to an idle thread alone.
pub fn changes_between_turns(provider: Provider) -> bool {
    provider == Provider::Codex
}

/// Why a permission mode chosen during a turn waits, for a provider that
/// [`changes_between_turns`].
pub fn between_turns_refusal(provider: Provider) -> String {
    format!(
        "{} takes a permission change between turns. Choose it once this turn ends.",
        provider.label()
    )
}

/// The name of `provider`'s permission mode `mode`, which cagents knows by
/// what it means. Muse's modes correspond only roughly to Claude's: they
/// work by Muse's permission rules, so they keep Muse's own names, shortened.
pub fn label(provider: Provider, mode: &str) -> &str {
    match (provider, mode) {
        (Provider::Muse, "manual") => "Ask before unmatched",
        (Provider::Muse, "auto") => "Ask on request",
        (Provider::Muse, "dontAsk") => "Deny unmatched",
        (Provider::Muse, "bypassPermissions") => "Allow all",
        // Antigravity's own name for its bypass, `always-proceed`.
        (Provider::Antigravity, "bypassPermissions") => "Always proceed",
        _ => generic_label(mode),
    }
}

fn generic_label(mode: &str) -> &str {
    match mode {
        "default" | "manual" => "Ask before edits",
        "readOnly" => "Read only",
        "workspaceWrite" => "Workspace write",
        "acceptEdits" => "Auto-accept edits",
        "auto" => "Auto",
        "plan" => "Plan",
        "dontAsk" => "Don't ask",
        "bypassPermissions" | "yolo" => "YOLO",
        _ => mode,
    }
}

/// What permission mode `mode` of `provider` lets the agent do, in a line.
pub fn description(provider: Provider, mode: &str) -> &str {
    match (provider, mode) {
        // Antigravity's own descriptions of its modes.
        (Provider::Antigravity, "default") => "Ask before edits and commands",
        (Provider::Antigravity, "acceptEdits") => {
            "Approve file edits in the workspace without asking"
        }
        (Provider::Antigravity, "auto") => {
            "Approve edits and safe commands; ask before irreversible actions"
        }
        (Provider::Antigravity, "plan") => "Plan carefully before carrying out a task",
        (Provider::Antigravity, "bypassPermissions") => {
            "Run every action without asking for approval"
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
        "auto" => "Claude reviews actions; explicit intent can clear soft blocks",
        "plan" => "Explore and plan before making changes",
        "dontAsk" => "Block actions that are not already allowed",
        "bypassPermissions" | "yolo" => "Skip approval checks",
        "readOnly" => "Read files without changing the workspace",
        "workspaceWrite" => "Allow changes inside the workspace",
        _ => "Provider permission policy",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Muse's modes mean what Claude's of the same names do only roughly: they
    /// keep Muse's own words rather than Claude's (#3380).
    #[test]
    fn muse_modes_keep_their_own_names() {
        for (mode, muse, claude) in [
            ("manual", "Ask before unmatched", "Ask before edits"),
            ("auto", "Ask on request", "Auto"),
            ("dontAsk", "Deny unmatched", "Don't ask"),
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
}
