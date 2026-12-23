//! How a person answered a plan an agent proposed, as the transcript keeps it.
//!
//! Claude's `ExitPlanMode` call ends with a result written for the model:
//! instructions to start coding, or the reason it was refused. Neither says
//! what the person chose. Once a plan is answered, the daemon replaces that
//! result with the outcome this module writes, and the app reads it back to
//! show the plan as answered. Its first line is the outcome; when the person
//! kept the agent planning, what they asked to change follows it.

use std::path::Path;

use crate::{account, agent::Provider};

/// What became of an answered plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome<'a> {
    /// Approved, in the permission mode named, when it is known: a plan
    /// read back from a provider's history doesn't record which.
    Approved(Option<&'a str>),
    /// Sent back to be revised, with what the person wanted changed, which
    /// may be nothing.
    KeptPlanning(&'a str),
}

const APPROVED: &str = "Approved";
const KEPT_PLANNING: &str = "Kept planning";

/// How a plan approved in permission `mode` is carried out, as the person
/// chose it: `None` for a mode this module doesn't name.
pub fn mode_label(mode: &str) -> Option<&'static str> {
    Some(match mode {
        "acceptEdits" => "auto-accept edits",
        "manual" | "default" => "review edits",
        "bypassPermissions" => "bypass permissions",
        "auto" => "auto mode",
        _ => return None,
    })
}

/// Whether `path` is a file Claude drafts a plan in: a Markdown file directly
/// in the `plans` folder of its configuration folder, which is `.claude` or an
/// account's own. The plan it proposes is the same text, so an edit there says
/// nothing the plan doesn't. A project's own `plans` folder is not one, and
/// neither is a configuration folder of another name, which can't be told
/// from a project's.
pub fn is_draft(path: &str) -> bool {
    let path = Path::new(path);
    if path.extension().is_none_or(|extension| extension != "md") {
        return false;
    }
    let Some(plans) = path.parent().filter(|folder| folder.ends_with("plans")) else {
        return false;
    };
    plans.parent().is_some_and(|home| {
        home.ends_with(".claude") || account::is_account_namespace(Provider::Claude, home)
    })
}

impl Outcome<'_> {
    /// The outcome as a tool result records it.
    pub fn record(self) -> String {
        match self {
            Self::Approved(mode) => match mode.and_then(mode_label) {
                Some(label) => format!("{APPROVED} · {label}"),
                None => APPROVED.into(),
            },
            Self::KeptPlanning(feedback) if feedback.trim().is_empty() => KEPT_PLANNING.into(),
            Self::KeptPlanning(feedback) => format!("{KEPT_PLANNING}\n\n{}", feedback.trim()),
        }
    }
}

impl<'a> Outcome<'a> {
    /// The outcome `output` records, when it is one [`Outcome::record`]
    /// wrote. A mode is given as its label.
    pub fn read(output: &'a str) -> Option<Self> {
        let (line, rest) = output.split_once('\n').unwrap_or((output, ""));
        if line == APPROVED {
            return Some(Self::Approved(None));
        }
        if let Some(label) = line
            .strip_prefix(APPROVED)
            .and_then(|rest| rest.strip_prefix(" · "))
        {
            return Some(Self::Approved(Some(label)));
        }
        (line == KEPT_PLANNING).then(|| Self::KeptPlanning(rest.trim()))
    }

    /// The state shown beside the plan: how it was answered, without what
    /// was asked to change.
    pub fn state(self) -> &'a str {
        match self {
            Self::Approved(Some(label)) => label,
            Self::Approved(None) => APPROVED,
            Self::KeptPlanning(_) => KEPT_PLANNING,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outcome_reads_back_as_it_was_recorded() {
        let approved = Outcome::Approved(Some("acceptEdits")).record();
        assert_eq!(approved, "Approved · auto-accept edits");
        assert_eq!(
            Outcome::read(&approved),
            Some(Outcome::Approved(Some("auto-accept edits")))
        );
        assert_eq!(
            Outcome::Approved(Some("manual")).record(),
            "Approved · review edits"
        );
        assert_eq!(Outcome::Approved(Some("unknown")).record(), "Approved");
        assert_eq!(Outcome::read("Approved"), Some(Outcome::Approved(None)));

        let kept = Outcome::KeptPlanning("  Smaller steps\nand tests ").record();
        assert_eq!(kept, "Kept planning\n\nSmaller steps\nand tests");
        assert_eq!(
            Outcome::read(&kept),
            Some(Outcome::KeptPlanning("Smaller steps\nand tests"))
        );
        assert_eq!(Outcome::KeptPlanning(" ").record(), "Kept planning");
        assert_eq!(
            Outcome::read("Kept planning"),
            Some(Outcome::KeptPlanning(""))
        );

        // Claude's own results are not outcomes.
        assert_eq!(Outcome::read("User has approved your plan."), None);
        assert_eq!(Outcome::read("Approved Plan"), None);
        assert_eq!(Outcome::read(""), None);
    }

    #[test]
    fn a_plan_is_drafted_only_in_claudes_own_plans_folder() {
        let account = "/data/accounts/claude/5ea55a3f-ddb7-4bf2-af08-12ef4aa5a475";
        assert!(is_draft("/home/someone/.claude/plans/quiet-river.md"));
        assert!(is_draft(&format!("{account}/plans/quiet-river.md")));

        for other in [
            "plans/quiet-river.md",
            "/project/plans/quiet-river.md",
            "/project/docs.claude/plans/quiet-river.md",
            "/home/someone/.claude/plans/old/quiet-river.md",
            "/home/someone/.claude/plans/build.rs",
            "/home/someone/.claude/plans",
            "/home/someone/.claude/CLAUDE.md",
            "/data/accounts/codex/5ea55a3f-ddb7-4bf2-af08-12ef4aa5a475/plans/quiet-river.md",
            "/data/accounts/claude/work/plans/quiet-river.md",
            "",
        ] {
            assert!(!is_draft(other), "{other}");
        }
    }
}
