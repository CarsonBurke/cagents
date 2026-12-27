//! What a Codex conversation's project holds it to, as the record that goes
//! with its server.
//!
//! Such a server outlives the daemon that started it. The next one takes this
//! record and not the project's files, which an agent there can have changed.

use serde::{Deserialize, Serialize};

use super::{codex::Choice, *};

/// The names in [`SavedSandbox::workspace`].
const WORKSPACE: [&str; 3] = ["networkAccess", "excludeTmpdirEnvVar", "excludeSlashTmp"];

/// What a [`CodexTrust`] holds a conversation to. What only its row says isn't
/// here: the chat said it when its server started.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptLimits {
    projects: Value,
    modes: BTreeMap<String, String>,
    limits: BTreeMap<String, String>,
    resumed: BTreeMap<String, String>,
    settings: Map<String, Value>,
    /// What else holds for its sandbox, where the project is off.
    off: Option<KeptSandbox>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct KeptSandbox {
    mode: Option<String>,
    workspace: BTreeMap<String, bool>,
}

impl KeptLimits {
    /// Without the mode somebody picked for the conversation, which
    /// [`Self::restored`] is given as it is by then.
    pub fn of(trust: &CodexTrust) -> Self {
        let trust = trust.unpicked.as_deref().unwrap_or(trust);
        let named = |modes: &BTreeMap<&str, &str>| {
            modes
                .iter()
                .map(|(setting, mode)| ((*setting).to_owned(), (*mode).to_owned()))
                .collect()
        };
        Self {
            projects: trust.projects.clone(),
            modes: named(&trust.modes),
            limits: named(&trust.limits),
            resumed: named(&trust.resumed),
            settings: trust.settings.clone(),
            off: trust.saved.as_ref().map(|saved| KeptSandbox {
                mode: saved.mode.map(str::to_owned),
                workspace: saved
                    .workspace
                    .iter()
                    .map(|(setting, on)| ((*setting).to_owned(), *on))
                    .collect(),
            }),
        }
    }

    /// What holds the conversation as it goes on. `picked` is the mode it has
    /// because somebody picked it, which stands in place of what a project that
    /// is off leaves, as it does where [`start_codex_off`] is told of it.
    pub fn restored(&self, picked: Option<&str>) -> CodexTrust {
        let mut trust = CodexTrust {
            projects: self.projects.clone(),
            modes: known(&self.modes),
            limits: known(&self.limits),
            resumed: known(&self.resumed),
            settings: self.settings.clone(),
            ..CodexTrust::default()
        };
        let Some(sandbox) = &self.off else {
            return trust;
        };
        let mode = sandbox.mode.as_deref();
        let mut saved = SavedSandbox {
            mode: mode.map(|mode| strictest_unless_known(&codex::SANDBOX, mode)),
            workspace: WORKSPACE
                .into_iter()
                .filter_map(|setting| Some((setting, *sandbox.workspace.get(setting)?)))
                .collect(),
            ..SavedSandbox::default()
        };
        if let Some(picked) = picked.and_then(off::codex_modes) {
            saved.mode = None;
            for choice in [&codex::SANDBOX, &codex::APPROVAL] {
                let rank = picked
                    .get(choice.setting)
                    .and_then(|mode| choice.rank(mode));
                // One that a resume is sent with is the strictest there is.
                if rank != Some(0) {
                    trust.resumed.remove(choice.setting);
                }
                trust.limits.remove(choice.setting);
                trust
                    .limits
                    .extend(rank.and_then(|rank| choice.limit(rank)));
            }
        }
        trust.saved = Some(saved);
        trust
    }
}

/// `modes` by the names Codex takes them by.
fn known(modes: &BTreeMap<String, String>) -> BTreeMap<&'static str, &'static str> {
    [&codex::SANDBOX, &codex::APPROVAL]
        .into_iter()
        .filter_map(|choice| {
            let mode = modes.get(choice.setting)?;
            Some((choice.setting, strictest_unless_known(choice, mode)))
        })
        .collect()
}

fn strictest_unless_known(choice: &Choice, mode: &str) -> &'static str {
    choice.modes[choice.rank(mode).unwrap_or(0)]
}

#[cfg(test)]
mod tests;
